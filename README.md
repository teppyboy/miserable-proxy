# miserable-proxy

A Rust partial reimplementation of [Mistral Vibe](https://github.com/mistralai/mistral-vibe) (`v3.1.5`) that exposes an OpenAI-compatible HTTP endpoint for [Pi Coding Agent](https://pi.dev) (and any OpenAI Chat Completions client), complete with **multi-account pooling**, **per-account HTTP/HTTPS/SOCKS5 proxies**, automatic failover, and a **Rune** (`anomalyco/rune`) native desktop + WebAssembly management UI.

Licensed under the **Apache License, Version 2.0** ([LICENSE](LICENSE)).

## Features

- **Mistral Vibe Authentication & Credentials**
  - Direct API key lookup (`--api-key`, `MISTRAL_VIBE_API_KEY`, `MISTRAL_API_KEY`, local `./.env`, `$VIBE_HOME/.env`, and OS Keyring compatible with Mistral Vibe's `ai.mistral.vibe` service and Windows Credential Manager WinVault target naming).
  - PKCE browser sign-in (`POST https://console.mistral.ai/api/vibe/sign-in` -> poll -> exchange for API key, persisted to OS Keyring or account store).
  - Experimental CLI OIDC login (`https://auth.mistral.ai`, PKCE + loopback callback, JWKS ID-token validation, proactive refresh, RFC 7009 revocation, and `/v1/users/me/workspaces` tenant discovery injecting `x-external-organization-id` / `x-external-workspace-id`).
  - Account & tenant discovery via `/api/vibe/whoami` (API key) and `/api/vibe/account-context` (OIDC).
- **Multi-Account Pool & Per-Account Proxy Routing**
  - Manage multiple Mistral API keys / accounts simultaneously (`$MISERABLE_PROXY_HOME/accounts.json` or `$VIBE_HOME/miserable-proxy/accounts.json`, atomically written with `0600` permissions on Unix).
  - Configure an independent **HTTP, HTTPS, SOCKS5, or SOCKS5H proxy URL** (with optional authentication, always redacted in logs/UI/API responses) and optional tenant `api_base` per account.
  - Routing strategies: `round_robin`, `priority_failover`, `least_used`, plus per-request pinning via the `x-miserable-account` header.
  - Automatic failover across healthy accounts on HTTP `401`/`403`/`429`/`5xx` or transport errors, with `Retry-After`-aware cooldowns and per-account request/token/latency telemetry.
- **Dynamic Model Catalog & Reasoning Profiles**
  - Tolerant ADR-0014 parsing of Mistral Vibe's `/v1/model-catalog?surface=vibe-code` merged with `/v1/models` and built-in known-model profiles (`mistral-large-4-0`, `mistral-medium-latest`, `zai-glm-5-3`, `zai-glm-5-3-flash`, `deepseek-v4-1-flash-1017`, `mistral-large-2512`, `codestral-latest`, etc.).
  - Exact Mistral Vibe `reasoning_effort` fitting (e.g., fitting `off`/`none` -> `low` and `xhigh`/`max` -> `high` on `mistral-large-4-0`, stripping `reasoning_effort` on non-reasoning models).
- **OpenAI Chat Completions <-> Mistral Vibe Protocol Translation**
  - Strips Mistral-forbidden OpenAI fields (`store`, `stream_options`, `prompt_cache_key`, `service_tier`, tool `strict`), maps `max_completion_tokens` -> `max_tokens`, `developer` -> `system`, `seed` -> `random_seed`, omits `top_p` under greedy sampling (`temperature == 0`), caps requests to Mistral's 8-image limit, backfills missing `tool` message `name`, and bijectively normalizes non-9-character `tool_call_id`s.
  - Replays assistant `reasoning_content` as Mistral `{"type":"thinking",...}` chunks only on models accepting reasoning input.
  - Streams mixed `thinking` + `text` chunks, tool call deltas, usage metrics, `"model_length"` -> `"length"`, and `[DONE]` cleanly into OpenAI SSE format.
  - Emulates Mistral Vibe headers (`User-Agent: mistral-client-python/Mistral-Vibe/3.1.5`, deterministic `x-affinity`), forwards `mistral-correlation-id` and `x-miserable-account-id`, and enforces stream idle timeouts.
- **Rune Native Desktop & Web Management UI (`crates/miserable-ui`)**
  - Built with [Rune](https://github.com/anomalyco/rune) (`rune` + `rune-kit`) for both **native GPU desktop** (`miserable-ui`) and **WebAssembly browser UI** (served directly by `miserable-proxy` at `/ui`).
  - Manage accounts, per-account proxies, browser PKCE sign-in, live `/whoami` connection tests, routing strategy, model catalog refresh, and one-click Pi `models.json` generation/writing.

## Quick Start

### 1. Provide Credentials

Put a default key in `.env`:

```env
MISTRAL_VIBE_API_KEY=your-mistral-vibe-key
```

Or sign in interactively via Mistral Vibe's browser PKCE flow, or add multiple accounts with per-account proxies:

```bash
# Interactive browser sign-in
cargo run -- login --browser

# Add multiple accounts (optionally each with its own HTTP/HTTPS/SOCKS5 proxy)
cargo run -- accounts add --label "Personal" --api-key "<key-1>" --priority 10
cargo run -- accounts add --label "Work" --api-key "<key-2>" --proxy "socks5h://user:pass@127.0.0.1:1080" --priority 20
cargo run -- accounts list
cargo run -- accounts test <account-id>
cargo run -- accounts strategy round_robin   # or priority_failover | least_used
```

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
- `GET/POST/PATCH/DELETE /api/admin/*` (same-origin/Host-guarded Admin Management REST API for the Rune UI; protected by `--proxy-api-key` / `MISERABLE_PROXY_API_KEY` when set)
- `GET /ui/` (Rune WebAssembly management console, served from `--ui-dir` or `./web-dist`; `/ui` redirects to `/ui/`)

> **Security note**: Binding to a non-loopback `--host` (e.g. `0.0.0.0`) requires `--proxy-api-key` / `MISERABLE_PROXY_API_KEY` unless `--allow-insecure-remote` is explicitly passed.

### 4. Launch the Rune Management UI (Native or Web)

**Native desktop UI (GPU-rendered via Rune):**

```bash
cargo run --manifest-path crates/miserable-ui/Cargo.toml -- --server http://127.0.0.1:8787
# Optional env vars / flags: MISERABLE_PROXY_SERVER, MISERABLE_PROXY_API_KEY, --api-key
```

Or launch it through the proxy CLI (automatically forwards `MISERABLE_PROXY_API_KEY` via environment):

```bash
cargo run -- ui --server http://127.0.0.1:8787
```

**WebAssembly Web UI (served at `http://127.0.0.1:8787/ui/`):**

```powershell
# Requires `rustup target add wasm32-unknown-unknown` and `wasm-bindgen-cli` 0.2.129
.\scripts\build-web-ui.ps1 -OutDir web-dist
cargo run -- serve --host 127.0.0.1 --port 8787 --ui-dir web-dist
# Open http://127.0.0.1:8787/ui/
```

### 5. Connect Pi Coding Agent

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
# Proxy unit & mock-upstream integration tests (multi-account, dual HTTP proxies, failover, protocol, auth)
cargo test
cargo clippy --all-targets -- -D warnings

# Rune UI headless unit tests & lint
cargo test --manifest-path crates/miserable-ui/Cargo.toml
cargo clippy --manifest-path crates/miserable-ui/Cargo.toml --all-targets -- -D warnings

# Live end-to-end Pi Coding Agent test suite (requires MISTRAL_VIBE_API_KEY in .env and local `pi` CLI)
cargo test --test live_pi_e2e -- --ignored --nocapture
```

## License

Apache License, Version 2.0. See [LICENSE](LICENSE) for details.
