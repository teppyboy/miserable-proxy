# miserable-proxy

[![CI](https://github.com/teppyboy/miserable-proxy/actions/workflows/ci.yml/badge.svg)](https://github.com/teppyboy/miserable-proxy/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/teppyboy/miserable-proxy)](https://github.com/teppyboy/miserable-proxy/releases)
[![License](https://img.shields.io/badge/license-Apache%202.0-blue.svg)](LICENSE)

`miserable-proxy` is a Rust proxy that reimplements the authentication, model catalog, and chat transport layer of [Mistral Vibe 3.2.3](https://github.com/mistralai/mistral-vibe/releases/tag/v3.2.3) behind an OpenAI-compatible Chat Completions endpoint. It connects [Pi Coding Agent](https://pi.dev) and other OpenAI clients to Mistral Vibe accounts, and includes multi-account pooling, per-account HTTP or SOCKS5 proxies, failover, and a bundled management UI built with [Rune](https://github.com/anomalyco/rune).

## How it works

### Authentication and credentials

The proxy is unattended: `--oidc` forces OIDC; otherwise `--api-key`, an exported `MISTRAL_VIBE_API_KEY` or `MISTRAL_API_KEY`, or `VIBE_AUTH_MECHANISM=api_key` takes precedence over Vibe's saved choice in `$VIBE_HOME/auth_mechanism.json`. In API-key mode it also reads `.env` files and the `ai.mistral.vibe` OS keyring. `miserable-proxy login` defaults to OIDC on Linux and macOS for new setups, and to Mistral Console's API-key browser sign-in on Windows. Use `miserable-proxy login --oidc-flow device --no-browser` on a remote host, or `miserable-proxy login --browser` for API-key sign-in.

OIDC tokens work with the EU and US Mistral API endpoints without changing the token audience. The proxy can reuse Vibe's OS keyring or `$VIBE_HOME/oidc_tokens.json` (`VIBE_TOKEN_STORE=file`); `memory` does not persist tokens across commands. If the token file is corrupt or uses an unsupported format, the proxy leaves it untouched. Move it aside before signing in again. Account context is discovered through `/api/vibe/whoami` for API keys and `/api/vibe/account-context` for OIDC.

### Mutual TLS

The proxy loads Vibe's `$VIBE_HOME/config.d/*.toml` in filename order and applies `$VIBE_HOME/config.toml` last. UTF-8, UTF-16 and UTF-32 byte-order marks are accepted. `client_cert`, `client_key`, and `client_key_passphrase` can be set in TOML; their `VIBE_CLIENT_CERT`, `VIBE_CLIENT_KEY`, and `VIBE_CLIENT_KEY_PASSPHRASE` environment overrides still win. The certificate is presented by every outbound HTTPS client, including model calls, catalog refreshes, sign-in, OIDC, and per-account proxies. Use absolute paths (`~` is expanded). A certificate that cannot be loaded is logged, and connections continue without it.

```toml
client_cert = "~/certs/vibe.pem"
client_key = "~/certs/vibe.key"
```

### Model catalog and protocol translation

For self-hosted deployments, set `enable_builtin_models = false` in `$VIBE_HOME/config.toml` to stop advertising or resolving offline model defaults. Live models can still use known capability metadata.

Model discovery merges Mistral Vibe's `/v1/model-catalog?surface=vibe-code` (ADR-0014) with `/v1/models` and built-in profiles for models such as `mistral-large-4-0`, `zai-glm-5-3`, `zai-glm-5-3-flash` (including the separate `zai-glm-5-3-flash-eu` deployment), `deepseek-v4-1-flash-1017`, `mistral-large-2512`, and `codestral-latest`. Discovered GLM 5.4 and GLM 5.3 Flash Vibe Free deployments get their own capability metadata. Medium 3.5 is no longer advertised offline, but still works when the account lists it. Reasoning effort values are fitted to each model's supported levels: for example, `off` and `none` map to `low` and `xhigh` and `max` map to `high` on `mistral-large-4-0`, while `reasoning_effort` is omitted for models without reasoning support.

Incoming OpenAI Chat Completions requests are translated for Mistral's API before forwarding. The proxy strips fields Mistral rejects (`store`, `stream_options`, `prompt_cache_key`, `service_tier`, and tool `strict`), maps `max_completion_tokens` to `max_tokens`, `developer` to `system`, and `seed` to `random_seed`, forces `top_p` to `1.0` when `temperature` is `0`, caps requests at 8 images, fills in missing tool message names, and bijectively normalizes non-9-character `tool_call_id` values. Assistant `reasoning_content` is replayed as Mistral `thinking` chunks only on models that accept reasoning input. The Mistral provider's `env_http_headers` maps custom chat and model discovery header names to process environment variables and overrides matching `extra_headers` entries case-insensitively.

Mistral counts reasoning tokens against `max_tokens`, so a small client budget can be spent entirely on thinking and end as `finish_reason: "length"`. For reasoning requests the proxy raises `max_tokens` to the model's `max_output_tokens` when the client asked for less (never lowering it) and leaves non-reasoning requests alone; disable this with `--min-reasoning-max-tokens false` or `MISERABLE_PROXY_MIN_REASONING_MAX_TOKENS=0`.

Streaming responses translate mixed `thinking` and `text` chunks, tool call deltas, usage statistics, `"model_length"` finish reasons (mapped to `"length"`), and `[DONE]` into OpenAI SSE frames. Transient upstream SSE errors can be retried in the first five seconds after upstream headers arrive, before any completion data is sent. After output starts, errors are forwarded instead of replaying the request. Upstream requests send Mistral Vibe's `User-Agent` (`mistral-client-python/Mistral-Vibe/3.2.3`) and deterministic `x-affinity` headers, forward `mistral-correlation-id` and `x-miserable-account-id`, and enforce stream idle timeouts.

Mistral decides whether a call is billed as Vibe Code usage or as pay-as-you-go API usage from the request body, not from the credential or User-Agent. A request carrying `metadata.call_type` charges the account's Vibe plan allowance; the same request without it charges API usage, even on a Vibe key. The proxy always sends Vibe's request metadata (`call_type: "main_call"`, `entrypoint: "cli"`, `client_name`/`client_version`, version, OS, OS version, architecture, and a `session_id` derived from the affinity key), so proxied calls show up as Vibe Code usage in `/v1/billing/budget` (`vibe_budget`) instead of API usage (`api_budget`).

Upstream requests always ask for `stream: true`, exactly like Vibe: Mistral only emits its native thinking, tool-call, and usage deltas on the streaming path. A client that sent `stream: false` still receives one complete JSON completion, which the proxy assembles from the translated stream. Client fields Vibe itself does not send (`stop`, `response_format`, `tool_choice`, `seed`, ...) are preserved rather than dropped.

### Multi-account pool and per-account proxies

Accounts are stored in `$MISERABLE_PROXY_HOME/accounts.json` (or `$VIBE_HOME/miserable-proxy/accounts.json`), written atomically with `0600` permissions on Unix. Each account can define its own `http://`, `https://`, `socks5://`, or `socks5h://` proxy URL and optional tenant `api_base`. API keys and proxy passwords are masked or redacted in logs, CLI tables, and Admin API responses.

Traffic can be routed with `round_robin`, `priority_failover`, or `least_used`, or pinned per request via the `x-miserable-account` header. On HTTP `401`, `403`, `429`, `5xx`, or transport failures, the pool applies `Retry-After`-aware cooldowns and fails over to the next healthy account while tracking per-account requests, tokens, and latency.

A `401` whose body says the key was rotated, expired, or revoked marks the account as permanently failed instead of cooling it down: selection skips it, the reason appears in `accounts list`, the Admin API, and the UI, and the account returns only after an admin updates the key or re-enables it.

### Plan usage and quota

`GET /v1/usage` (also `/usage`, bearer-protected when `--proxy-api-key` is set) and `GET /api/admin/usage` read Mistral billing for one account and return both a human-readable summary and CLIProxyAPI's normalized quota shape. Billing is organization-wide, so the first enabled account is used unless `?account=<id>` names another one; results are cached for 60 seconds and `?refresh=true` forces a re-read.

The response carries `plan`, `plan_name`, `payg_enabled`, `vibe_budget`, `api_budget` (each with `usage_percentage`, `initial_budget`, `currency`, `reset_at`, `payg_enabled`), a `subscription` object with `plan`, plus the normalized `groups`/`summary` arrays (`displayName`, `buckets` with `remainingFraction`/`resetTime`/`description`, and `summary` metrics). `available: false` with an `error` means the deployment, plan, or credential does not expose billing. The Rune UI shows the same data in its plan usage panel on the Accounts page.

Because the response already matches CLIProxyAPI's `QuotaFetchResponse`, a declarative quota probe needs no field mapping. Add it to the credential metadata of the `openai-compatibility` entry that points at this proxy:

```yaml
metadata:
  quota_probe:
    method: GET
    url: http://127.0.0.1:8787/v1/usage
    header:
      Authorization: "Bearer $TOKEN$"
```

CLIProxyAPI then reports the plan and both allowance buckets through `/v0/management/quota/*` without a native plugin.

### Management UI

The `crates/miserable-ui` crate builds with Rune into both a native GPU desktop binary (`miserable-ui`) and a WebAssembly app bundled into `miserable-proxy`. Release binaries serve gzip-compressed WASM, JS, and Inter font assets at `/ui/` with `ETag` caching and need no external `web-dist/` directory. You can override the embedded bundle at runtime with `--ui-dir`. The UI covers account and proxy management, browser PKCE sign-in, live `/whoami` checks, the plan usage panel (Vibe allowance and API usage with reset dates), routing strategy changes, model catalog refreshes, and Pi `models.json` generation.

## Installation

### Prebuilt binaries

Download release archives from [GitHub Releases](https://github.com/teppyboy/miserable-proxy/releases):

| OS | Target | Archive |
| --- | --- | --- |
| Windows | `x86_64-pc-windows-msvc` | `.zip` |
| Linux (static, amd64) | `x86_64-unknown-linux-musl` | `.tar.gz` |
| Linux (static, arm64) | `aarch64-unknown-linux-musl` | `.tar.gz` |
| Linux (glibc) | `x86_64-unknown-linux-gnu` | `.tar.gz` |
| macOS (Apple Silicon) | `aarch64-apple-darwin` | `.tar.gz` |
| macOS (Intel) | `x86_64-apple-darwin` | `.tar.gz` |

The musl builds are fully static and run on any Linux distribution; the `gnu` archive needs glibc >= 2.39. Each archive contains `miserable-proxy` with the WebAssembly UI embedded, `LICENSE`, `README.md`, and `.env.example`; desktop targets also ship `miserable-ui`. SHA-256 checksums are published in `SHA256SUMS.txt`.

### Container image

Release tags publish a multi-arch image (`linux/amd64`, `linux/arm64`) to GitHub Container Registry:

```bash
docker run -d --name miserable-proxy \
  -p 8787:8787 \
  -e MISERABLE_PROXY_API_KEY=local-proxy-token \
  -e MISTRAL_VIBE_API_KEY=your-mistral-vibe-key \
  -v miserable-proxy-data:/data \
  ghcr.io/teppyboy/miserable-proxy:latest
```

The image runs as uid `10001`, listens on `8787`, keeps `accounts.json` under `/data`, and healthchecks `/health`. Since it binds `0.0.0.0`, `MISERABLE_PROXY_API_KEY` is required; an unauthenticated non-loopback bind is refused. `/health` returns `503` while no account is usable, so seed one with `MISTRAL_VIBE_API_KEY` (or `MISTRAL_VIBE_API_KEYS`) or add it from the CLI or `/ui/`. Build locally with `docker build -t miserable-proxy .`; the build compiles the Web UI when `web-dist/` is missing.

Or with Compose:

```yaml
services:
  miserable-proxy:
    image: ghcr.io/teppyboy/miserable-proxy:latest
    ports:
      - "127.0.0.1:8787:8787"
    environment:
      MISERABLE_PROXY_API_KEY: local-proxy-token
      MISTRAL_VIBE_API_KEY: your-mistral-vibe-key
    volumes:
      - miserable-proxy-data:/data
    restart: unless-stopped

volumes:
  miserable-proxy-data:
```

### Building from source

Install the WebAssembly target and matching `wasm-bindgen-cli` version before building the bundled UI:

```bash
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.129 --locked
```

Build the WebAssembly UI into `web-dist/`:

```bash
# Linux, macOS, or Git Bash
./scripts/build-web-ui.sh --out web-dist
```

```powershell
# Windows PowerShell
.\scripts\build-web-ui.ps1 -OutDir web-dist
```

Build `miserable-proxy` with the Web UI embedded (`build.rs` picks up `web-dist/` automatically when present; `--features require-embedded-ui` fails the build if the bundle is missing):

```bash
cargo build --release --features require-embedded-ui
```

To also build the native desktop UI binary:

```bash
cargo build --release --manifest-path crates/miserable-ui/Cargo.toml
```

Backend development builds (`cargo build` or `cargo test`) still work without building `web-dist/` first.

## Quick start

The examples below invoke `miserable-proxy` directly. If you are running from a source checkout, replace `miserable-proxy` with `cargo run --`.

### 1. Authenticate

Add a default key to `.env`:

```env
MISTRAL_VIBE_API_KEY=your-mistral-vibe-key
```

Alternatively, sign in through Mistral Vibe's browser PKCE flow or check your resolved credentials and catalog:

```bash
miserable-proxy login --browser
miserable-proxy status
miserable-proxy models
```

### 2. Start the proxy

```bash
miserable-proxy serve --host 127.0.0.1 --port 8787
```

### 3. Connect Pi Coding Agent

Generate a provider snippet for stock Pi or a minimal config for `pi-openai-model-discovery` (`--dynamic`), or merge it straight into `~/.pi/agent/models.json` while keeping your existing providers intact:

```bash
# Print full models.json snippet
miserable-proxy pi-config

# Print minimal snippet for pi-openai-model-discovery
miserable-proxy pi-config --dynamic

# Merge directly into ~/.pi/agent/models.json
miserable-proxy pi-config --write
```

Run Pi against the local proxy:

```bash
pi --provider mistral-vibe --model mistral-large-4-0
```

### 4. Open the management UI

With a release binary or a source build compiled after building `web-dist/`, open `http://127.0.0.1:8787/ui/` in your browser. During UI development, pass `--ui-dir web-dist` to `miserable-proxy serve` to serve files directly from disk without rebuilding the proxy binary.

To launch the native Rune desktop app instead:

```bash
miserable-proxy ui --server http://127.0.0.1:8787
```

Or run the UI binary directly (accepts `--server`, `--api-key`, `MISERABLE_PROXY_SERVER`, and `MISERABLE_PROXY_API_KEY`):

```bash
miserable-ui --server http://127.0.0.1:8787
```

## Managing accounts and proxies

Add multiple Mistral API keys, attach independent proxies, test connectivity, and switch routing strategies from the CLI or the management UI:

```bash
miserable-proxy accounts add --label "Personal" --api-key "<key-1>" --priority 10
miserable-proxy accounts add --label "Work" --api-key "<key-2>" --proxy "socks5h://user:pass@127.0.0.1:1080" --priority 20
miserable-proxy accounts list
miserable-proxy accounts test <account-id>
miserable-proxy accounts set-proxy <account-id> --proxy "http://user:pass@127.0.0.1:8080"
miserable-proxy accounts disable <account-id>
miserable-proxy accounts enable <account-id>
miserable-proxy accounts strategy priority_failover   # round_robin | priority_failover | least_used
miserable-proxy accounts remove <account-id>
```

To pin a single chat completion request to a specific account, send its ID in the `x-miserable-account` HTTP header.

## HTTP endpoints

| Endpoint | Purpose |
| --- | --- |
| `GET /health` | Service status, version, upstream URL, and usable account count; returns `503` when no account is usable |
| `GET /v1/models` | OpenAI model list with context, vision, and reasoning metadata |
| `GET /v1/models/{id}` | Single model metadata lookup |
| `POST /v1/chat/completions` | Streaming and non-streaming OpenAI Chat Completions proxy |
| `GET /v1/usage` | Plan and allowance read from Mistral billing, in CLIProxyAPI's normalized quota shape |
| `GET/POST/PATCH/DELETE /api/admin/*` | Admin REST API used by the Rune UI |
| `GET /ui/` | Embedded Rune WebAssembly management UI (`/ui` redirects to `/ui/`) |

Binding `--host` to a non-loopback address such as `0.0.0.0` is refused unless you configure `--proxy-api-key` (`MISERABLE_PROXY_API_KEY`) or explicitly pass `--allow-insecure-remote`. Admin routes enforce same-origin `Origin` and `Host` checks, never send permissive CORS headers, and require the bearer token when `--proxy-api-key` is set.

## Configuration

| Environment variable | Default | Description |
| --- | --- | --- |
| `MISTRAL_VIBE_API_KEY` | unset | Default Mistral API key (checked before `MISTRAL_API_KEY`) |
| `MISTRAL_API_KEY` | unset | Fallback Mistral API key |
| `VIBE_HOME` | `~/.vibe` | Mistral Vibe config directory (`config.toml` and `.env`) |
| `MISERABLE_PROXY_HOME` | `$VIBE_HOME/miserable-proxy` | Base directory for `accounts.json` |
| `MISERABLE_PROXY_ACCOUNTS_FILE` | `$MISERABLE_PROXY_HOME/accounts.json` | Explicit path to the multi-account pool JSON file |
| `MISERABLE_PROXY_HOST` | `127.0.0.1` | Bind host for `serve` |
| `MISERABLE_PROXY_PORT` | `8787` | Bind port for `serve` |
| `MISERABLE_PROXY_API_KEY` | unset | Bearer token required on OpenAI and Admin API routes |
| `MISERABLE_PROXY_MIN_REASONING_MAX_TOKENS` | `true` | Raise reasoning requests' `max_tokens` to the model's max output tokens; `0`/`false` disables |
| `MISERABLE_PROXY_UPSTREAM` | `https://api.mistral.ai/v1` | Upstream Mistral API base URL |
| `MISERABLE_PROXY_CONSOLE_URL` | `https://console.mistral.ai` | Mistral Console base URL for sign-in and `/whoami` |
| `MISERABLE_PROXY_UI_DIR` | unset | Disk directory override for `/ui/` static assets |
| `MISERABLE_PROXY_SERVER` | `http://127.0.0.1:8787` | Target proxy URL for `miserable-ui` |
| `VIBE_CLIENT_CERT` | unset | PEM client certificate for mTLS; may also contain the private key |
| `VIBE_CLIENT_KEY` | unset | PEM private key for `VIBE_CLIENT_CERT` when stored separately |
| `VIBE_CLIENT_KEY_PASSPHRASE` | unset | Passphrase for an encrypted PKCS#8 client key |
| `VIBE_CLI_OIDC_ENABLED` | On except Windows | Default login mode when no choice is saved; use `0`, `false`, `no`, or `off` to opt out |
| `VIBE_AUTH_MECHANISM` | unset | Set `api_key` for an unattended run without changing the saved Vibe choice |
| `VIBE_CLI_OIDC_FLOW` | `auto` | `browser` or `device`; auto selects device for SSH or Linux without a display |
| `VIBE_TOKEN_STORE` | auto | `keyring`, `file` (`$VIBE_HOME/oidc_tokens.json`), or process-only `memory` |

## Development and testing

```bash
# Proxy unit and mock-upstream integration tests
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings

# Embedded Web UI verification (after building web-dist/)
cargo test --locked --features require-embedded-ui
cargo clippy --locked --all-targets --features require-embedded-ui -- -D warnings

# Rune UI headless tests and lint
cargo test --locked --manifest-path crates/miserable-ui/Cargo.toml
cargo clippy --locked --manifest-path crates/miserable-ui/Cargo.toml --all-targets -- -D warnings

# Live end-to-end Pi Coding Agent suite (requires MISTRAL_VIBE_API_KEY in .env and local `pi` CLI)
cargo test --test live_pi_e2e -- --ignored --nocapture
```

## License

Apache License, Version 2.0. See [LICENSE](LICENSE).
