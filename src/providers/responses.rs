use super::{Events, arguments};
use crate::tape::Reply;
use serde_json::{Value, json};

pub(super) fn render(model: &str, stream: bool, r: &Reply, bad: bool) -> String {
    let mut response = json!({"id":"resp_llmtape","object":"response","created_at":0,"model":model,"status":"in_progress","output":[],"error":null,"usage":null});
    let mut events = Events::default();
    let mut sequence = 0;
    let mut emit = |mut event: Value| {
        if stream {
            event["sequence_number"] = json!(sequence);
            sequence += 1;
            events.push(event)
        }
    };
    emit(json!({"type":"response.created","response":response}));
    emit(json!({"type":"response.in_progress","response":response}));
    let mut output = vec![];
    if !r.text.is_empty() || r.tool_calls.is_empty() {
        let mut item = json!({"id":"msg_llmtape","type":"message","role":"assistant","status":"in_progress","content":[]});
        emit(json!({"type":"response.output_item.added","output_index":0,"item":item}));
        let mut part = json!({"type":"output_text","text":"","annotations":[]});
        emit(
            json!({"type":"response.content_part.added","output_index":0,"item_id":"msg_llmtape","content_index":0,"part":part}),
        );
        emit(
            json!({"type":"response.output_text.delta","output_index":0,"item_id":"msg_llmtape","content_index":0,"delta":r.text}),
        );
        emit(
            json!({"type":"response.output_text.done","output_index":0,"item_id":"msg_llmtape","content_index":0,"text":r.text}),
        );
        part["text"] = json!(r.text);
        emit(
            json!({"type":"response.content_part.done","output_index":0,"item_id":"msg_llmtape","content_index":0,"part":part}),
        );
        item["content"] = json!([part]);
        item["status"] = json!("completed");
        emit(json!({"type":"response.output_item.done","output_index":0,"item":item}));
        output.push(item)
    }
    for (i, c) in r.tool_calls.iter().enumerate() {
        let index = output.len();
        let id = format!("fc_{i}");
        let mut item = json!({"type":"function_call","id":id,"call_id":c.id(i),"name":c.name,"arguments":"","status":"in_progress"});
        let args = arguments(&c.arguments, bad);
        emit(json!({"type":"response.output_item.added","output_index":index,"item":item}));
        emit(
            json!({"type":"response.function_call_arguments.delta","item_id":id,"output_index":index,"delta":args}),
        );
        emit(
            json!({"type":"response.function_call_arguments.done","item_id":id,"output_index":index,"name":c.name,"arguments":args}),
        );
        item["status"] = json!("completed");
        item["arguments"] = json!(args);
        emit(json!({"type":"response.output_item.done","output_index":index,"item":item}));
        output.push(item)
    }
    response["status"] = json!("completed");
    response["output"] = json!(output);
    response["usage"] = json!({"input_tokens":r.usage.input_tokens,"output_tokens":r.usage.output_tokens,"total_tokens":r.usage.total()});
    if !stream {
        return response.to_string();
    }
    emit(json!({"type":"response.completed","response":response}));
    events.done()
}
