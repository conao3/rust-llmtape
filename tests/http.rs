use axum::{
    Json, Router,
    http::{HeaderMap, Uri},
    routing::post,
};
use llmtape::{
    cli::{Mode, Upstreams},
    record, serve,
    tape::Tape,
};
use reqwest::{Client, Response};
use serde_json::{Value, json};
use tokio::net::TcpListener;

const CHAT: &str = "/v1/chat/completions";
const RESP: &str = "/v1/responses";
const MSG: &str = "/v1/messages";
const GEM: &str = "/v1beta/models/gemini-test:generateContent";
const GEM_STREAM: &str = "/v1beta/models/gemini-test:streamGenerateContent?alt=sse";

async fn start(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}
async fn offline(turns: Value, mode: Mode) -> String {
    let tape = serde_json::from_value(json!({"interactions":turns})).unwrap();
    start(serve(tape, mode).unwrap()).await
}
async fn send(base: &str, path: &str, body: Value) -> Response {
    Client::new()
        .post(format!("{base}{path}"))
        .json(&body)
        .send()
        .await
        .unwrap()
}
async fn events(res: Response) -> Vec<Value> {
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["content-type"], "text/event-stream");
    res.text()
        .await
        .unwrap()
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|s| {
            if s == "[DONE]" {
                json!(s)
            } else {
                serde_json::from_str(s).unwrap()
            }
        })
        .collect()
}
#[tokio::test]
async fn provider_formats() {
    let base=offline(json!([{"respond":{"text":"hi","tool_calls":[{"name":"lookup","arguments":{"q":"rust"}}],"usage":{"input_tokens":4,"output_tokens":2}}}]),Mode::Scripted).await;
    for (path, text, tool, usage) in [
        (
            CHAT,
            "/choices/0/message/content",
            "/choices/0/message/tool_calls/0/function/name",
            "/usage/total_tokens",
        ),
        (
            RESP,
            "/output/0/content/0/text",
            "/output/1/name",
            "/usage/total_tokens",
        ),
        (
            MSG,
            "/content/0/text",
            "/content/1/name",
            "/usage/output_tokens",
        ),
        (
            GEM,
            "/candidates/0/content/parts/0/text",
            "/candidates/0/content/parts/1/functionCall/name",
            "/usageMetadata/totalTokenCount",
        ),
    ] {
        let data = send(&base, path, json!({"model":"m"}))
            .await
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(data.pointer(text).unwrap(), "hi");
        assert_eq!(data.pointer(tool).unwrap(), "lookup");
        assert_eq!(
            data.pointer(usage).unwrap(),
            if path == MSG { 2 } else { 6 }
        );
    }
    let stream = |path| send(&base, path, json!({"model":"m","stream":true}));
    let chat = events(stream(CHAT).await).await;
    assert_eq!(chat[1]["choices"][0]["delta"]["content"], "hi");
    assert_eq!(
        chat[2]["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
        r#"{"q":"rust"}"#
    );
    assert_eq!(chat.last().unwrap(), "[DONE]");
    let responses = events(stream(RESP).await).await;
    assert_eq!(responses[0]["type"], "response.created");
    assert!(
        responses
            .iter()
            .any(|e| e["type"] == "response.function_call_arguments.delta"
                && e["delta"] == r#"{"q":"rust"}"#)
    );
    assert_eq!(responses[responses.len() - 2]["type"], "response.completed");
    assert_eq!(responses.last().unwrap(), "[DONE]");
    let messages = events(stream(MSG).await).await;
    assert_eq!(messages[0]["type"], "message_start");
    assert_eq!(messages[4]["content_block"]["type"], "tool_use");
    assert_eq!(messages[5]["delta"]["type"], "input_json_delta");
    assert_eq!(messages[5]["delta"]["partial_json"], r#"{"q":"rust"}"#);
    assert_eq!(messages[7]["delta"]["stop_reason"], "tool_use");
    assert_eq!(messages[8]["type"], "message_stop");
    let gem = events(send(&base, GEM_STREAM, json!({})).await).await;
    assert_eq!(gem[0]["candidates"][0]["content"]["parts"][0]["text"], "hi");
    assert_eq!(
        gem[1]["candidates"][0]["content"]["parts"][0]["functionCall"]["args"]["q"],
        "rust"
    );
    assert_eq!(gem[2]["candidates"][0]["finishReason"], "STOP");
}

async fn requests(base: &str) -> Value {
    reqwest::get(format!("{base}/__llmtape/requests"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}
#[tokio::test]
async fn strict_faults_reset_and_swap() {
    let base=offline(json!([
{"match":{"provider":"openai","model":"gpt-*","contains":"ping"},"fault":{"status":429,"retry_after":3}},
{"respond":{"text":"slow reply"},"fault":{"truncate_after_chunks":2,"chunk_delay_ms":1}}
]),Mode::StrictReplay).await;
    let bad = send(&base, CHAT, json!({})).await;
    assert_eq!(bad.status(), 500);
    assert_eq!(
        bad.json::<Value>().await.unwrap()["expected"]["contains"],
        "ping"
    );
    let body = json!({"model":"gpt-test","messages":[{"role":"user","content":"ping"}]});
    let res = send(&base, CHAT, body.clone()).await;
    assert_eq!(res.status(), 429);
    assert_eq!(res.headers()["retry-after"], "3");
    let mut res = send(&base, CHAT, json!({"stream":true})).await;
    let mut received = vec![];
    loop {
        match res.chunk().await {
            Ok(Some(b)) => received.extend_from_slice(&b),
            Ok(None) => panic!("expected a broken connection"),
            Err(_) => break,
        }
    }
    let prefix = String::from_utf8(received).unwrap();
    assert_eq!(prefix.matches("data: ").count(), 2);
    assert!(!prefix.contains("[DONE]"));
    assert_eq!(requests(&base).await.as_array().unwrap().len(), 3);
    assert_eq!(
        send(&base, "/__llmtape/reset", json!({})).await.status(),
        204
    );
    assert_eq!(requests(&base).await, json!([]));
    assert_eq!(send(&base, CHAT, body).await.status(), 429);
    let swap = json!({"interactions":[{"match":{"tool_result":true,"regex":"^answer"},"respond":{"text":"ok"}}]});
    assert_eq!(send(&base, "/__llmtape/scenario", swap).await.status(), 204);
    for _ in 0..2 {
        assert_eq!(
            send(
                &base,
                MSG,
                json!({"messages":[{"content":[{"type":"tool_result","content":"answer 42"}]}]})
            )
            .await
            .status(),
            200
        );
    }
}

#[tokio::test]
async fn record_and_replay() {
    let mock = start(Router::new().route(
        CHAT,
        post(async |uri: Uri, h: HeaderMap, Json(v): Json<Value>| {
            assert_eq!(uri.query(), Some("key=query-secret"));
            assert_eq!(h["authorization"], "Bearer auth-secret");
            assert_eq!(h["x-api-key"], "anthropic-secret");
            assert_eq!(h["x-goog-api-key"], "google-secret");
            if v["stream"] == true {
                (
                    [("content-type", "text/event-stream")],
                    "data: {\"part\":1}\n\ndata: [DONE]\n\n",
                )
            } else {
                (
                    [("content-type", "application/json")],
                    r#"{"echo":"query-secret","ok":true}"#,
                )
            }
        }),
    ))
    .await;
    for ext in ["yaml", "json"] {
        let file = std::env::temp_dir().join(format!("test-{}.llmtape.{ext}", std::process::id()));
        let base = start(
            record(
                file.clone(),
                Upstreams {
                    upstream_openai: Some(mock.clone()),
                    upstream_anthropic: None,
                    upstream_gemini: None,
                },
            )
            .unwrap(),
        )
        .await;
        for stream in [false, true] {
            let res = Client::new()
                .post(format!("{base}{CHAT}?key=query-secret"))
                .bearer_auth("auth-secret")
                .header("x-api-key", "anthropic-secret")
                .header("x-goog-api-key", "google-secret")
                .json(&json!({"stream":stream}))
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), 200);
            if stream {
                assert_eq!(events(res).await[0]["part"], 1)
            } else {
                assert_eq!(res.json::<Value>().await.unwrap()["echo"], "query-secret")
            }
        }
        let raw = std::fs::read_to_string(&file).unwrap();
        assert!(!raw.contains("-secret"));
        assert!(raw.contains("[REDACTED]"));
        assert!(!requests(&base).await.to_string().contains("-secret"));
        let replay = start(serve(Tape::load(&file).unwrap(), Mode::Replay).unwrap()).await;
        std::fs::remove_file(file).unwrap();
        let res = send(&replay, CHAT, json!({"stream":false})).await;
        assert_eq!(
            res.json::<Value>().await.unwrap(),
            json!({"echo":"[REDACTED]","ok":true})
        );
        assert_eq!(
            events(send(&replay, CHAT, json!({"stream":true})).await).await[1],
            "[DONE]"
        );
    }
}

#[tokio::test]
async fn provider_errors_and_invalid_json() {
    let base=offline(json!([
{"fault":{"status":529}},
{"fault":{"status":503}},
{"fault":{"status":502}},
{"fault":{"status":500}},
{"respond":{"tool_calls":[{"name":"lookup","arguments":{}}]},"fault":{"malformed_tool_json":true}},
{"respond":{"text":"test"},"fault":{"truncate_json":true}}
]),Mode::Replay).await;
    for (path, status, key, kind) in [
        (MSG, 529, "/error/type", "overloaded_error"),
        (GEM, 503, "/error/status", "UNAVAILABLE"),
        (RESP, 502, "/error/type", "server_error"),
        (CHAT, 500, "/error/type", "server_error"),
    ] {
        let res = send(&base, path, json!({})).await;
        assert_eq!(res.status(), status);
        assert_eq!(
            res.json::<Value>().await.unwrap().pointer(key).unwrap(),
            kind
        );
    }
    let res = send(&base, RESP, json!({}))
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(res["output"][0]["arguments"], "{");
    assert!(
        send(&base, CHAT, json!({}))
            .await
            .json::<Value>()
            .await
            .is_err()
    );
}

#[test]
fn invalid_scenarios() {
    for turn in [
        json!({"match":{"regex":"["},"respond":{}}),
        json!({"fault":{"status":401}}),
        json!({"match":{"model":"*"}}),
        json!({"respond":{"unknown":true}}),
    ] {
        let result = serde_json::from_value::<Tape>(json!({"interactions":[turn]}))
            .map_err(|e| e.to_string())
            .and_then(|t| t.validate());
        assert!(result.is_err())
    }
}
