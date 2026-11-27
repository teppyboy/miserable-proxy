# miserable-proxy

A Rust partial reimplementation of [Mistral Vibe](https://github.com/mistralai/mistral-vibe) (`v3.1.5`) that exposes an OpenAI-compatible HTTP endpoint for [Pi Coding Agent](https://pi.dev) (and any other OpenAI Chat Completions client).

## What It Reimplements from Mistral Vibe

- **Mistral Vibe Authentication & Credentials**
  - Direct API key lookup (`--api-key`, `MISTRAL_VIBE_API_KEY`, `MISTRAL_API_KEY`, local `./.env`, `$VIBE_HOME/.env`, and OS Keyring compatible with Mistral Vibe's `ai.mistral.vibe` service and Windows Credential Manager WinVault target naming).
  - PKCE browser sign-in (`POST https://console.mistral.ai/api/vibe/sign-in` -> poll -> exchange for API key, persisted to OS Keyring with `$VIBE_HOME/.env` fallback).
  - Experimental CLI OIDC login (`https://auth.mistral.ai`, PKCE + loopback callback, JWKS ID-token validation, proactive refresh, RFC 7009 revocation, and `/v1/users/me/workspaces` tenant discovery injecting `x-external-organization-id` / `x-external-workspace-id`).
  - Account & tenant discovery via `/api/vibe/whoami` (API key) and `/api/vibe/account-context` (OIDC).
- **Dynamic Model Catalog & Reasoning Profiles**
  - Tolerant ADR-0014 parsing of Mistral Vibe's `/v1/model-catalog?surface=vibe-code` merged with `/v1/models` and shipped known-model profiles (`mistral-large-4-0`, `mistral-medium-latest`, `zai-glm-5-3`, `zai-glm-5-3-flash`, `deepseek-v4-1-flash-1017`, `mistral-large-2512`, `codestral-latest`, etc.).
  - Model alias resolution (e.g., `mistral-vibe-cli-latest` -> `mistral-medium-latest`, `mistral-large-4` -> `mistral-large-4-0`).
  - Exact Mistral Vibe `reasoning_effort` fitting (e.g., fitting `off`/`none` -> `low` and `xhigh`/`max` -> `high` on `mistral-large-4-0`, stripping `reasoning_effort` on non-reasoning models).
- **OpenAI Chat Completions <-> Mistral Vibe Protocol Translation**
  - Translates OpenAI requests into strict Mistral payloads: strips Mistral-forbidden fields (`store`, `stream_options`, `prompt_cache_key`, `service_tier`, tool `strict`), maps `max_completion_tokens` -> `max_tokens`, `developer` -> `system`, `seed` -> `random_seed`, omits `top_p` under greedy sampling (`temperature == 0`), caps requests to Mistral's 8-image limit, backfills missing `tool` message `name` from prior assistant `tool_calls`, and bijectively normalizes non-9-character `tool_call_id`s.
  - Replays assistant `reasoning_content` back as Mistral `{"type":"thinking",...}` chunks only when the target model accepts reasoning input.
  - Translates Mistral streaming SSE and non-streaming responses (`content` arrays mixing `thinking` and `text` chunks, mid-stream `list`/`str` switches, `"model_length"` -> `"length"`, tool call delta normalization, usage reporting) into clean OpenAI Chat Completions chunks (`delta.reasoning_content`, `delta.content`, `delta.tool_calls`, `[DONE]`).
  - Sends Mistral Vibe headers (`User-Agent: mistral-client-python/Mistral-Vibe/3.1.5`, `x-affinity` for KV-cache locality), captures/forwards `mistral-correlation-id`, and implements Mistral Vibe's retry/backoff policy (`Retry-After`, transient 429/5xx) and stream idle timeout guard.

## Quick Start

### 1. Provide Credentials

Put your key in `.env`:

```env
MISTRAL_VIBE_API_KEY=your-mistral-vibe-key
```

Or sign in interactively using Mistral Vibe's browser flow:

```bash
cargo run -- login --browser
```

(Also supports `login --oidc` and `login --api-key <KEY>`.)

### 2. Inspect Status & Models

```bash
cargo run -- status
cargo run -- models
```

### 3. Start the OpenAI-Compatible Proxy

```bash
cargo run -- serve --host 127.0.0.1 --port 8787
```

Exposed endpoints:
- `GET /health`
- `GET /v1/models` (includes rich metadata for `pi-openai-model-discovery`)
- `GET /v1/models/{id}`
- `POST /v1/chat/completions` (streaming & non-streaming)

### 4. Connect Pi Coding Agent

Generate a Pi provider configuration snippet (explicit models list for stock Pi, or `--dynamic` for `pi-openai-model-discovery`):

```bash
# Print full models.json snippet
cargo run -- pi-config

# Print minimal snippet for pi-openai-model-discovery
cargo run -- pi-config --dynamic

# Merge directly into ~/.pi/agent/models.json (preserving existing providers)
cargo run -- pi-config --write
```

Then run Pi against the local proxy:

```bash
pi --provider mistral-vibe --model mistral-large-4-0
```

## Testing

```bash
# Unit & mock-upstream integration tests (no network required)
cargo test

# Lint check
cargo clippy --all-targets -- -D warnings
```
