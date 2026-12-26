mod responses;
use crate::{matcher::Provider, tape::Reply};
use serde_json::{Value, json};
use std::fmt::Write;

pub fn endpoint<'a>(path: &'a str, body: &'a Value) -> Option<(Provider, &'a str, bool)> {
    let model = body["model"].as_str().unwrap_or("llmtape");
    let stream = body["stream"] == true;
    Some(match path {
        "/v1/chat/completions" | "/v1/responses" => (Provider::Openai, model, stream),
        "/v1/messages" => (Provider::Anthropic, model, stream),
        _ => {
            let (model, action) = path.strip_prefix("/v1beta/models/")?.split_once(':')?;
            if model.is_empty()
                || model.contains('/')
                || !matches!(action, "generateContent" | "streamGenerateContent")
            {
                return None;
            }
            (Provider::Gemini, model, action == "streamGenerateContent")
        }
    })
}

#[derive(Default)]
struct Events(String);
impl Events {
    fn push(&mut self, data: Value) {
        if let Some(name) = data["type"].as_str() {
            writeln!(self.0, "event: {name}").unwrap()
        }
        writeln!(self.0, "data: {data}\n").unwrap();
    }
    fn done(mut self) -> String {
        self.0.push_str("data: [DONE]\n\n");
        self.0
    }
}

pub fn render(
    path: &str,
    model: &str,
    stream: bool,
    request: &Value,
    r: &Reply,
    bad: bool,
) -> String {
    match path {
        "/v1/chat/completions" => chat(
            model,
            stream,
            request["stream_options"]["include_usage"] == true,
            r,
            bad,
        ),
        "/v1/responses" => responses::render(model, stream, r, bad),
        "/v1/messages" => anthropic(model, stream, r, bad),
        _ => gemini(stream, r, bad),
    }
}

fn arguments(v: &serde_json::Map<String, Value>, bad: bool) -> String {
    if bad {
        "{".into()
    } else {
        serde_json::to_string(v).unwrap()
    }
}

fn chat(model: &str, stream: bool, include_usage: bool, r: &Reply, bad: bool) -> String {
    let mut base =
        json!({"id":"chatcmpl_llmtape","created":0,"model":model,"object":"chat.completion"});
    let mut message = json!({"role":"assistant","content":r.text});
    let tools = !r.tool_calls.is_empty();
    let finish = if tools { "tool_calls" } else { "stop" };
    let calls: Vec<_> = r
        .tool_calls
        .iter()
        .enumerate()
        .map(|(i, c)| {
            json!({
                "id": c.id(i),
                "type": "function",
                "function": {"name": c.name, "arguments": arguments(&c.arguments, bad)}
            })
        })
        .collect();
    let usage = json!({
        "prompt_tokens": r.usage.input_tokens,
        "completion_tokens": r.usage.output_tokens,
        "total_tokens": r.usage.total()
    });
    if !stream {
        if tools {
            message["tool_calls"] = json!(calls);
        }
        base["choices"] = json!([{"index":0,"message":message,"finish_reason":finish}]);
        base["usage"] = usage;
        return base.to_string();
    }
    base["object"] = json!("chat.completion.chunk");
    let mut events = Events::default();
    let mut emit = |delta: Value, reason: Value| {
        base["choices"] = json!([{"index":0,"delta":delta,"finish_reason":reason}]);
        events.push(base.clone())
    };
    emit(json!({"role":"assistant"}), Value::Null);
    for word in r.text.split_inclusive(' ') {
        emit(json!({"content":word}), Value::Null)
    }
    for (i, mut c) in calls.into_iter().enumerate() {
        c["index"] = json!(i);
        emit(json!({"tool_calls":[c]}), Value::Null)
    }
    emit(json!({}), json!(finish));
    if include_usage {
        base["choices"] = json!([]);
        base["usage"] = usage;
        events.push(base);
    }
    events.done()
}

