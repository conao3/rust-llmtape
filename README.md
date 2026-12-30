<p align="center"><img src="docs/assets/banner.png" alt="llmtape: Local HTTP LLM API emulator, deterministic cassette recorder, and fault-injection proxy" width="880"></p>
<p align="center"><strong>Local HTTP LLM API emulator, deterministic cassette recorder, and fault-injection proxy</strong></p>
<p align="center"><a href="https://github.com/conao3/rust-llmtape/actions/workflows/ci.yml"><img src="https://github.com/conao3/rust-llmtape/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI"></a> <a href="LICENSE"><img src="https://img.shields.io/github/license/conao3/rust-llmtape" alt="License: Apache-2.0"></a> <a href="https://github.com/conao3/rust-llmtape/stargazers"><img src="https://img.shields.io/github/stars/conao3/rust-llmtape?style=flat" alt="GitHub stars"></a></p>
<p align="center"><a href="#quick-start">Quick start</a> | <a href="#example-workflow">Example workflow</a> | <a href="#capabilities">Capabilities</a> | <a href="#license">License</a></p>
<h1>llmtape</h1>

Testing LLM clients against live provider endpoints is slow, nondeterministic, and expensive, and reproducing edge cases like HTTP 429 rate limits, multi-turn tool calls, or mid-stream disconnects is hard to trigger reliably. `llmtape` runs a local loopback HTTP emulator, cassette recorder/replayer, and fault-injection proxy for OpenAI, Anthropic, and Gemini clients. Every replay runs completely offline with no API keys required beyond loopback.

## Quick start

`llmtape` is installed from source or via its Nix flake (`packages.default` and `apps.default`).

### Install with Cargo

```bash
git clone https://github.com/conao3/rust-llmtape
cd rust-llmtape
cargo install --locked --path .
```

### Run with Nix

```bash
nix run github:conao3/rust-llmtape -- --help
```

## Example workflow

### 1. Record a cassette against an upstream provider

Point your client at `llmtape` while forwarding to OpenAI, Anthropic, or Gemini:

```bash
llmtape record \
  --tape fixtures/chat.tape \
  --upstream-openai https://api.openai.com
```

Swap `--upstream-openai` for `--upstream-anthropic <URL>` or `--upstream-gemini <URL>` to record Anthropic or Gemini traffic.

### 2. Replay deterministically offline

Serve the recorded cassette locally on `127.0.0.1:4100` (default host and port):

```bash
llmtape serve \
  --tape fixtures/chat.tape \
  --mode replay \
  --host 127.0.0.1 \
  --port 4100
```

### Serve modes

| Mode | Behavior |
| --- | --- |
| `replay` | Matches incoming client requests against recorded cassette entries and returns saved responses. |
| `strict-replay` | Enforces strict matching against the cassette and fails immediately on unexpected requests. |
| `scripted` | Executes deterministic test scenarios such as returning HTTP 429 on the first attempt, replaying tool calls, or cutting a connection mid-stream. |

## Capabilities

- Multi-provider HTTP support for OpenAI, Anthropic, and Gemini API clients.
- Deterministic cassette recording via `llmtape record --tape <file> --upstream-openai|--upstream-anthropic|--upstream-gemini <URL>`.
- Offline replay and fault injection via `llmtape serve --tape <file> --mode replay|strict-replay|scripted [--host 127.0.0.1] [--port 4100]`.
- Reproducible failure testing for rate limits (429), retry backoffs, tool-call round trips, and truncated streams.
- Loopback-only test execution suitable for air-gapped CI pipelines with zero external credentials.

## License

Licensed under the Apache License 2.0. See [LICENSE](LICENSE) for full terms.
