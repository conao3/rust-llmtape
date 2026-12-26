use axum::{
    Json, Router,
    body::{Body, Bytes},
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
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    time::timeout,
};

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

struct TempDir(PathBuf);
impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("llmtape-{name}-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    fn files(&self) -> usize {
        std::fs::read_dir(&self.0).unwrap().count()
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn recorder(tape: &Path, upstream: &str) -> Result<Router, String> {
    record(
        tape.into(),
        Upstreams {
            upstream_openai: Some(upstream.into()),
            upstream_anthropic: None,
            upstream_gemini: None,
        },
    )
}
/// An upstream for one request whose body is whatever the test sends.
async fn manual_upstream() -> (String, mpsc::Sender<Result<Bytes, std::io::Error>>) {
    let (tx, rx) = mpsc::channel(1);
    let rx = Arc::new(Mutex::new(Some(rx)));
    let app = Router::new().route(
        CHAT,
        post(move || {
            let rx = rx.lock().unwrap().take().unwrap();
            std::future::ready(Body::from_stream(futures_util::stream::unfold(
                rx,
                |mut rx| async { rx.recv().await.map(|item| (item, rx)) },
            )))
        }),
    );
    (start(app).await, tx)
}

#[tokio::test]
async fn record_after_client_disconnect() {
    let dir = TempDir::new("disconnect");
    let tape = dir.0.join("tape.json");
    let (upstream, tx) = manual_upstream().await;
    let base = start(recorder(&tape, &upstream).unwrap()).await;
    tx.send(Ok("data: [DONE]\n\n".into())).await.unwrap();
    let mut res = send(&base, CHAT, json!({})).await;
    assert_eq!(res.chunk().await.unwrap().unwrap(), "data: [DONE]\n\n");
    drop(res);
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(tx);
    timeout(Duration::from_secs(10), async {
        while !tape.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(Tape::load(&tape).unwrap().interactions.len(), 1);
    assert_eq!(dir.files(), 1);
}

#[tokio::test]
async fn cancel_unfinished_upstream_after_disconnect() {
    let dir = TempDir::new("unfinished");
    let (upstream, tx) = manual_upstream().await;
    let base = start(recorder(&dir.0.join("tape.json"), &upstream).unwrap()).await;
    tx.send(Ok("data: 1\n\n".into())).await.unwrap();
    let mut res = send(&base, CHAT, json!({})).await;
    res.chunk().await.unwrap().unwrap();
    drop(res);
    timeout(Duration::from_secs(10), tx.closed()).await.unwrap();
    assert_eq!(dir.files(), 0);
}

#[tokio::test]
async fn incomplete_upstream_is_not_recorded() {
    let dir = TempDir::new("incomplete");
    let (upstream, tx) = manual_upstream().await;
    let base = start(recorder(&dir.0.join("tape.json"), &upstream).unwrap()).await;
    tx.send(Ok("data: 1\n\n".into())).await.unwrap();
    let mut res = send(&base, CHAT, json!({})).await;
    res.chunk().await.unwrap().unwrap();
    tx.send(Err(std::io::Error::other("cut"))).await.unwrap();
    assert!(res.chunk().await.is_err());
    assert_eq!(dir.files(), 0);
}

#[tokio::test]
async fn save_ignores_leftovers_and_cleans_up() {
    let dir = TempDir::new("save");
    let tape = dir.0.join("tape.json");
    for name in ["tmp", "0.tmp"] {
        let leftover = tape.with_added_extension(format!("{}.{name}", std::process::id()));
        std::fs::write(leftover, "partial").unwrap();
    }
    Tape::default().save(&tape).await.unwrap();
    Tape::load(&tape).unwrap();
    assert_eq!(dir.files(), 3);

    let blocked = dir.0.join("blocked.json");
    std::fs::create_dir(&blocked).unwrap();
    assert!(Tape::default().save(&blocked).await.is_err());
    assert_eq!(dir.files(), 4);
}

#[test]
fn record_checks_tape_directory() {
    let dir = TempDir::new("parent");
    let upstream = "http://127.0.0.1:1";
    assert!(recorder(&dir.0.join("missing/tape.json"), upstream).is_err());
    assert!(recorder(&dir.0.join("tape.json"), upstream).is_ok());
    assert!(recorder(Path::new("llmtape-relative-test.json"), upstream).is_ok());
    assert!(!Path::new("llmtape-relative-test.json").exists());
    assert_eq!(dir.files(), 0);
}

#[tokio::test]
async fn request_body_limit() {
    let base = offline(json!([{"respond":{}}]), Mode::Scripted).await;
    let text = "x".repeat(3 << 20);
    let oversized = vec![b'x'; (64 << 20) + 1];
    for (path, body, status) in [
        (CHAT, json!({"input":text}), 200),
        (
            "/__llmtape/scenario",
            json!({"interactions":[{"respond":{"text":text}}]}),
            204,
        ),
    ] {
        assert_eq!(send(&base, path, body).await.status(), status);
        // One byte over the limit: the server reads everything before it rejects.
        let mut socket = TcpStream::connect(base.strip_prefix("http://").unwrap())
            .await
            .unwrap();
        let head = format!(
            "POST {path} HTTP/1.1\r\nhost: test\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
            oversized.len()
        );
        socket.write_all(head.as_bytes()).await.unwrap();
        socket.write_all(&oversized).await.unwrap();
        let mut reply = [0; 12];
        timeout(Duration::from_secs(10), socket.read_exact(&mut reply))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&reply, b"HTTP/1.1 413");
    }
}

#[tokio::test]
async fn gemini_system_instruction_matches() {
    let base = offline(
        json!([{"match":{"model":"gemini-*","regex":"^hi\nbe brief$"},"respond":{}}]),
        Mode::Scripted,
    )
    .await;
    for key in ["systemInstruction", "system_instruction"] {
        let body =
            json!({"contents":[{"parts":[{"text":"hi"}]}], key:{"parts":[{"text":"be brief"}]}});
        assert_eq!(send(&base, GEM, body).await.status(), 200);
    }
}

async fn text(base: &str, path: &str, body: Value) -> String {
    send(base, path, body).await.text().await.unwrap()
}

#[tokio::test]
async fn thinking_blocks() {
    let base = offline(
        json!([
            {"match":{"contains":"tool"},"respond":{
                "thinking":{"text":"hmm","signature":"c2ln"},
                "text":"hi",
                "tool_calls":[{"id":"c1","name":"lookup","arguments":{"q":"rust"}}]
            }},
            {"respond":{"thinking":{"text":"hmm"},"text":"hi"}}
        ]),
        Mode::Scripted,
    )
    .await;
    let msg = |stream| json!({"stream":stream,"messages":[{"role":"user","content":"tool"}]});
    let gem = json!({"contents":[{"parts":[{"text":"tool"}]}]});
    let json = async |path, body| send(&base, path, body).await.json::<Value>().await.unwrap();

    assert_eq!(
        json(MSG, msg(false)).await["content"],
        json!([
            {"type":"thinking","thinking":"hmm","signature":"c2ln"},
            {"type":"text","text":"hi"},
            {"type":"tool_use","id":"c1","name":"lookup","input":{"q":"rust"}}
        ])
    );
    let stream = events(send(&base, MSG, msg(true)).await).await;
    assert_eq!(
        stream[1..8],
        [
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"c2ln"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"hi"}}),
            json!({"type":"content_block_stop","index":1}),
        ]
    );
    assert_eq!(
        stream[8]["content_block"],
        json!({"type":"tool_use","id":"c1","name":"lookup","input":{}})
    );

    let parts = json!([
        {"text":"hmm","thought":true},
        {"text":"hi"},
        {"functionCall":{"id":"c1","name":"lookup","args":{"q":"rust"}},"thoughtSignature":"c2ln"}
    ]);
    assert_eq!(
        json(GEM, gem.clone()).await["candidates"][0]["content"]["parts"],
        parts
    );
    let stream = events(send(&base, GEM_STREAM, gem).await).await;
    for (event, part) in stream.iter().zip(parts.as_array().unwrap()) {
        assert_eq!(&event["candidates"][0]["content"]["parts"][0], part);
    }
    assert_eq!(
        json(GEM, json!({})).await["candidates"][0]["content"]["parts"][1],
        json!({"text":"hi","thoughtSignature":"bGxtdGFwZQ=="})
    );
    for path in [CHAT, RESP] {
        assert!(!text(&base, path, json!({})).await.contains("hmm"));
    }
}

