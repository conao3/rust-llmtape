//! Completed tool calls in a request's conversation history.
use crate::matcher::message_text;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// One expected tool call and its result. Omitted fields match anything.
#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Step {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Map<String, Value>>,
    /// Text contained in the result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
}

#[derive(Default)]
struct Call<'a> {
    id: Option<&'a str>,
    name: Option<&'a str>,
    arguments: Value,
    result: Option<String>,
}

impl Step {
    fn matches(&self, call: &Call) -> bool {
        let Some(result) = &call.result else {
            return false;
        };
        self.id.as_deref().is_none_or(|s| call.id == Some(s))
            && self.name.as_deref().is_none_or(|s| call.name == Some(s))
            && self
                .arguments
                .as_ref()
                .is_none_or(|a| call.arguments.as_object() == Some(a))
            && self.result.as_ref().is_none_or(|s| result.contains(s))
    }
}

/// Whether `steps` describe every tool call in `body`, in order, each with a result.
pub fn matches(steps: &[Step], body: &Value) -> bool {
    let calls = calls(body);
    steps.len() == calls.len() && steps.iter().zip(&calls).all(|(s, c)| s.matches(c))
}

fn items(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn calls(body: &Value) -> Vec<Call<'_>> {
    let mut calls = vec![];
    let turns = ["messages", "input", "contents"]
        .into_iter()
        .flat_map(|key| items(&body[key]));
    for turn in turns {
        for call in items(&turn["tool_calls"]) {
            let f = &call["function"];
            request(&mut calls, &call["id"], &f["name"], parse(&f["arguments"]));
        }
        if turn["role"] == "tool" {
            let text = message_text(&turn["content"]);
            respond(&mut calls, &turn["tool_call_id"], &Value::Null, text);
        }
        let blocks = items(&turn["content"]).iter().chain(items(&turn["parts"]));
        for item in std::iter::once(turn).chain(blocks) {
            match item["type"].as_str() {
                Some("function_call") => request(
                    &mut calls,
                    &item["call_id"],
                    &item["name"],
                    parse(&item["arguments"]),
                ),
                Some("function_call_output") => {
                    let text = message_text(&item["output"]);
                    respond(&mut calls, &item["call_id"], &Value::Null, text);
                }
                Some("tool_use") => request(
                    &mut calls,
                    &item["id"],
                    &item["name"],
                    item["input"].clone(),
                ),
                Some("tool_result") => {
                    let text = message_text(&item["content"]);
                    respond(&mut calls, &item["tool_use_id"], &Value::Null, text);
                }
                _ => {}
            }
            if let Some(call) = item.get("functionCall") {
                let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
                request(&mut calls, &call["id"], &call["name"], args);
            }
            if let Some(r) = item.get("functionResponse") {
                respond(&mut calls, &r["id"], &r["name"], r["response"].to_string());
            }
        }
    }
    calls
}

fn parse(arguments: &Value) -> Value {
    arguments
        .as_str()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default()
}

fn request<'a>(calls: &mut Vec<Call<'a>>, id: &'a Value, name: &'a Value, arguments: Value) {
    calls.push(Call {
        id: id.as_str(),
        name: name.as_str(),
        arguments,
        result: None,
    });
}

/// Answer the first pending call with the same ID, or the same name when an ID is missing.
/// A result without a call, such as after `previous_response_id`, becomes its own entry.
fn respond<'a>(calls: &mut Vec<Call<'a>>, id: &'a Value, name: &'a Value, result: String) {
    let (id, name) = (id.as_str(), name.as_str());
    let pending = calls.iter_mut().find(|c| {
        c.result.is_none()
            && if c.id.is_some() && id.is_some() {
                c.id == id
            } else {
                name.is_some() && c.name == name
            }
    });
    if let Some(call) = pending {
        call.result = Some(result);
    } else {
        calls.push(Call {
            id,
            name,
            result: Some(result),
            ..Default::default()
        });
    }
}
