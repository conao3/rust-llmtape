use crate::matcher::Provider;
use axum::{
    Json,
    body::Body,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::stream;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::time::{Duration, sleep};

#[derive(Default, PartialEq, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Fault {
    pub status: Option<u16>,
    pub retry_after: Option<u32>,
    pub truncate_after_chunks: Option<usize>,
    pub corrupt_json_chunk: Option<usize>,
    pub stall_ms: u64,
    pub chunk_delay_ms: u64,
    pub first_byte_delay_ms: u64,
    pub malformed_tool_json: bool,
    pub truncate_json: bool,
}
impl Fault {
    pub fn empty(&self) -> bool {
        self == &Self::default()
    }
    pub fn validate(&self) -> Result<(), String> {
        if !matches!(self.status, None | Some(429 | 500 | 502 | 503 | 529)) {
            return Err("unsupported fault status".into());
        }
        if self.corrupt_json_chunk == Some(0) {
            return Err("corrupt_json_chunk counts from 1".into());
        }
        Ok(())
    }
    pub async fn delay(&self, latency: u64) {
        let ms = self.first_byte_delay_ms.saturating_add(latency);
        if ms > 0 {
            sleep(Duration::from_millis(ms)).await
        }
    }
    pub fn error(&self, p: Provider, status: u16) -> Response {
        let limited = status == 429;
        let message = if limited {
            "Rate limit exceeded"
        } else {
            "Service overloaded"
        };
        let body = match p {
            Provider::Openai => {
                json!({"error":{"message":message,"type":if limited{"rate_limit_error"}else{"server_error"},"param":null,"code":if limited{"rate_limit_exceeded"}else{"server_error"}}})
            }
            Provider::Anthropic => {
                json!({"type":"error","error":{"type":match status{429=>"rate_limit_error",529=>"overloaded_error",_=>"api_error"},"message":message}})
            }
            Provider::Gemini => {
                json!({"error":{"code":status,"message":message,"status":match status{429=>"RESOURCE_EXHAUSTED",500=>"INTERNAL",_=>"UNAVAILABLE"}}})
            }
        };
        let mut response = (StatusCode::from_u16(status).unwrap(), Json(body)).into_response();
        if limited {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, self.retry_after.unwrap_or(1).into());
        }
        response
    }
    pub fn body(&self, mut data: String, sse: bool) -> Body {
        if self.truncate_json {
            data.truncate(data.floor_char_boundary(data.len() / 2));
        }
        if !sse {
            return Body::from(data);
        }
        let mut chunks = Vec::new();
        let mut frame = String::new();
        for line in data.split_inclusive('\n') {
            frame.push_str(line);
            if matches!(line, "\n" | "\r\n") {
                chunks.push(std::mem::take(&mut frame));
            }
        }
        if !frame.is_empty() {
            chunks.push(frame);
        }
        if let Some(chunk) = self
            .corrupt_json_chunk
            .and_then(|n| chunks.get_mut(n.checked_sub(1)?))
        {
            corrupt(chunk);
        }
        let mut chunks = chunks.into_iter();
        let stall = self.stall_ms;
        let limit = self.truncate_after_chunks;
        let delay = self.chunk_delay_ms;
        Body::from_stream(stream::unfold(0, move |i| {
            let next = chunks.next();
            async move {
                if i == 1 && stall > 0 {
                    sleep(Duration::from_millis(stall)).await
                }
                if limit == Some(i) {
                    // Give hyper a chance to flush the preceding frame before aborting the body.
                    sleep(Duration::from_millis(10)).await;
                    return Some((Err(std::io::Error::other("injected disconnect")), i + 1));
                }
                let chunk = next?;
                if i > 0 && delay > 0 {
                    sleep(Duration::from_millis(delay)).await
                }
                Some((Ok(chunk), i + 1))
            }
        }))
    }
}

/// Cut the last nonempty data line of an SSE event in half, keeping the event framing.
fn corrupt(frame: &mut String) {
    let mut end = frame.len();
    while let Some(line) = frame[..end].split_inclusive('\n').next_back() {
        let start = end - line.len();
        let json = line.strip_prefix("data:").unwrap_or_default().trim();
        if !json.is_empty() {
            let from = start + line.rfind(json).unwrap();
            let cut = frame.floor_char_boundary(from + json.len() / 2);
            frame.replace_range(cut..from + json.len(), "");
            return;
        }
        end = start;
    }
}