#[tokio::test]
async fn corrupt_and_stall_streams() {
    let recorded = "data: {\"n\":1}\r\n\r\ndata: {\ndata: \"n\":2\ndata: }\n\ndata: {\"n\":3}\n\n";
    let base = offline(
        json!([
            {"match":{"contains":"tape"},
             "recorded":{"headers":{},"status":200,"content_type":"text/event-stream","body":recorded},
             "fault":{"corrupt_json_chunk":2}},
            {"match":{"contains":"slow"},"respond":{"text":"a b"},"fault":{"stall_ms":300}},
            {"match":{"contains":"cut"},"respond":{"text":"a b"},
             "fault":{"stall_ms":300,"truncate_after_chunks":1}},
            {"respond":{"text":"\u{3042}\u{3044}"},"fault":{"corrupt_json_chunk":2}}
        ]),
        Mode::Scripted,
    )
    .await;
    assert_eq!(
        text(&base, CHAT, json!({"input":"tape"})).await,
        "data: {\"n\":1}\r\n\r\ndata: {\ndata: \"n\":2\ndata: \n\ndata: {\"n\":3}\n\n"
    );
    for (path, body) in [
        (CHAT, json!({"stream":true})),
        (RESP, json!({"stream":true})),
        (MSG, json!({"stream":true})),
        (GEM_STREAM, json!({})),
    ] {
        let raw = text(&base, path, body).await;
        let bad: Vec<_> = raw
            .split_terminator("\n\n")
            .enumerate()
            .filter(|(_, frame)| {
                let data = frame
                    .lines()
                    .find_map(|l| l.strip_prefix("data: "))
                    .unwrap();
                data != "[DONE]" && serde_json::from_str::<Value>(data).is_err()
            })
            .map(|(i, _)| i)
            .collect();
        assert_eq!(bad, [1], "{path}: {raw}");
    }
    for (input, complete) in [("slow", true), ("cut", false)] {
        let mut res = send(&base, CHAT, json!({"stream":true,"input":input})).await;
        assert!(res.chunk().await.unwrap().is_some());
        let first = std::time::Instant::now();
        let next = res.chunk().await;
        assert!(first.elapsed() >= Duration::from_millis(200));
        assert_eq!(next.is_ok(), complete);
    }
}

