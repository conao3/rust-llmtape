use crate::{fault::Fault, matcher::Matcher};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Write},
    path::Path,
};

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tape {
    pub interactions: Vec<Turn>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Turn {
    #[serde(default)]
    pub r#match: Matcher,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub respond: Option<Reply>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorded: Option<Recording>,
    #[serde(default, skip_serializing_if = "Fault::empty")]
    pub fault: Fault,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recording {
    pub headers: BTreeMap<String, String>,
    pub status: u16,
    pub content_type: String,
    pub retry_after: Option<String>,
    pub body: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Reply {
    pub thinking: Option<Thinking>,
    pub text: String,
    pub tool_calls: Vec<Call>,
    pub usage: Usage,
    pub latency_ms: u64,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Thinking {
    pub text: String,
    #[serde(default = "Thinking::signature")]
    pub signature: String,
}
impl Thinking {
    /// Base64, because Gemini SDKs decode signatures as bytes.
    fn signature() -> String {
        "bGxtdGFwZQ==".into()
    }
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Usage {
    pub input_tokens: u32,
    pub output_tokens: u32,
}

impl Usage {
    pub fn total(&self) -> u64 {
        u64::from(self.input_tokens) + u64::from(self.output_tokens)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    pub name: String,
    pub arguments: Map<String, Value>,
    pub id: Option<String>,
}
impl Call {
    pub fn id(&self, index: usize) -> String {
        self.id.clone().unwrap_or_else(|| format!("call_{index}"))
    }
}

impl Tape {
    pub fn load(path: &Path) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
        let tape: Self = if path.extension().is_some_and(|e| e == "json") {
            serde_json::from_slice(&bytes).map_err(|e| e.to_string())?
        } else {
            serde_yaml::from_slice(&bytes).map_err(|e| e.to_string())?
        };
        tape.validate()?;
        Ok(tape)
    }
    pub fn validate(&self) -> Result<(), String> {
        for (i, t) in self.interactions.iter().enumerate() {
            let err = |msg: String| format!("interaction {}: {msg}", i + 1);
            t.r#match.validate().map_err(err)?;
            t.fault.validate().map_err(err)?;
            if (t.respond.is_some() && t.recorded.is_some())
                || (t.respond.is_none() && t.recorded.is_none() && t.fault.status.is_none())
            {
                return Err(err("expected one of respond or recorded".into()));
            }
            if let Some(r) = &t.recorded
                && (!(200..600).contains(&r.status)
                    || r.content_type.parse::<axum::http::HeaderValue>().is_err()
                    || r.retry_after
                        .iter()
                        .any(|s| s.parse::<axum::http::HeaderValue>().is_err()))
            {
                return Err(err("invalid recorded HTTP metadata".into()));
            }
        }
        Ok(())
    }
    pub async fn save(&self, path: &Path) -> Result<(), String> {
        let data = if path.extension().is_some_and(|e| e == "json") {
            serde_json::to_string_pretty(self).map_err(|e| e.to_string())?
        } else {
            serde_yaml::to_string(self).map_err(|e| e.to_string())?
        };
        let path = path.to_owned();
        // A started blocking task runs to completion even if this future is dropped.
        tokio::task::spawn_blocking(move || replace(&path, data.as_bytes()))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())
    }
}

fn replace(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut attempt = 0u32;
    // Skip names left behind by a killed process.
    let (tmp, mut file) = loop {
        let tmp = path.with_added_extension(format!("{}.{attempt}.tmp", std::process::id()));
        match File::create_new(&tmp) {
            Ok(file) => break (tmp, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => attempt += 1,
            Err(e) => return Err(e),
        }
    };
    let result = file.write_all(data).and_then(|()| {
        drop(file);
        fs::rename(&tmp, path)
    });
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}
