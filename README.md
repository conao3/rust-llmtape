# llmtape

Test an LLM client against a local HTTP server. Replay a tool call, make the first attempt return 429, or cut the connection halfway through a stream. Offline runs need no API keys or network access beyond loopback.

## Try a retry

Install from this checkout with `cargo install --locked --path .`. Save this as `retry.llmtape.yaml`.

```yaml
interactions:
  - match:
      provider: openai
      model: "gpt-*"
      contains: weather
    fault:
      status: 429
      retry_after: 1
  - respond:
      text: Checking the forecast.
      tool_calls:
        - id: call_weather
          name: weather
          arguments: {city: Kyoto}
      usage: {input_tokens: 12, output_tokens: 8}
      latency_ms: 25
  - match: {tool_result: true}
    respond: {text: "Sunny in Kyoto."}
```

```sh
llmtape validate retry.llmtape.yaml
llmtape inspect retry.llmtape.yaml
llmtape serve --tape retry.llmtape.yaml --mode strict-replay
```

Run this twice in another terminal. The first request gets a rate limit with a one-second retry interval. The second streams a function call.

```sh
curl -iN http://127.0.0.1:4100/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model":"gpt-test","stream":true,"messages":[{"role":"user","content":"Kyoto weather?"}]}'
```

## Connect a client

Both server commands accept `--host` and `--port`, defaulting to `127.0.0.1` and `4100`. All routes share one tape. Request bodies can be up to 64 MiB; larger ones get HTTP 413. Use a dummy key if your SDK requires one in offline mode.

| Provider | POST path | Streaming |
| --- | --- | --- |
| OpenAI | `/v1/chat/completions` | `stream: true` for chat deltas and `[DONE]` |
| OpenAI | `/v1/responses` | `stream: true` for named response events and `[DONE]` |
| Anthropic | `/v1/messages` | `stream: true` for message and content block events |
| Gemini | `/v1beta/models/{model}:generateContent` | Use `:streamGenerateContent?alt=sse` for SSE |

## Choose a tape

Use a YAML or JSON object with an `interactions` array. Each turn has an optional `match` and a `respond` object or recorded response. A status fault can stand alone.

- `--mode replay` (default) and `--mode strict-replay` both enforce order. A mismatch or exhausted tape returns HTTP 500 with the cursor, expected match and actual request. The cursor stays in place.
- `--mode scripted` reuses the first matching turn on every request. Put specific rules first and an optional catch-all last. Unmatched requests return HTTP 500.

All supplied match fields must agree. Use `provider` (`openai`, `anthropic`, `gemini`), `model` (glob with `*` and `?`), `contains` or `regex` on newline-joined system prompt and message text, and `tool_result` (boolean, true when the history holds any tool result). Use `tool_chain` for tool call sequences. Use `path` and `body` for exact path and JSON equality. Query parameters and headers do not participate in matching.

For example, save this as `offline.llmtape.json` and run `llmtape serve --mode scripted --tape offline.llmtape.json`.

```json
{
  "interactions": [
    {"match": {"regex": "(?i)hello"}, "respond": {"text": "Welcome!"}},
    {"respond": {"text": "Try saying hello."}}
  ]
}
```

### Match a tool-call chain

`tool_chain` lists every tool call in the request history, in order, across all four endpoints. A request matches when it holds exactly these calls and each has a result. An empty list matches a request without tool calls, so each turn of an agent loop gets its own rule even in scripted mode.

```yaml
interactions:
  - match: {tool_chain: []}
    respond:
      tool_calls: [{id: call_geo, name: geocode, arguments: {city: Kyoto}}]
  - match:
      tool_chain:
        - {name: geocode, arguments: {city: Kyoto}, result: "35.0"}
    respond:
      tool_calls: [{id: call_weather, name: weather, arguments: {lat: 35.0}}]
  - match:
      tool_chain:
        - {id: call_geo}
        - {name: weather, result: sunny}
    respond: {text: "Sunny in Kyoto."}
```

Gemini function calls carry an `id` when the tape sets one. Every step field is optional: `id`, `name`, `arguments` (JSON equality) and `result` (contained text; Gemini responses are compared as compact JSON). Results pair with calls by ID, or by name for Gemini calls without one. A result whose call is absent from the request, as with `previous_response_id`, forms a step with an ID but no name or arguments.

### Return thinking

Add `thinking` to `respond`. `signature` is optional and should be base64.

```yaml
interactions:
  - respond:
      thinking: {text: "Compare both forecasts.", signature: c2lnbmVk}
      text: "Sunny in Kyoto."
```

Anthropic returns a `thinking` block before the other content, streamed as `thinking_delta` and `signature_delta`. Gemini returns a `thought` part and puts `thoughtSignature` on the first function call, or on the text part without one. OpenAI responses omit it.

### Inject faults

Add a `fault` object next to `respond` or `recorded` on any turn. Chunk and stall faults apply only to SSE responses.

| Field | Effect |
| --- | --- |
| `status` | Return a provider error with 429, 500, 502, 503 or 529 |
| `retry_after` | Set Retry-After in seconds for 429, default 1 |
| `first_byte_delay_ms` | Wait before headers, in addition to response latency |
| `chunk_delay_ms` | Wait between SSE events |
| `truncate_after_chunks` | Abort the HTTP body after N SSE events |
| `stall_ms` | Pause once after the first SSE event |
| `corrupt_json_chunk` | Cut the JSON of SSE event N in half, counting from 1, and keep the stream going |
| `malformed_tool_json` | Send invalid arguments in generated tool calls |
| `truncate_json` | Cut the response body halfway through |

## Record a session

Supply one or more upstream origins. Point the client at llmtape and send its normal credentials. Recording makes real requests and may incur charges. The directory of the tape must exist.

```sh
llmtape record --tape session.llmtape.yaml \
  --upstream-openai https://api.openai.com \
  --upstream-anthropic https://api.anthropic.com \
  --upstream-gemini https://generativelanguage.googleapis.com
```

The proxy forwards JSON and SSE, then appends completed responses in completion order. Each recording stores the request path and JSON, redacted request headers, HTTP status, content type, optional Retry-After and UTF-8 response body. If the client disconnects, the proxy gives the upstream one second to finish, then cancels it and records nothing. Stop the recorder before running `llmtape serve --tape session.llmtape.yaml`.

The recorder masks Authorization, x-api-key and x-goog-api-key and omits the query string, including `?key=`. Review prompts, tool data and responses for private content before sharing a tape. Keep the server on a trusted interface. Admin routes have no authentication.

## Test controls

| Request | Effect |
| --- | --- |
| `GET /__llmtape/health` | Check readiness |
| `GET /__llmtape/requests` | Read captured provider requests, including mismatches |
| `POST /__llmtape/reset` | Clear the log and rewind the cursor |
| `POST /__llmtape/scenario` | Send a JSON tape to replace the offline scenario, clear state and enter scripted mode |

## CI

Run `make check` for formatting, Clippy and loopback tests. For a shell-based client test with the JSON tape above, use the following steps.

```sh
set -eu
cargo build --locked
target/debug/llmtape validate offline.llmtape.json
target/debug/llmtape serve --tape offline.llmtape.json --mode scripted &
pid=$!
trap 'kill "$pid"' EXIT
base=http://127.0.0.1:4100
curl -fsS --retry 10 --retry-connrefused --retry-delay 1 "$base/__llmtape/health"
curl -fsS "$base/v1/responses" -H 'Content-Type: application/json' \
  -d '{"model":"test","input":"hello"}' | grep -q 'Welcome!'
```