fn anthropic(model: &str, stream: bool, r: &Reply, bad: bool) -> String {
    let mut msg = json!({"id":"msg_llmtape","type":"message","role":"assistant","model":model,"content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":r.usage.input_tokens,"output_tokens":0}});
    let mut blocks = vec![];
    if let Some(t) = &r.thinking {
        blocks.push(json!({"type":"thinking","thinking":t.text,"signature":t.signature}))
    }
    if !r.text.is_empty() || r.tool_calls.is_empty() {
        blocks.push(json!({"type":"text","text":r.text}))
    }
    for (i, c) in r.tool_calls.iter().enumerate() {
        blocks.push(json!({"type":"tool_use","id":c.id(i),"name":c.name,"input":if bad&&!stream{json!("{")}else{json!(c.arguments)}}))
    }
    let stop = if r.tool_calls.is_empty() {
        "end_turn"
    } else {
        "tool_use"
    };
    if !stream {
        msg["content"] = json!(blocks);
        msg["usage"] = json!(r.usage);
        msg["stop_reason"] = json!(stop);
        return msg.to_string();
    }
    let mut e = Events::default();
    e.push(json!({"type":"message_start","message":msg}));
    for (i, mut block) in blocks.into_iter().enumerate() {
        let deltas = match block["type"].as_str() {
            Some("thinking") => vec![
                json!({"type":"thinking_delta","thinking":block["thinking"].take()}),
                json!({"type":"signature_delta","signature":block["signature"].take()}),
            ],
            Some("text") => vec![json!({"type":"text_delta","text":block["text"].take()})],
            _ => {
                let args = arguments(block["input"].as_object().unwrap(), bad);
                block["input"] = json!({});
                vec![json!({"type":"input_json_delta","partial_json":args})]
            }
        };
        for key in ["thinking", "signature", "text"] {
            if let Some(value) = block.get_mut(key) {
                *value = json!("")
            }
        }
        e.push(json!({"type":"content_block_start","index":i,"content_block":block}));
        for delta in deltas {
            e.push(json!({"type":"content_block_delta","index":i,"delta":delta}));
        }
        e.push(json!({"type":"content_block_stop","index":i}));
    }
    e.push(json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null},"usage":{"output_tokens":r.usage.output_tokens}}));
    e.push(json!({"type":"message_stop"}));
    e.0
}

fn gemini(stream: bool, r: &Reply, bad: bool) -> String {
    let mut parts = vec![];
    if let Some(t) = &r.thinking {
        parts.push(json!({"text":t.text,"thought":true}))
    }
    let answer = parts.len();
    if !r.text.is_empty() || r.tool_calls.is_empty() {
        parts.push(json!({"text":r.text}))
    }
    for c in &r.tool_calls {
        let mut call = json!({"name":c.name,"args":if bad{json!("{")}else{json!(c.arguments)}});
        if let Some(id) = &c.id {
            call["id"] = json!(id)
        }
        parts.push(json!({"functionCall":call}))
    }
    if let Some(t) = &r.thinking {
        // The signature belongs to the first function call, or to the text without one.
        let signed = parts
            .iter()
            .position(|p| p.get("functionCall").is_some())
            .unwrap_or(answer);
        parts[signed]["thoughtSignature"] = json!(t.signature)
    }
    let chunk = |parts: Vec<Value>| json!({"candidates":[{"index":0,"content":{"role":"model","parts":parts}}]});
    let mut e = Events::default();
    if stream {
        for part in parts.drain(..) {
            e.push(chunk(vec![part]))
        }
    }
    let mut end = chunk(parts);
    end["candidates"][0]["finishReason"] = json!("STOP");
    let u = &r.usage;
    end["usageMetadata"] = json!({"promptTokenCount":u.input_tokens,"candidatesTokenCount":u.output_tokens,"totalTokenCount":u.total()});
    if stream {
        e.push(end);
        e.0
    } else {
        end.to_string()
    }
}
