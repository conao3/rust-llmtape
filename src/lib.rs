//! Local LLM API emulator, deterministic cassette recorder/replayer, and fault-injection proxy for OpenAI, Anthropic, and Gemini.

pub const CRATE_NAME: &str = "llmtape";

pub mod cli;
mod fault;
mod matcher;
mod providers;
mod proxy;
pub mod tape;

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use cli::{Mode, Upstreams};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};
use tape::Tape;
use tokio::sync::Mutex;

struct Session {
    tape: Tape,
    mode: Mode,
    cursor: usize,
    requests: Vec<Value>,
}
struct App {
    session: Mutex<Session>,
    proxy: Option<proxy::Proxy>,
}
type Shared = Arc<App>;

pub fn serve(tape: Tape, mode: Mode) -> Result<Router, String> {
    tape.validate()?;
    Ok(router(tape, mode, None))
}
pub fn record(path: PathBuf, upstreams: Upstreams) -> Result<Router, String> {
    let tape = if path.try_exists().map_err(|e| e.to_string())? {
        Tape::load(&path)?
    } else {
        Tape::default()
    };
    Ok(router(
        tape,
        Mode::Replay,
        Some(proxy::Proxy::new(path, upstreams)?),
    ))
}

fn router(tape: Tape, mode: Mode, proxy: Option<proxy::Proxy>) -> Router {
    let app = Arc::new(App {
        session: Mutex::new(Session {
            tape,
            mode,
            cursor: 0,
            requests: vec![],
        }),
        proxy,
    });
    Router::new()
        .route(
            "/__llmtape/health",
            get(|| async { Json(json!({"ok":true})) }),
        )
        .route(
            "/__llmtape/requests",
            get(async |State(app): State<Shared>| Json(app.session.lock().await.requests.clone())),
        )
        .route(
            "/__llmtape/reset",
            post(async |State(app): State<Shared>| {
                let mut s = app.session.lock().await;
                s.cursor = 0;
                s.requests.clear();
                StatusCode::NO_CONTENT
            }),
        )
        .route("/__llmtape/scenario", post(scenario))
        .route("/v1/chat/completions", post(handle))
        .route("/v1/messages", post(handle))
        .route("/v1/responses", post(handle))
        .route("/v1beta/models/{model}", post(handle))
        .with_state(app)
}

async fn scenario(State(app): State<Shared>, Json(tape): Json<Tape>) -> Response {
    if app.proxy.is_some() {
        return StatusCode::CONFLICT.into_response();
    }
    if let Err(e) = tape.validate() {
        return (StatusCode::BAD_REQUEST, e).into_response();
    }
    *app.session.lock().await = Session {
        tape,
        mode: Mode::Scripted,
        cursor: 0,
        requests: vec![],
    };
    StatusCode::NO_CONTENT.into_response()
}

async fn handle(State(app): State<Shared>, uri: Uri, headers: HeaderMap, bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&bytes) else {
        return (StatusCode::BAD_REQUEST, "Expected JSON").into_response();
    };
    let path = uri.path();
    let Some((provider, model, stream)) = providers::endpoint(path, &body) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let capture = proxy::Capture::new(provider, &uri, &headers, &body);
    let mut s = app.session.lock().await;
    s.requests.push(json!({"provider":provider,"path":path,"headers":capture.headers,"body":capture.matcher.body}));
    if app.proxy.is_some() {
        drop(s);
        return capture
            .forward(app, uri, headers, bytes)
            .await
            .unwrap_or_else(|e| (StatusCode::BAD_GATEWAY, e).into_response());
    }
    let turns = &s.tape.interactions;
    let matches = |t: &&tape::Turn| {
        t.r#match.matches(
            provider,
            model,
            path,
            capture.matcher.body.as_ref().unwrap(),
        )
    };
    let selected = match s.mode {
        Mode::Scripted => turns.iter().find(matches),
        _ => turns.get(s.cursor).filter(matches),
    };
    let Some(turn) = selected.cloned() else {
        let expected = if s.mode == Mode::Scripted {
            json!(turns.iter().map(|t| &t.r#match).collect::<Vec<_>>())
        } else {
            json!(turns.get(s.cursor).map(|t| &t.r#match))
        };
        return (StatusCode::INTERNAL_SERVER_ERROR,Json(json!({"error":"unexpected request","cursor":s.cursor,"expected":expected,"actual":capture.matcher}))).into_response();
    };
    if s.mode != Mode::Scripted {
        s.cursor += 1
    }
    drop(s);
    let fault = turn.fault;
    fault
        .delay(turn.respond.as_ref().map_or(0, |r| r.latency_ms))
        .await;
    if let Some(code) = fault.status {
        return fault.error(provider, code);
    }
    let (status, ct, data, retry) = if let Some(rec) = turn.recorded {
        (rec.status, rec.content_type, rec.body, rec.retry_after)
    } else {
        let ct = if stream {
            "text/event-stream"
        } else {
            "application/json"
        };
        (
            200,
            ct.into(),
            providers::render(
                path,
                model,
                stream,
                &body,
                &turn.respond.unwrap(),
                fault.malformed_tool_json,
            ),
            None,
        )
    };
    let mut response = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, &ct);
    if let Some(value) = retry {
        response = response.header(header::RETRY_AFTER, value)
    }
    response
        .body(fault.body(data, ct.starts_with("text/event-stream")))
        .unwrap()
}