/// Requests of one agent loop after `done` completed calls, in each provider's format.
fn history(path: &str, done: usize) -> Value {
    let calls = [
        ("c1", "geocode", json!({"city":"Kyoto"}), "lat 35"),
        ("c2", "weather", json!({"lat":35}), "sunny"),
    ];
    let mut turns = vec![if path == GEM {
        json!({"role":"user","parts":[{"text":"go"}]})
    } else {
        json!({"role":"user","content":"go"})
    }];
    for (id, name, args, result) in calls.into_iter().take(done) {
        turns.extend(match path {
            CHAT => [
                json!({"role":"assistant","tool_calls":[{"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}}]}),
                json!({"role":"tool","tool_call_id":id,"content":result}),
            ],
            RESP => [
                json!({"type":"function_call","call_id":id,"name":name,"arguments":args.to_string()}),
                json!({"type":"function_call_output","call_id":id,"output":result}),
            ],
            MSG => [
                json!({"role":"assistant","content":[{"type":"tool_use","id":id,"name":name,"input":args}]}),
                json!({"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":[{"type":"text","text":result}]}]}),
            ],
            _ => [
                json!({"role":"model","parts":[{"functionCall":{"name":name,"args":args}}]}),
                json!({"role":"user","parts":[{"functionResponse":{"name":name,"response":{"result":result}}}]}),
            ],
        });
    }
    let key = match path {
        RESP => "input",
        GEM => "contents",
        _ => "messages",
    };
    json!({"model":"m", key:turns})
}
const CHAIN: &str = r#"
interactions:
  - match: {tool_chain: []}
    respond: {tool_calls: [{id: c1, name: geocode, arguments: {city: Kyoto}}]}
  - match: {tool_chain: [{name: geocode, arguments: {city: Kyoto}, result: lat 35}]}
    respond: {tool_calls: [{id: c2, name: weather, arguments: {lat: 35}}]}
  - match: {tool_chain: [{name: geocode}, {name: weather, result: sunny}]}
    respond: {text: finished}
"#;

#[tokio::test]
async fn tool_chain_matches_each_turn() {
    let dir = TempDir::new("chain");
    let file = dir.0.join("tape.yaml");
    std::fs::write(&file, CHAIN).unwrap();
    for path in [CHAT, RESP, MSG, GEM] {
        let load = |mode| start(serve(Tape::load(&file).unwrap(), mode).unwrap());
        let strict = load(Mode::StrictReplay).await;
        let scripted = load(Mode::Scripted).await;
        // Skipping a step leaves the strict cursor in place.
        let skipped = send(&strict, path, history(path, 1)).await;
        assert_eq!(skipped.status(), 500);
        for (done, expected) in ["geocode", "weather", "finished"].into_iter().enumerate() {
            for base in [&strict, &scripted] {
                let reply = text(base, path, history(path, done)).await;
                assert!(reply.contains(expected), "{path} {done}: {reply}");
            }
        }
        // Without its last result, the chain is incomplete.
        let mut pending = history(path, 2);
        for key in ["messages", "input", "contents"] {
            if let Some(turns) = pending[key].as_array_mut() {
                turns.pop();
            }
        }
        assert_eq!(send(&scripted, path, pending).await.status(), 500);
    }
}

#[tokio::test]
async fn tool_chain_pairs_results() {
    let turns = json!([
        {"match":{"tool_chain":[{"id":"a","result":"one"},{"id":"b","result":"two"}]},"respond":{}},
        {"match":{"tool_chain":[{"id":"orphan","result":"late"}]},"respond":{}},
        {"match":{"tool_chain":[{"name":"f","result":"1"},{"name":"f","result":"2"}]},"respond":{}}
    ]);
    let base = offline(turns, Mode::Scripted).await;
    // Results without an ID answer calls of the same name in order.
    let by_name = json!({"contents":[
        {"parts":[{"functionCall":{"id":"x","name":"f"}},{"functionCall":{"id":"y","name":"f"}}]},
        {"parts":[{"functionResponse":{"name":"f","response":{"n":1}}},{"functionResponse":{"name":"f","response":{"n":2}}}]}
    ]});
    // Parallel results may arrive in any order.
    let parallel = json!({"messages":[
        {"role":"assistant","content":[{"type":"tool_use","id":"a","name":"f","input":{}},{"type":"tool_use","id":"b","name":"f","input":{}}]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":"b","content":"two"},{"type":"tool_result","tool_use_id":"a","content":"one"}]}
    ]});
    let orphan =
        json!({"input":[{"type":"function_call_output","call_id":"orphan","output":"late"}]});
    for (path, body) in [(MSG, parallel), (RESP, orphan), (GEM, by_name)] {
        assert_eq!(send(&base, path, body).await.status(), 200, "{path}");
    }
}

#[tokio::test]
async fn record_native_streams_and_replay_with_fault() {
    const MSG_SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\"}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hmm\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    const GEM_SSE: &str = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"a\",\"thought\":true}]}}]}\r\n\r\ndata: {\"candidates\":[{\"finishReason\":\"STOP\"}]}\r\n\r\n";
    const JSON: &str = r#"{"native": true}"#;
    let reply = |sse: bool, body| {
        let kind = if sse {
            "text/event-stream"
        } else {
            "application/json"
        };
        ([("content-type", kind)], body)
    };
    let upstream = start(
        Router::new()
            .route(
                MSG,
                post(async move |Json(v): Json<Value>| {
                    let sse = v["stream"] == true;
                    reply(sse, if sse { MSG_SSE } else { JSON })
                }),
            )
            .route(
                "/v1beta/models/{model}",
                post(async move |uri: Uri| {
                    let sse = uri.path().ends_with(":streamGenerateContent");
                    assert_eq!(uri.query(), sse.then_some("alt=sse"));
                    reply(sse, if sse { GEM_SSE } else { JSON })
                }),
            ),
    )
    .await;
    let dir = TempDir::new("native");
    let file = dir.0.join("tape.yaml");
    let upstreams = Upstreams {
        upstream_openai: None,
        upstream_anthropic: Some(upstream.clone()),
        upstream_gemini: Some(upstream),
    };
    let recorder = start(record(file.clone(), upstreams).unwrap()).await;
    let tool = json!({"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"ok"}]}]});
    let mut tool_stream = tool.clone();
    tool_stream["stream"] = json!(true);
    let session = [
        (MSG, tool, JSON),
        (MSG, tool_stream, MSG_SSE),
        (GEM, json!({"contents":[]}), JSON),
        (GEM_STREAM, json!({"contents":[]}), GEM_SSE),
    ];
    for (path, body, expected) in &session {
        assert_eq!(text(&recorder, path, body.clone()).await, *expected);
    }
    let replay = start(serve(Tape::load(&file).unwrap(), Mode::StrictReplay).unwrap()).await;
    for (path, body, expected) in &session {
        assert_eq!(text(&replay, path, body.clone()).await, *expected);
    }

    let mut tape = Tape::load(&file).unwrap();
    for turn in &mut tape.interactions {
        turn.fault = serde_json::from_value(json!({"truncate_after_chunks":1})).unwrap();
    }
    let faulty = start(serve(tape, Mode::StrictReplay).unwrap()).await;
    for (path, body, expected) in session {
        let mut res = send(&faulty, path, body).await;
        let first = res.chunk().await.unwrap().unwrap();
        if expected == JSON {
            assert_eq!(first, JSON);
        } else {
            let blank = if path == MSG { "\n\n" } else { "\r\n\r\n" };
            assert_eq!(first, expected.split_inclusive(blank).next().unwrap());
            assert!(res.chunk().await.is_err());
        }
    }
}

#[tokio::test]
async fn strict_replay_is_deterministic() {
    let turn = json!({"respond":{
        "thinking":{"text":"hmm"},"text":"a b","tool_calls":[{"name":"f","arguments":{"z":1,"a":2}}]
    }});
    let turns = json!(vec![turn; 8]);
    let run = async |base: &str| {
        let mut bodies = vec![];
        for (path, stream) in [
            (CHAT, false),
            (CHAT, true),
            (RESP, false),
            (RESP, true),
            (MSG, false),
            (MSG, true),
            (GEM, false),
            (GEM_STREAM, true),
        ] {
            let res = send(base, path, json!({"model":"m","stream":stream})).await;
            assert_eq!(res.status(), 200);
            bodies.push(res.bytes().await.unwrap());
        }
        assert_eq!(send(base, MSG, json!({})).await.status(), 500);
        bodies
    };
    let base = offline(turns.clone(), Mode::StrictReplay).await;
    let first = run(&base).await;
    send(&base, "/__llmtape/reset", json!({})).await;
    assert_eq!(run(&base).await, first);
    assert_eq!(run(&offline(turns, Mode::StrictReplay).await).await, first);
}

#[test]
fn invalid_native_fields() {
    for turn in [
        json!({"respond":{},"fault":{"corrupt_json_chunk":0}}),
        json!({"respond":{},"match":{"tool_chain":[{"tool":"f"}]}}),
        json!({"respond":{"thinking":{"signature":"x"}}}),
    ] {
        let result = serde_json::from_value::<Tape>(json!({"interactions":[turn]}))
            .map_err(|e| e.to_string())
            .and_then(|t| t.validate());
        assert!(result.is_err())
    }
}
