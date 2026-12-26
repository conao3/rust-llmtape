use crate::chain::{self, Step};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Openai,
    Anthropic,
    Gemini,
}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Matcher {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<Provider>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contains: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regex: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_result: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_chain: Option<Vec<Step>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<Value>,
}

pub(crate) struct Patterns {
    model: Option<Regex>,
    text: Option<Regex>,
}

fn messages(v: &Value, text: &mut Vec<String>, tool: &mut bool) {
    match v {
        Value::String(s) => text.push(s.clone()),
        Value::Array(a) => {
            for item in a {
                messages(item, text, tool)
            }
        }
        Value::Object(o) => {
            *tool |= v["role"] == "tool"
                || v["type"] == "tool_result"
                || v["type"] == "function_call_output"
                || o.contains_key("functionResponse");
            for key in [
                "messages",
                "contents",
                "input",
                "parts",
                "content",
                "text",
                "output",
                "system",
                "instructions",
                "systemInstruction",
                "system_instruction",
            ] {
                if let Some(child) = o.get(key) {
                    messages(child, text, tool)
                }
            }
        }
        _ => {}
    }
}

pub(crate) fn message_text(v: &Value) -> String {
    let mut parts = vec![];
    messages(v, &mut parts, &mut false);
    parts.join("\n")
}

impl Matcher {
    fn glob(&self) -> Result<Option<Regex>, regex::Error> {
        self.model
            .as_ref()
            .map(|p| {
                Regex::new(&format!(
                    "^{}$",
                    regex::escape(p).replace(r"\*", ".*").replace(r"\?", ".")
                ))
            })
            .transpose()
    }
    pub(crate) fn compile(&self) -> Result<Patterns, String> {
        Ok(Patterns {
            model: self.glob().map_err(|e| e.to_string())?,
            text: self
                .regex
                .as_deref()
                .map(Regex::new)
                .transpose()
                .map_err(|e| e.to_string())?,
        })
    }
    pub fn validate(&self) -> Result<(), String> {
        self.compile().map(drop)
    }
    pub fn matches(&self, provider: Provider, model: &str, path: &str, body: &Value) -> bool {
        self.compile()
            .is_ok_and(|p| self.matches_compiled(&p, provider, model, path, body))
    }
    /// `patterns` must come from `compile` on this matcher.
    pub(crate) fn matches_compiled(
        &self,
        patterns: &Patterns,
        provider: Provider,
        model: &str,
        path: &str,
        body: &Value,
    ) -> bool {
        if self.provider.is_some_and(|p| p != provider)
            || self.path.as_ref().is_some_and(|p| p != path)
            || self.body.as_ref().is_some_and(|b| b != body)
            || patterns.model.as_ref().is_some_and(|r| !r.is_match(model))
        {
            return false;
        }
        let mut parts = vec![];
        let mut tool = false;
        messages(body, &mut parts, &mut tool);
        let text = parts.join("\n");
        self.tool_result.is_none_or(|b| b == tool)
            && self
                .tool_chain
                .as_ref()
                .is_none_or(|steps| chain::matches(steps, body))
            && self.contains.as_ref().is_none_or(|s| text.contains(s))
            && patterns.text.as_ref().is_none_or(|r| r.is_match(&text))
    }
}
