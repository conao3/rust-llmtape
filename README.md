<p align="center"><img src="docs/assets/banner.png" alt="llmtape: Local HTTP LLM API emulator, deterministic cassette recorder, and fault-injection proxy" width="880"></p>
<p align="center"><strong>Local HTTP LLM API emulator, deterministic cassette recorder, and fault-injection proxy</strong></p>
<p align="center"><a href="https://github.com/conao3/rust-llmtape/actions/workflows/ci.yml"><img src="https://github.com/conao3/rust-llmtape/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI"></a> <a href="LICENSE"><img src="https://img.shields.io/github/license/conao3/rust-llmtape" alt="License: Apache-2.0"></a> <a href="https://github.com/conao3/rust-llmtape/stargazers"><img src="https://img.shields.io/github/stars/conao3/rust-llmtape?style=flat" alt="GitHub stars"></a></p>
<p align="center"><a href="#quick-start">Quick start</a> | <a href="#before-and-after">Before and after</a> | <a href="#commands">Commands</a> | <a href="#fault-injection-and-modes">Fault injection and modes</a> | <a href="#name">Name</a> | <a href="#license">License</a></p>
<h1>llmtape</h1>

Testing LLM clients against live provider APIs is slow, paid, and nondeterministic. Edge cases such as HTTP 429 rate limits (`Retry-After`), multi-turn tool-call loops, thinking blocks, and mid-stream SSE disconnects are hard to trigger on demand. `llmtape` emulates OpenAI (`/v1/chat/completions`, `/v1/responses`), Anthropic (`/v1/messages`), and Google Gemini (`/v1beta/models/{model}:generateContent`, `:streamGenerateContent`) over local HTTP, records sanitized cassettes, and replays responses or injects faults offline with no API keys.

## Quick start

Run a tape directly with Nix:

```bash
nix run github:conao3/rust-llmtape -- serve --tape retry.llmtape.yaml --mode strict-replay
```

Or install from Git with Cargo:

```bash
cargo install --git https://github.com/conao3/rust-llmtape --locked
```

From a local checkout, run `cargo install --path . --locked`.

## Before and after

**Before:** CI tests call live endpoints with `OPENAI_API_KEY` or `ANTHROPIC_API_KEY`, spend API quota on every push, flake when model output shifts, and leave 429 backoff or truncated SSE parsers untested.

**After:** Define a cassette once in `retry.llmtape.yaml` that returns HTTP 429 with `Retry-After: 1` on attempt 1, streams a tool call on attempt 2, and finishes once the client sends the tool result:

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

Validate and serve the tape on `127.0.0.1:4100`:

```bash
llmtape validate retry.llmtape.yaml
llmtape serve --tape retry.llmtape.yaml --mode strict-replay
```

Send a streaming request twice to hit the 429 rate limit and then the SSE tool call, then inspect captured traffic via `/__llmtape/requests`:

```bash
curl -iN http://127.0.0.1:4100/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model":"gpt-test","stream":true,"messages":[{"role":"user","content":"Kyoto weather?"}]}'

curl -s http://127.0.0.1:4100/__llmtape/requests
```

`GET /__llmtape/requests` returns captured provider requests as JSON, including mismatches:

```json
[
  {
    "provider": "openai",
    "path": "/v1/chat/completions",
    "headers": {
      "content-type": "application/json"
    },
    "body": {
      "model": "gpt-test",
      "stream": true,
      "messages": [
        {"role": "user", "content": "Kyoto weather?"}
      ]
    }
  }
]
```

## Commands

All server commands bind `127.0.0.1:4100` by default (`--host`, `--port`) and accept request bodies up to 64 MiB.

| Command | Signature | Purpose |
| --- | --- | --- |
| `serve` | `llmtape serve --tape <FILE> [--mode replay\|strict-replay\|scripted] [--host 127.0.0.1] [--port 4100]` | Serves a YAML or JSON tape offline across all 4 provider routes. |
| `record` | `llmtape record --tape <FILE> [--upstream-openai <URL>] [--upstream-anthropic <URL>] [--upstream-gemini <URL>]` | Forwards live requests, redacts auth headers and `?key=`, and appends completed turns. |
| `validate` | `llmtape validate <TAPE>` | Checks tape syntax, regex/glob matchers, and fault definitions. |
| `inspect` | `llmtape inspect <TAPE>` | Lists each interaction's provider, model, path, and response summary without printing request bodies. |

