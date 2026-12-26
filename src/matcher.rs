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
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<Value>,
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
            ] {
                if let Some(child) = o.get(key) {
                    messages(child, text, tool)
                }
            }
        }
        _ => {}
    }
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
    pub fn validate(&self) -> Result<(), String> {
        self.glob().map_err(|e| e.to_string())?;
        if let Some(s) = &self.regex {
            Regex::new(s).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
    pub fn matches(&self, provider: Provider, model: &str, path: &str, body: &Value) -> bool {
        if self.provider.is_some_and(|p| p != provider)
            || self.path.as_ref().is_some_and(|p| p != path)
            || self.body.as_ref().is_some_and(|b| b != body)
            || self
                .glob()
                .ok()
                .flatten()
                .is_some_and(|r| !r.is_match(model))
        {
            return false;
        }
        let mut parts = vec![];
        let mut tool = false;
        messages(body, &mut parts, &mut tool);
        let text = parts.join("\n");
        self.tool_result.is_none_or(|b| b == tool)
            && self.contains.as_ref().is_none_or(|s| text.contains(s))
            && self
                .regex
                .as_ref()
                .is_none_or(|s| Regex::new(s).is_ok_and(|r| r.is_match(&text)))
    }
}
