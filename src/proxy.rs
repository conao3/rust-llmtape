use crate::{
    Shared,
    cli::Upstreams,
    matcher::{Matcher, Provider},
    tape::{Recording, Turn},
};
use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, Uri, header},
    response::Response,
};
use futures_util::stream;
use reqwest::{Client, Url};
use serde_json::Value;
use std::{collections::BTreeMap, io, path::PathBuf};
use tokio::{
    sync::mpsc,
    time::{Duration, sleep},
};

/// Time the upstream has to finish once the client is gone.
const CLOSED_CLIENT_GRACE: Duration = Duration::from_secs(1);

pub struct Proxy {
    client: Client,
    path: PathBuf,
    upstreams: Upstreams,
}
impl Proxy {
    pub fn new(path: PathBuf, upstreams: Upstreams) -> Result<Self, String> {
        if upstreams.upstream_openai.is_none()
            && upstreams.upstream_anthropic.is_none()
            && upstreams.upstream_gemini.is_none()
        {
            return Err("configure at least one upstream".into());
        }
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            client,
            path,
            upstreams,
        })
    }
}

pub fn safe_header<'a>(key: &str, value: &'a str) -> &'a str {
    match key.to_ascii_lowercase().as_str() {
        "content-type" | "accept" | "anthropic-version" => value,
        _ => "[REDACTED]",
    }
}

pub struct Capture {
    pub matcher: Matcher,
    pub headers: BTreeMap<String, String>,
    secrets: Vec<String>,
}
impl Capture {
    pub fn new(provider: Provider, uri: &Uri, headers: &HeaderMap, body: &Value) -> Self {
        let mut secrets = vec![];
        let mut saved = BTreeMap::new();
        for (k, v) in headers {
            let Ok(value) = v.to_str() else { continue };
            let key = k.as_str();
            if matches!(
                key,
                "authorization" | "x-api-key" | "x-goog-api-key" | "cookie"
            ) {
                secrets.push(value.to_owned());
                if let Some((_, token)) = value.split_once(' ') {
                    secrets.push(token.to_owned())
                }
            }
            if matches!(
                key,
                "authorization"
                    | "x-api-key"
                    | "x-goog-api-key"
                    | "content-type"
                    | "accept"
                    | "anthropic-version"
            ) {
                saved.insert(key.to_owned(), safe_header(key, value).to_owned());
            }
        }
        if let Ok(url) = Url::parse(&format!("http://localhost{uri}")) {
            for (k, v) in url.query_pairs() {
                if k.eq_ignore_ascii_case("key") {
                    secrets.push(v.into_owned())
                }
            }
        }
        secrets.retain(|v| !v.is_empty());
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        for value in saved.values_mut() {
            redact(value, &secrets);
        }
        let mut body = body.clone();
        scrub(&mut body, &secrets);
        let matcher = Matcher {
            provider: Some(provider),
            path: Some(uri.path().into()),
            body: Some(body),
            ..Default::default()
        };
        Self {
            matcher,
            headers: saved,
            secrets,
        }
    }

    pub async fn forward(
        self,
        app: Shared,
        uri: Uri,
        mut headers: HeaderMap,
        bytes: Bytes,
    ) -> Result<Response, String> {
        let proxy = app.proxy.as_ref().unwrap();
        let base = proxy
            .upstreams
            .get(self.matcher.provider.unwrap())
            .ok_or("no upstream configured for provider")?;
        let url = format!(
            "{}{}",
            base.trim_end_matches('/'),
            uri.path_and_query().unwrap()
        );
        strip_transport(&mut headers);
        let upstream = proxy
            .client
            .post(url)
            .headers(headers)
            .body(bytes)
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        let status = upstream.status();
        let mut headers = upstream.headers().clone();
        strip_transport(&mut headers);
        let get = |name| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        let meta = Recording {
            status: status.as_u16(),
            content_type: get(header::CONTENT_TYPE).unwrap_or_else(|| "application/json".into()),
            retry_after: get(header::RETRY_AFTER),
            headers: self.headers,
            body: String::new(),
        };
        // The relay owns the upstream response, so a client that leaves cannot cancel a commit.
        let (tx, rx) = mpsc::channel(1);
        tokio::spawn(async move {
            let result = tokio::select! {
                result = read(upstream, &tx) => result,
                () = async { tx.closed().await; sleep(CLOSED_CLIENT_GRACE).await } => return,
            };
            let result = match result {
                Ok(data) => commit(&app, self.matcher, meta, data, &self.secrets).await,
                Err(e) => Err(e),
            };
            if let Err(e) = result
                && let Err(unsent) = tx.send(Err(e)).await
            {
                eprintln!("Interaction not recorded: {}", unsent.0.unwrap_err());
            }
        });
        let relay = stream::unfold(rx, |mut rx| async {
            rx.recv().await.map(|item| (item, rx))
        });
        let mut response = Response::new(Body::from_stream(relay));
        *response.status_mut() = status;
        *response.headers_mut() = headers;
        Ok(response)
    }
}

/// Forward each upstream frame immediately and return the whole body after a clean EOF.
/// Keep reading after the client leaves; the caller bounds that time.
async fn read(
    mut upstream: reqwest::Response,
    tx: &mpsc::Sender<io::Result<Bytes>>,
) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    while let Some(frame) = upstream
        .chunk()
        .await
        .map_err(|e| io::Error::other(e.without_url()))?
    {
        data.extend_from_slice(&frame);
        let _ = tx.send(Ok(frame)).await;
    }
    Ok(data)
}

async fn commit(
    app: &Shared,
    matcher: Matcher,
    mut meta: Recording,
    data: Vec<u8>,
    secrets: &[String],
) -> io::Result<()> {
    meta.body = String::from_utf8(data).map_err(io::Error::other)?;
    redact(&mut meta.body, secrets);
    redact(&mut meta.content_type, secrets);
    if let Some(retry) = &mut meta.retry_after {
        redact(retry, secrets);
    }
    let mut s = app.session.lock().await;
    s.tape.interactions.push(Turn {
        r#match: matcher,
        recorded: Some(meta),
        respond: None,
        fault: Default::default(),
    });
    if let Err(e) = s.tape.save(&app.proxy.as_ref().unwrap().path).await {
        s.tape.interactions.pop();
        return Err(io::Error::other(e));
    }
    Ok(())
}

fn strip_transport(h: &mut HeaderMap) {
    for key in [
        "host",
        "connection",
        "transfer-encoding",
        "content-length",
        "accept-encoding",
        "keep-alive",
        "upgrade",
        "proxy-authorization",
        "te",
        "trailer",
    ] {
        h.remove(key);
    }
}
fn redact(text: &mut String, secrets: &[String]) {
    for secret in secrets {
        *text = text.replace(secret, "[REDACTED]")
    }
}
fn scrub(v: &mut Value, secrets: &[String]) {
    match v {
        Value::String(s) => redact(s, secrets),
        Value::Object(o) => o.values_mut().for_each(|v| scrub(v, secrets)),
        Value::Array(a) => a.iter_mut().for_each(|v| scrub(v, secrets)),
        _ => {}
    }
}