### Supported provider routes

| Provider | POST path | Streaming |
| --- | --- | --- |
| OpenAI | `/v1/chat/completions` | `stream: true` emits chat deltas and `[DONE]` |
| OpenAI | `/v1/responses` | `stream: true` emits named response events and `[DONE]` |
| Anthropic | `/v1/messages` | `stream: true` emits message and content block events |
| Google Gemini | `/v1beta/models/{model}:generateContent` | Use `:streamGenerateContent?alt=sse` for SSE |

### Recording sessions

Pass one or more upstream origins and point your SDK at http://127.0.0.1:4100:

```bash
llmtape record --tape session.llmtape.yaml \
  --upstream-openai https://api.openai.com \
  --upstream-anthropic https://api.anthropic.com \
  --upstream-gemini https://generativelanguage.googleapis.com
```

The recorder masks `authorization`, `x-api-key`, `x-goog-api-key`, `cookie`, and `?key=` query values with `[REDACTED]` and omits query strings from stored paths. If a client disconnects mid-response, the proxy waits 1 second for upstream completion before canceling without writing a partial turn.

### Control endpoints

| Endpoint | Effect |
| --- | --- |
| `GET /__llmtape/health` | Returns `{"ok":true}` for readiness checks. |
| `GET /__llmtape/requests` | Returns all captured provider requests as a JSON array. |
| `POST /__llmtape/reset` | Clears captured requests and rewinds the replay cursor to 0 (`204 No Content`). |
| `POST /__llmtape/scenario` | Replaces the active offline tape from a JSON body, clears state, and enters `scripted` mode (`409 Conflict` while recording). |

## Fault injection and modes

### Replay modes

- `replay` (default) and `strict-replay`: match turns in tape order. A mismatch or exhausted tape returns HTTP 500 with `cursor`, `expected`, and `actual`, keeping the cursor in place.
- `scripted`: selects the first matching interaction on every request, letting tests reuse rules across retries or multi-turn agent loops.

Matchers support `provider` (`openai`, `anthropic`, `gemini`), `model` (glob with `*` and `?`), `contains`, `regex`, `tool_result` (boolean), `tool_chain` (ordered tool call and result steps with `id`, `name`, `arguments`, and `result`), `path`, and exact JSON `body`. Synthetic `respond` entries also support `thinking` (`text` and base64 `signature`), rendered as Anthropic `thinking` blocks or Gemini `thought` / `thoughtSignature` parts.

### Fault fields

Attach a `fault` object to any interaction (a `status` fault can stand alone without `respond` or `recorded`):

| Field | Effect |
| --- | --- |
| `status` | Returns a provider-formatted error with HTTP 429, 500, 502, 503, or 529. |
| `retry_after` | Sets `Retry-After` in seconds for HTTP 429 (default `1`). |
| `first_byte_delay_ms` | Delays response headers, added on top of `respond.latency_ms`. |
| `chunk_delay_ms` | Waits between SSE frames. |
| `stall_ms` | Pauses once after the 1st SSE frame. |
| `truncate_after_chunks` | Aborts the HTTP response body after N SSE frames. |
| `corrupt_json_chunk` | Cuts the JSON payload of SSE frame N in half (1-indexed) and keeps streaming. |
| `malformed_tool_json` | Emits invalid JSON (`{`) as generated tool call arguments. |
| `truncate_json` | Cuts the response body in half before sending. |

## Name

`llmtape` combines `llm` and `tape`, referencing cassette tape recording and deterministic offline playback for LLM HTTP traffic.

`llmtape` is an independent project and is unaffiliated with OpenAI, Anthropic, or Google.

## License

Licensed under the Apache License 2.0. See [LICENSE](LICENSE) for full terms.
