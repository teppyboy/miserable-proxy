//! CLI entrypoint for `miserable-proxy`.

use std::fmt as stdfmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Command as ProcessCommand;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use tracing_subscriber::{fmt, EnvFilter};

use miserable_proxy::{
    accounts::{
        redact_proxy_url, AccountPool, NewAccountInput, RoutingStrategy, UpdateAccountInput,
    },
    auth::{
        whoami::{derive_user_plan, sanitize_tenant_url},
        AuthManager, CredentialKind,
    },
    catalog::ModelCatalog,
    config::{ProxyConfig, DEFAULT_LISTEN_HOST, DEFAULT_LISTEN_PORT, VIBE_VERSION},
    server::{
        self,
        pi_config::{
            build_pi_models_file_json, default_pi_models_path, merge_into_pi_models_file,
            PiProviderOptions,
        },
        routes::{refresh_catalog_now, AppState},
    },
    upstream::MistralUpstreamClient,
};

#[derive(Parser)]
#[command(
    name = "miserable-proxy",
    version,
    about = "Rust partial reimplementation of Mistral Vibe exposing an OpenAI-compatible proxy for Pi coding agent"
)]
struct Cli {
    /// Override Mistral API key directly (discouraged in shared shells; prefer .env or keyring).
    #[arg(long, global = true)]
    api_key: Option<String>,

    /// Path to an additional .env file to load credentials from.
    #[arg(long, global = true)]
    env_file: Option<PathBuf>,

    /// Path to persisted multi-account pool JSON file (accounts.json).
    #[arg(long, global = true, env = "MISERABLE_PROXY_ACCOUNTS_FILE")]
    accounts_file: Option<PathBuf>,

    /// Override upstream Mistral API base URL (default: https://api.mistral.ai/v1).
    #[arg(long, global = true)]
    upstream: Option<String>,

    /// Override Mistral console base URL for browser sign-in and whoami.
    #[arg(long, global = true)]
    console_url: Option<String>,

    /// Force CLI OIDC authentication mode.
    #[arg(long, global = true)]
    oidc: bool,

    /// Verbose debug logging.
    #[arg(short, long, global = true)]
    verbose: bool,

    #[command(subcommand)]
    command: Command,
}

impl stdfmt::Debug for Cli {
    fn fmt(&self, f: &mut stdfmt::Formatter<'_>) -> stdfmt::Result {
        f.debug_struct("Cli")
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("env_file", &self.env_file)
            .field("accounts_file", &self.accounts_file)
            .field("upstream", &self.upstream)
            .field("console_url", &self.console_url)
            .field("oidc", &self.oidc)
            .field("verbose", &self.verbose)
            .field("command", &self.command)
            .finish()
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start the local OpenAI-compatible HTTP proxy server.
    Serve(ServeArgs),
    /// Sign in to Mistral Vibe via browser PKCE, CLI OIDC, or an API key.
    Login(LoginArgs),
    /// Remove stored Mistral Vibe credentials (keyring, ~/.vibe/.env, and OIDC session).
    Logout,
    /// Show resolved credential status, Mistral account plan (/whoami), and upstream config.
    Status,
    /// Fetch and display available Mistral Vibe models from the model catalog.
    Models(ModelsArgs),
    /// Generate or merge a Pi Coding Agent models.json provider entry.
    PiConfig(PiConfigArgs),
    /// Manage the multi-account / multi-API-key pool and per-account proxies.
    Accounts(AccountsArgs),
    /// Launch the native Rune desktop dashboard or open the Web UI in your browser.
    Ui(UiArgs),
}

#[derive(Args)]
struct ServeArgs {
    /// Bind address (default: 127.0.0.1).
    #[arg(long, env = "MISERABLE_PROXY_HOST", default_value = DEFAULT_LISTEN_HOST)]
    host: String,

    /// Bind port (default: 8787).
    #[arg(long, env = "MISERABLE_PROXY_PORT", default_value_t = DEFAULT_LISTEN_PORT)]
    port: u16,

    /// Optional bearer token required from downstream clients (Pi) and Admin API.
    #[arg(long, env = "MISERABLE_PROXY_API_KEY")]
    proxy_api_key: Option<String>,

    /// Explicitly allow binding to a non-loopback address without `--proxy-api-key`.
    #[arg(long)]
    allow_insecure_remote: bool,

    /// Default model used if a request supplies an empty model name.
    #[arg(long)]
    default_model: Option<String>,

    /// Disable automatic 9-character alphanumeric tool_call_id normalization.
    #[arg(long)]
    no_normalize_tool_ids: bool,

    /// Raise a reasoning request's `max_tokens` to the model's maximum output tokens when the
    /// client asked for less. Pass `false` (or set the env var to `0`) to disable.
    #[arg(
        long,
        env = "MISERABLE_PROXY_MIN_REASONING_MAX_TOKENS",
        default_value_t = true,
        action = clap::ArgAction::Set,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    min_reasoning_max_tokens: bool,

    /// HTTP request timeout in seconds.
    #[arg(long)]
    timeout_secs: Option<u64>,

    /// Skip fetching the remote model catalog during startup.
    #[arg(long)]
    no_startup_catalog_refresh: bool,

    /// Directory containing the built Rune Web UI static bundle (`web-dist`).
    #[arg(long, env = "MISERABLE_PROXY_UI_DIR")]
    ui_dir: Option<PathBuf>,
}

impl stdfmt::Debug for ServeArgs {
    fn fmt(&self, f: &mut stdfmt::Formatter<'_>) -> stdfmt::Result {
        f.debug_struct("ServeArgs")
            .field("host", &self.host)
            .field("port", &self.port)
            .field(
                "proxy_api_key",
                &self.proxy_api_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("allow_insecure_remote", &self.allow_insecure_remote)
            .field("default_model", &self.default_model)
            .field("no_normalize_tool_ids", &self.no_normalize_tool_ids)
            .field("min_reasoning_max_tokens", &self.min_reasoning_max_tokens)
            .field("timeout_secs", &self.timeout_secs)
            .field(
                "no_startup_catalog_refresh",
                &self.no_startup_catalog_refresh,
            )
            .field("ui_dir", &self.ui_dir)
            .finish()
    }
}

#[derive(Args)]
struct LoginArgs {
    /// Force Mistral Vibe's API-key browser sign-in instead of OIDC.
    #[arg(long, conflicts_with_all = ["oidc_login", "set_api_key"])]
    browser: bool,

    /// Use OIDC sign-in; optionally select browser, device or auto.
    #[arg(long = "oidc-flow", num_args = 0..=1, default_missing_value = "browser", conflicts_with_all = ["browser", "set_api_key"])]
    oidc_login: Option<OidcFlow>,

    /// Save an API key directly instead of browser sign-in.
    #[arg(long = "set-api-key", value_name = "KEY")]
    set_api_key: Option<String>,

    /// Print the sign-in URL without launching a browser window automatically.
    #[arg(long)]
    no_browser: bool,

    /// Persist API key to a specific .env file instead of OS keyring.
    #[arg(long)]
    save_env: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum OidcFlow {
    Auto,
    Browser,
    Device,
}

fn resolve_oidc_flow(
    requested: Option<OidcFlow>,
    get_env: impl Fn(&str) -> Option<String>,
    linux: bool,
) -> Result<OidcFlow> {
    let preference = match requested {
        Some(flow) => flow,
        None => match get_env("VIBE_CLI_OIDC_FLOW")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "" | "auto" => OidcFlow::Auto,
            "browser" => OidcFlow::Browser,
            "device" => OidcFlow::Device,
            _ => bail!("VIBE_CLI_OIDC_FLOW must be auto, browser, or device"),
        },
    };
    if preference != OidcFlow::Auto {
        return Ok(preference);
    }
    let present = |name| get_env(name).is_some_and(|value| !value.is_empty());
    let has_display = ["DISPLAY", "WAYLAND_DISPLAY"].into_iter().any(present);
    let ssh = ["SSH_CONNECTION", "SSH_TTY", "SSH_CLIENT"]
        .into_iter()
        .any(present);
    Ok(if !has_display && (linux || ssh) {
        OidcFlow::Device
    } else {
        OidcFlow::Browser
    })
}

impl stdfmt::Debug for LoginArgs {
    fn fmt(&self, f: &mut stdfmt::Formatter<'_>) -> stdfmt::Result {
        f.debug_struct("LoginArgs")
            .field("browser", &self.browser)
            .field("oidc_login", &self.oidc_login)
            .field(
                "set_api_key",
                &self.set_api_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("no_browser", &self.no_browser)
            .field("save_env", &self.save_env)
            .finish()
    }
}

#[derive(Debug, Args)]
struct ModelsArgs {
    /// Output raw OpenAI /v1/models JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct PiConfigArgs {
    /// Provider key name in Pi's models.json.
    #[arg(long, default_value = "mistral-vibe")]
    provider: String,

    /// Proxy base URL written into Pi's models.json.
    #[arg(long, default_value = "http://127.0.0.1:8787/v1")]
    base_url: String,

    /// API key placeholder or proxy bearer token for Pi's models.json.
    #[arg(long, default_value = "miserable-proxy")]
    api_key: String,

    /// Emit minimal provider config for pi-openai-model-discovery (no explicit models[] array).
    #[arg(long)]
    dynamic: bool,

    /// Merge into Pi's models.json file instead of only printing to stdout.
    #[arg(long)]
    write: bool,

    /// Custom target path when using --write (defaults to ~/.pi/agent/models.json).
    #[arg(long)]
    path: Option<PathBuf>,
}

impl stdfmt::Debug for PiConfigArgs {
    fn fmt(&self, f: &mut stdfmt::Formatter<'_>) -> stdfmt::Result {
        f.debug_struct("PiConfigArgs")
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("api_key", &"[REDACTED]")
            .field("dynamic", &self.dynamic)
            .field("write", &self.write)
            .field("path", &self.path)
            .finish()
    }
}

#[derive(Args)]
struct AccountsArgs {
    #[command(subcommand)]
    action: AccountCommand,
}

impl stdfmt::Debug for AccountsArgs {
    fn fmt(&self, f: &mut stdfmt::Formatter<'_>) -> stdfmt::Result {
        f.debug_struct("AccountsArgs")
            .field("action", &self.action)
            .finish()
    }
}

#[derive(Debug, Subcommand)]
enum AccountCommand {
    /// List configured accounts in the pool (keys and proxy passwords are always redacted).
    List,
    /// Add a new API-key account to the persistent pool.
    Add(AccountAddArgs),
    /// Remove an account by ID.
    Remove {
        /// Account ID (e.g. `acc_1a2b3c4d`).
        id: String,
    },
    /// Enable an account by ID.
    Enable {
        /// Account ID.
        id: String,
    },
    /// Disable an account by ID.
    Disable {
        /// Account ID.
        id: String,
    },
    /// Set or clear a per-account HTTP/HTTPS/SOCKS5 proxy URL.
    SetProxy(AccountSetProxyArgs),
    /// Test an account's credential and proxy live against Mistral Console / API.
    Test {
        /// Account ID.
        id: String,
    },
    /// Set the pool routing strategy (`round_robin`, `priority_failover`, `least_used`).
    Strategy {
        /// Routing strategy name.
        strategy: String,
    },
}

#[derive(Args)]
struct AccountAddArgs {
    /// Human-readable label for this account.
    #[arg(long)]
    label: String,

    /// Mistral API key.
    #[arg(long)]
    api_key: String,

    /// Optional per-account proxy URL (`http://`, `https://`, `socks5://`, `socks5h://`).
    #[arg(long)]
    proxy: Option<String>,

    /// Optional per-account Mistral API base URL override.
    #[arg(long)]
    api_base: Option<String>,

    /// Optional per-account Mistral Console base URL override.
    #[arg(long)]
    console_url: Option<String>,

    /// Routing priority (lower = higher priority; default 100).
    #[arg(long, default_value_t = 100)]
    priority: u32,

    /// Round-robin weight (>= 1; default 1).
    #[arg(long, default_value_t = 1)]
    weight: u32,
}

impl stdfmt::Debug for AccountAddArgs {
    fn fmt(&self, f: &mut stdfmt::Formatter<'_>) -> stdfmt::Result {
        f.debug_struct("AccountAddArgs")
            .field("label", &self.label)
            .field("api_key", &"[REDACTED]")
            .field("proxy", &self.proxy.as_deref().map(redact_proxy_url))
            .field("api_base", &self.api_base)
            .field("console_url", &self.console_url)
            .field("priority", &self.priority)
            .field("weight", &self.weight)
            .finish()
    }
}

#[derive(Args)]
struct AccountSetProxyArgs {
    /// Account ID.
    id: String,

    /// Proxy URL (`http://`, `https://`, `socks5://`, `socks5h://`).
    #[arg(long, conflicts_with = "clear")]
    proxy: Option<String>,

    /// Clear any configured proxy for this account.
    #[arg(long, conflicts_with = "proxy")]
    clear: bool,
}

impl stdfmt::Debug for AccountSetProxyArgs {
    fn fmt(&self, f: &mut stdfmt::Formatter<'_>) -> stdfmt::Result {
        f.debug_struct("AccountSetProxyArgs")
            .field("id", &self.id)
            .field("proxy", &self.proxy.as_deref().map(redact_proxy_url))
            .field("clear", &self.clear)
            .finish()
    }
}

#[derive(Args)]
struct UiArgs {
    /// Running miserable-proxy server URL.
    #[arg(long, default_value = "http://127.0.0.1:8787")]
    server: String,

    /// Optional proxy bearer token forwarded to native `miserable-ui` via env (never argv).
    #[arg(long, env = "MISERABLE_PROXY_API_KEY")]
    proxy_api_key: Option<String>,

    /// Force opening the Web UI in the default browser instead of launching native `miserable-ui`.
    #[arg(long)]
    web: bool,
}

impl stdfmt::Debug for UiArgs {
    fn fmt(&self, f: &mut stdfmt::Formatter<'_>) -> stdfmt::Result {
        f.debug_struct("UiArgs")
            .field("server", &self.server)
            .field(
                "proxy_api_key",
                &self.proxy_api_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("web", &self.web)
            .finish()
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    init_tracing(cli.verbose);

    let mut config = ProxyConfig::load_default();
    if let Some(key) = cli.api_key {
        config.explicit_api_key = Some(key);
    }
    if let Some(env_file) = cli.env_file {
        config.env_file = Some(env_file);
    }
    if let Some(accounts_file) = cli.accounts_file {
        config.accounts_file = accounts_file;
    }
    if let Some(upstream) = cli.upstream {
        config.api_base = upstream.trim_end_matches('/').to_owned();
        config.preserve_api_base = true;
    }
    if let Some(console_url) = cli.console_url {
        config.console_base_url = console_url.trim_end_matches('/').to_owned();
    }
    config.force_oidc = cli.oidc;

    match cli.command {
        Command::Serve(args) => cmd_serve(config, args).await,
        Command::Login(args) => cmd_login(config, args).await,
        Command::Logout => cmd_logout(config).await,
        Command::Status => cmd_status(config).await,
        Command::Models(args) => cmd_models(config, args).await,
        Command::PiConfig(args) => cmd_pi_config(config, args).await,
        Command::Accounts(args) => cmd_accounts(config, args).await,
        Command::Ui(args) => cmd_ui(args),
    }
}

fn init_tracing(verbose: bool) {
    let default_filter = if verbose {
        "miserable_proxy=debug,tower_http=debug"
    } else {
        "miserable_proxy=info,tower_http=info"
    };
    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));
    fmt().with_env_filter(env_filter).with_target(false).init();
}

async fn refresh_catalog_best_effort(
    config: &ProxyConfig,
    auth: &AuthManager,
    catalog: &ModelCatalog,
) {
    let target_url = format!("{}/model-catalog", config.api_base);
    let Ok(cred) = auth.resolve(&target_url).await else {
        return;
    };
    let mut headers = Vec::with_capacity(cred.extra_headers.len() + 1);
    headers.push((
        "Authorization".to_owned(),
        format!("Bearer {}", cred.bearer_token),
    ));
    headers.extend(cred.extra_headers);
    match catalog
        .refresh_with_headers(
            &config.api_base,
            &config.user_agent,
            &headers,
            cred.follow_redirects,
        )
        .await
    {
        Ok(count) => tracing::info!(models = count, "loaded Mistral Vibe model catalog"),
        Err(err) => {
            tracing::warn!(error = %err, "failed to refresh model catalog; using built-in defaults")
        }
    }
}

fn parse_bind_addr(host: &str, port: u16) -> Result<SocketAddr> {
    let trimmed = host.trim();
    let bare = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if let Ok(ip) = bare.parse::<std::net::IpAddr>() {
        return Ok(SocketAddr::new(ip, port));
    }
    format!("{trimmed}:{port}")
        .parse::<SocketAddr>()
        .with_context(|| format!("invalid bind address {host}:{port}"))
}

async fn cmd_serve(mut config: ProxyConfig, args: ServeArgs) -> Result<()> {
    if let Some(proxy_key) = args.proxy_api_key.filter(|s| !s.trim().is_empty()) {
        config.proxy_api_key = Some(proxy_key);
    }

    let addr = parse_bind_addr(&args.host, args.port)?;

    if !addr.ip().is_loopback() && config.proxy_api_key.is_none() && !args.allow_insecure_remote {
        bail!(
            "Refusing to bind to non-loopback address {addr} without authentication. \
             Set `--proxy-api-key` / `MISERABLE_PROXY_API_KEY` or pass `--allow-insecure-remote` to override."
        );
    }

    if let Some(model) = args.default_model.filter(|s| !s.trim().is_empty()) {
        config.default_model = Some(model);
    }
    if args.no_normalize_tool_ids {
        config.normalize_tool_call_ids = false;
    }
    config.min_reasoning_max_tokens = args.min_reasoning_max_tokens;
    if let Some(secs) = args.timeout_secs {
        config.timeout = Duration::from_secs(secs);
    }
    if let Some(ui_dir) = args.ui_dir.filter(|p| !p.as_os_str().is_empty()) {
        config.ui_dir = Some(ui_dir);
    }

    let mut auth = Arc::new(AuthManager::new(config.clone())?);

    // Best-effort tenant api_base adoption when no persisted multi-account store exists yet.
    if !config.preserve_api_base && !config.accounts_file.exists() {
        if let Ok(cred) = auth.resolve(&config.api_base).await {
            if cred.kind == CredentialKind::ApiKey {
                if let Ok(Ok(info)) =
                    tokio::time::timeout(Duration::from_secs(5), auth.whoami()).await
                {
                    let plan = format_plan(&info);
                    tracing::info!(plan = %plan, "verified Mistral Vibe account via /whoami");
                    if let Some(tenant_api) =
                        info.api_base_url.as_deref().and_then(sanitize_tenant_url)
                    {
                        let resolved_base = format!("{tenant_api}/v1");
                        if resolved_base != config.api_base {
                            tracing::info!(
                                api_base = %resolved_base,
                                "adopted tenant api_base from /whoami"
                            );
                            config.api_base = resolved_base;
                            auth = Arc::new(AuthManager::new(config.clone())?);
                        }
                    }
                }
            }
        }
    }

    let accounts = Arc::new(AccountPool::load_or_seed(config.clone(), Arc::clone(&auth)).await?);
    let pool_stats = accounts.stats();
    if pool_stats.accounts_enabled > 0 {
        tracing::info!(
            accounts_total = pool_stats.accounts_total,
            accounts_enabled = pool_stats.accounts_enabled,
            routing_strategy = %pool_stats.routing_strategy,
            "initialized Mistral account pool"
        );
    } else {
        tracing::warn!(
            "starting proxy with zero enabled Mistral accounts; add accounts via CLI or /ui/"
        );
    }

    let http = miserable_proxy::auth::build_http_client(Duration::from_secs(15), &config, true)?;
    let catalog = Arc::new(ModelCatalog::new(config.clone(), http)?);
    let upstream = Arc::new(MistralUpstreamClient::with_account_pool(
        config.clone(),
        Arc::clone(&accounts),
    )?);

    let listen_url = format!("http://{addr}");

    let state = Arc::new(AppState::new(
        config.clone(),
        auth,
        catalog,
        upstream,
        accounts,
        listen_url.clone(),
    ));

    if !args.no_startup_catalog_refresh
        && pool_stats.accounts_enabled > 0
        && refresh_catalog_now(&state).await
    {
        let count = state.catalog.list_models().await.len();
        tracing::info!(models = count, "loaded Mistral Vibe model catalog");
    }

    if !addr.ip().is_loopback() && config.proxy_api_key.is_none() {
        tracing::warn!(
            listen = %addr,
            "binding to non-loopback address without --proxy-api-key (--allow-insecure-remote set)"
        );
    }

    tracing::info!(
        listen = %addr,
        endpoint = %format!("{listen_url}/v1"),
        ui = %format!("{listen_url}/ui/"),
        ui_mode = miserable_proxy::server::admin::active_ui_mode(config.ui_dir.as_deref()),
        embedded_ui_assets = miserable_proxy::server::embedded_ui::embedded_asset_count(),
        upstream = %config.api_base,
        vibe_version = VIBE_VERSION,
        auth_required = config.proxy_api_key.is_some(),
        "starting miserable-proxy OpenAI-compatible server"
    );

    server::serve(addr, state).await
}

async fn cmd_login(config: ProxyConfig, args: LoginArgs) -> Result<()> {
    let auth = AuthManager::new(config)?;
    let outcome = if let Some(key) = args.set_api_key {
        auth.login_api_key(&key, args.save_env.as_deref()).await?
    } else if args.oidc_login.is_some() || (!args.browser && auth.uses_oidc()) {
        let flow = resolve_oidc_flow(
            args.oidc_login,
            |key| std::env::var(key).ok(),
            cfg!(target_os = "linux"),
        )?;
        if flow == OidcFlow::Device {
            auth.login_oidc_device(!args.no_browser, |url, code| {
                println!("Open {url} and enter this Mistral sign-in code: {code}");
            })
            .await?
        } else {
            auth.login_oidc(!args.no_browser, |url| {
                println!("Open this URL in your browser to sign in with Mistral OIDC:\n  {url}");
            })
            .await?
        }
    } else {
        auth.login_browser(!args.no_browser, |url| {
            println!("Open this URL in your browser to sign in to Mistral Vibe:\n  {url}");
        })
        .await?
    };

    println!(
        "Signed in ({:?}). Credentials stored in: {}",
        outcome.kind, outcome.storage_description
    );
    if let Some(whoami) = outcome.whoami {
        let plan = format_plan(&whoami);
        println!("Account plan: {plan}");
        if let Some(api_base) = whoami.api_base_url {
            println!("Tenant API base: {api_base}");
        }
    }
    Ok(())
}

fn format_plan(info: &miserable_proxy::auth::whoami::WhoAmIResult) -> String {
    if let Some(user_plan) = info.user_plan.as_deref().filter(|s| !s.is_empty()) {
        return user_plan.to_owned();
    }
    let pt = info.plan_type.as_deref().unwrap_or("unknown");
    let pn = info.plan_name.as_deref().unwrap_or("unknown");
    derive_user_plan(pt, pn).unwrap_or_else(|| format!("{pt}/{pn}"))
}

async fn cmd_logout(config: ProxyConfig) -> Result<()> {
    let auth = AuthManager::new(config)?;
    auth.logout().await?;
    println!("Signed out and cleared stored Mistral Vibe credentials.");
    Ok(())
}

async fn cmd_status(config: ProxyConfig) -> Result<()> {
    let auth = AuthManager::new(config.clone())?;
    println!("Upstream API base : {}", config.api_base);
    println!("Console base URL  : {}", config.console_base_url);
    println!("Accounts store    : {}", config.accounts_file.display());
    println!("Vibe User-Agent   : {}", config.user_agent);

    match auth.resolve(&config.api_base).await {
        Ok(cred) => {
            let kind = match cred.kind {
                CredentialKind::ApiKey => "API key",
                CredentialKind::OidcIdToken => "OIDC ID token",
            };
            println!("Credential status : ready ({kind})");
            println!("Credential source : {:?}", cred.source);
            println!(
                "Revision (sha256) : {}",
                &cred.revision[..16.min(cred.revision.len())]
            );

            match auth.whoami().await {
                Ok(info) => {
                    let plan = format_plan(&info);
                    let pt = info.plan_type.as_deref().unwrap_or("-");
                    let pn = info.plan_name.as_deref().unwrap_or("-");
                    println!("Account plan      : {plan} ({pt}/{pn})");
                    if let Some(api) = info.api_base_url {
                        println!("Tenant api_base   : {api}");
                    }
                    if let Some(vibe) = info.vibe_base_url {
                        println!("Tenant vibe_base  : {vibe}");
                    }
                }
                Err(err) => {
                    println!("Account whoami    : unavailable ({err})");
                }
            }
        }
        Err(err) => {
            println!("Credential status : missing ({err})");
        }
    }
    Ok(())
}

async fn cmd_models(config: ProxyConfig, args: ModelsArgs) -> Result<()> {
    let auth = AuthManager::new(config.clone())?;
    let http = miserable_proxy::auth::build_http_client(Duration::from_secs(15), &config, true)?;
    let catalog = ModelCatalog::new(config.clone(), http)?;
    refresh_catalog_best_effort(&config, &auth, &catalog).await;

    let models = catalog.list_models().await;
    if args.json {
        let list = miserable_proxy::protocol::openai::OpenAiModelList {
            object: "list".to_owned(),
            data: models
                .iter()
                .map(miserable_proxy::protocol::openai::model_info_to_openai)
                .collect(),
        };
        println!("{}", serde_json::to_string_pretty(&list)?);
        return Ok(());
    }

    println!(
        "{:<30} {:<28} {:<10} {:<7} {:<24}",
        "MODEL ID", "NAME", "CONTEXT", "VISION", "REASONING"
    );
    println!("{}", "-".repeat(103));
    for m in &models {
        let reasoning = {
            let vals = m.supported_reasoning_wire_values();
            if vals.is_empty() {
                "-".to_owned()
            } else {
                vals.join(",")
            }
        };
        let rec = if m.recommended { " *" } else { "" };
        println!(
            "{:<30} {:<28} {:<10} {:<7} {:<24}",
            format!("{}{}", m.id, rec),
            m.display_name,
            format!("{}k", m.context_window / 1024),
            if m.supports_vision { "yes" } else { "no" },
            reasoning,
        );
    }
    Ok(())
}

async fn cmd_pi_config(config: ProxyConfig, args: PiConfigArgs) -> Result<()> {
    let auth = AuthManager::new(config.clone())?;
    let http = miserable_proxy::auth::build_http_client(Duration::from_secs(15), &config, true)?;
    let catalog = ModelCatalog::new(config.clone(), http)?;
    refresh_catalog_best_effort(&config, &auth, &catalog).await;
    let models = catalog.list_models().await;

    let opts = PiProviderOptions {
        provider_name: args.provider,
        base_url: args.base_url,
        api_key: args.api_key,
        dynamic_discovery: args.dynamic,
    };

    if args.write {
        let target = args.path.unwrap_or_else(default_pi_models_path);
        merge_into_pi_models_file(&target, &opts, &models)?;
        println!(
            "Updated Pi models config at {} (provider `{}` with {} models).",
            target.display(),
            opts.provider_name,
            if opts.dynamic_discovery {
                "dynamic discovery".to_owned()
            } else {
                models.len().to_string()
            }
        );
    } else {
        let json = build_pi_models_file_json(&opts, &models);
        println!("{}", serde_json::to_string_pretty(&json)?);
    }
    Ok(())
}

async fn cmd_accounts(config: ProxyConfig, args: AccountsArgs) -> Result<()> {
    let auth = Arc::new(AuthManager::new(config.clone())?);

    match args.action {
        AccountCommand::List => {
            let pool = AccountPool::load_or_seed(config.clone(), auth).await?;
            let summaries = pool.list_summaries();
            println!(
                "Store: {} | Strategy: {}",
                pool.store_path().display(),
                pool.routing_strategy()
            );
            if summaries.is_empty() {
                println!("No accounts configured.");
                return Ok(());
            }
            println!(
                "{:<14} {:<20} {:<12} {:<13} {:<28} {:<8} {:<8} {:<18} REASON",
                "ID", "LABEL", "KIND", "KEY PREVIEW", "PROXY", "PRIORITY", "ENABLED", "HEALTH"
            );
            println!("{}", "-".repeat(150));
            for acc in summaries {
                let proxy = acc.proxy_url_display.as_deref().unwrap_or("-");
                let reason = acc
                    .permanent_failure_reason
                    .as_deref()
                    .or(acc.last_error.as_deref())
                    .unwrap_or("-");
                println!(
                    "{:<14} {:<20} {:<12} {:<13} {:<28} {:<8} {:<8} {:<18} {}",
                    acc.id,
                    truncate_col(&acc.label, 20),
                    acc.kind,
                    acc.key_preview,
                    truncate_col(proxy, 28),
                    acc.priority,
                    if acc.enabled { "yes" } else { "no" },
                    acc.health,
                    truncate_col(reason, 60),
                );
            }
        }
        AccountCommand::Add(add) => {
            let pool = AccountPool::from_store_only(config, auth)?;
            let summary = pool.add_account(NewAccountInput {
                label: add.label,
                api_key: add.api_key,
                proxy_url: add.proxy,
                api_base: add.api_base,
                console_base_url: add.console_url,
                priority: Some(add.priority),
                weight: Some(add.weight),
                enabled: Some(true),
                plan: None,
                workspace_name: None,
                email: None,
            })?;
            println!(
                "Added account `{}` ({}) [key: {}, proxy: {}, priority: {}]",
                summary.id,
                summary.label,
                summary.key_preview,
                summary.proxy_url_display.as_deref().unwrap_or("direct"),
                summary.priority
            );
        }
        AccountCommand::Remove { id } => {
            let pool = AccountPool::from_store_only(config, auth)?;
            pool.delete_account(&id)?;
            println!("Removed account `{id}`.");
        }
        AccountCommand::Enable { id } => {
            let pool = AccountPool::from_store_only(config, auth)?;
            let summary = pool.update_account(
                &id,
                UpdateAccountInput {
                    enabled: Some(true),
                    ..UpdateAccountInput::default()
                },
            )?;
            println!("Enabled account `{}` ({}).", summary.id, summary.label);
        }
        AccountCommand::Disable { id } => {
            let pool = AccountPool::from_store_only(config, auth)?;
            let summary = pool.update_account(
                &id,
                UpdateAccountInput {
                    enabled: Some(false),
                    ..UpdateAccountInput::default()
                },
            )?;
            println!("Disabled account `{}` ({}).", summary.id, summary.label);
        }
        AccountCommand::SetProxy(set) => {
            let pool = AccountPool::from_store_only(config, auth)?;
            let proxy_update = if set.clear {
                Some(String::new())
            } else if let Some(url) = set.proxy {
                Some(url)
            } else {
                bail!("Provide either `--proxy <URL>` or `--clear`");
            };
            let summary = pool.update_account(
                &set.id,
                UpdateAccountInput {
                    proxy_url: proxy_update,
                    ..UpdateAccountInput::default()
                },
            )?;
            println!(
                "Updated proxy for `{}` ({}): {}",
                summary.id,
                summary.label,
                summary.proxy_url_display.as_deref().unwrap_or("direct")
            );
        }
        AccountCommand::Test { id } => {
            let pool = AccountPool::load_or_seed(config, auth).await?;
            let res = pool.test_account(&id).await?;
            if res.ok {
                println!(
                    "OK: account `{}` ({}) responded in {}ms (status: {}, plan: {})",
                    res.account.id,
                    res.account.label,
                    res.latency_ms,
                    res.status_code
                        .map_or_else(|| "-".to_owned(), |c| c.to_string()),
                    res.plan.as_deref().unwrap_or("-"),
                );
            } else {
                println!(
                    "FAILED: account `{}` ({}) after {}ms (status: {}): {}",
                    res.account.id,
                    res.account.label,
                    res.latency_ms,
                    res.status_code
                        .map_or_else(|| "-".to_owned(), |c| c.to_string()),
                    res.error.as_deref().unwrap_or("unknown error"),
                );
                bail!("account test failed");
            }
        }
        AccountCommand::Strategy { strategy } => {
            let parsed: RoutingStrategy = strategy.parse()?;
            let pool = AccountPool::from_store_only(config, auth)?;
            pool.set_routing_strategy(parsed)?;
            println!("Routing strategy updated to `{parsed}`.");
        }
    }

    Ok(())
}

fn cmd_ui(args: UiArgs) -> Result<()> {
    let server_base = args.server.trim().trim_end_matches('/');
    let ui_url = format!("{server_base}/ui/");

    if !args.web {
        if let Some(native_bin) = find_native_ui_binary() {
            println!(
                "Launching native Rune dashboard `{}` (server: {server_base})...",
                native_bin.display()
            );
            let mut cmd = ProcessCommand::new(&native_bin);
            cmd.arg("--server")
                .arg(server_base)
                .env("MISERABLE_PROXY_SERVER", server_base);
            if let Some(key) = args
                .proxy_api_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                cmd.env("MISERABLE_PROXY_API_KEY", key);
            }
            cmd.spawn()
                .with_context(|| format!("failed to launch `{}`", native_bin.display()))?;
            return Ok(());
        }
    }

    println!("Opening Web UI at {ui_url}");
    if let Err(err) = open::that_detached(&ui_url) {
        tracing::warn!(error = %err, "could not automatically open browser");
        println!("Open this URL in your browser: {ui_url}");
    }
    Ok(())
}

fn find_native_ui_binary() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let bin_name = "miserable-ui.exe";
    #[cfg(not(target_os = "windows"))]
    let bin_name = "miserable-ui";

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(bin_name);
            if sibling.is_file() {
                return Some(sibling);
            }
            // When launched via `cargo run` from target/debug or target/release, also check
            // sibling workspace crate `crates/miserable-ui/target/{release,debug}/miserable-ui`.
            if let Some(repo_root) = dir.parent().and_then(|p| p.parent()) {
                for profile in ["release", "debug"] {
                    let ws_bin = repo_root
                        .join("crates")
                        .join("miserable-ui")
                        .join("target")
                        .join(profile)
                        .join(bin_name);
                    if ws_bin.is_file() {
                        return Some(ws_bin);
                    }
                }
            }
        }
    }

    if let Ok(cwd) = std::env::current_dir() {
        for profile in ["release", "debug"] {
            let ws_bin = cwd
                .join("crates")
                .join("miserable-ui")
                .join("target")
                .join(profile)
                .join(bin_name);
            if ws_bin.is_file() {
                return Some(ws_bin);
            }
        }
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(bin_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

fn truncate_col(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        return s.to_owned();
    }
    if max_chars <= 1 {
        return "…".to_owned();
    }
    let mut out: String = chars[..max_chars - 1].iter().collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_arg_debug_impls_redact_all_secrets() {
        let cli_serve = Cli::try_parse_from([
            "miserable-proxy",
            "--api-key",
            "sk-cli-secret-1",
            "serve",
            "--proxy-api-key",
            "sk-serve-secret-2",
        ])
        .expect("parse serve");
        let dbg_serve = format!("{cli_serve:?}");
        assert!(!dbg_serve.contains("sk-cli-secret-1"));
        assert!(!dbg_serve.contains("sk-serve-secret-2"));
        assert!(dbg_serve.contains("[REDACTED]"));

        let cli_login = Cli::try_parse_from([
            "miserable-proxy",
            "login",
            "--set-api-key",
            "sk-login-secret-3",
        ])
        .expect("parse login");
        let dbg_login = format!("{cli_login:?}");
        assert!(!dbg_login.contains("sk-login-secret-3"));
        assert!(dbg_login.contains("[REDACTED]"));

        let cli_pi = Cli::try_parse_from([
            "miserable-proxy",
            "pi-config",
            "--api-key",
            "sk-pi-secret-4",
        ])
        .expect("parse pi-config");
        let dbg_pi = format!("{cli_pi:?}");
        assert!(!dbg_pi.contains("sk-pi-secret-4"));
        assert!(dbg_pi.contains("[REDACTED]"));

        let cli_add = Cli::try_parse_from([
            "miserable-proxy",
            "accounts",
            "add",
            "--label",
            "A",
            "--api-key",
            "sk-acc-secret-5",
            "--proxy",
            "socks5h://alice:ProxySecret6@127.0.0.1:1080",
        ])
        .expect("parse accounts add");
        let dbg_add = format!("{cli_add:?}");
        assert!(!dbg_add.contains("sk-acc-secret-5"));
        assert!(!dbg_add.contains("ProxySecret6"));
        assert!(dbg_add.contains("socks5h://alice:***@127.0.0.1:1080"));

        let cli_set_proxy = Cli::try_parse_from([
            "miserable-proxy",
            "accounts",
            "set-proxy",
            "acc_123",
            "--proxy",
            "http://bob:SetProxySecret7@127.0.0.1:8080",
        ])
        .expect("parse set-proxy");
        let dbg_set_proxy = format!("{cli_set_proxy:?}");
        assert!(!dbg_set_proxy.contains("SetProxySecret7"));
        assert!(dbg_set_proxy.contains("http://bob:***@127.0.0.1:8080"));

        let cli_ui =
            Cli::try_parse_from(["miserable-proxy", "ui", "--proxy-api-key", "sk-ui-secret-8"])
                .expect("parse ui");
        let dbg_ui = format!("{cli_ui:?}");
        assert!(!dbg_ui.contains("sk-ui-secret-8"));
        assert!(dbg_ui.contains("[REDACTED]"));
    }

    #[test]
    fn min_reasoning_max_tokens_flag_defaults_on_and_accepts_false() {
        let default_cli = Cli::try_parse_from(["miserable-proxy", "serve"]).expect("parse serve");
        let Command::Serve(args) = default_cli.command else {
            panic!("expected serve");
        };
        assert!(args.min_reasoning_max_tokens);

        let off_cli = Cli::try_parse_from([
            "miserable-proxy",
            "serve",
            "--min-reasoning-max-tokens",
            "false",
        ])
        .expect("parse serve with disabled flag");
        let Command::Serve(args) = off_cli.command else {
            panic!("expected serve");
        };
        assert!(!args.min_reasoning_max_tokens);
    }

    #[tokio::test]
    async fn cmd_serve_rejects_non_loopback_without_auth_or_override() {
        let mut cfg = ProxyConfig::load_default();
        cfg.proxy_api_key = None;
        let args = ServeArgs {
            host: "0.0.0.0".to_owned(),
            port: 8787,
            proxy_api_key: None,
            allow_insecure_remote: false,
            default_model: None,
            no_normalize_tool_ids: false,
            min_reasoning_max_tokens: true,
            timeout_secs: None,
            no_startup_catalog_refresh: true,
            ui_dir: None,
        };
        let err = cmd_serve(cfg, args)
            .await
            .expect_err("non-loopback without auth must fail");
        let msg = err.to_string();
        assert!(msg.contains("--proxy-api-key"));
        assert!(msg.contains("--allow-insecure-remote"));
    }

    #[test]
    fn oidc_login_accepts_explicit_and_headless_device_flow() {
        let cli =
            Cli::try_parse_from(["miserable-proxy", "login", "--oidc-flow", "device"]).unwrap();
        assert!(
            matches!(cli.command, Command::Login(args) if args.oidc_login == Some(OidcFlow::Device))
        );
        let cli = Cli::try_parse_from(["miserable-proxy", "login", "--oidc-flow"]).unwrap();
        assert!(
            matches!(cli.command, Command::Login(args) if args.oidc_login == Some(OidcFlow::Browser))
        );
        assert_eq!(
            resolve_oidc_flow(None, |_| None, true).unwrap(),
            OidcFlow::Device
        );
        assert_eq!(
            resolve_oidc_flow(
                None,
                |key| (key == "DISPLAY").then(|| ":0".to_owned()),
                true
            )
            .unwrap(),
            OidcFlow::Browser
        );
        assert_eq!(
            resolve_oidc_flow(Some(OidcFlow::Browser), |_| Some("device".to_owned()), true)
                .unwrap(),
            OidcFlow::Browser
        );
    }

    #[test]
    fn parse_bind_addr_handles_ipv4_and_bracketed_or_unbracketed_ipv6() {
        assert_eq!(
            parse_bind_addr("127.0.0.1", 8787).expect("ipv4 loopback"),
            "127.0.0.1:8787".parse::<SocketAddr>().expect("expected")
        );
        assert_eq!(
            parse_bind_addr("0.0.0.0", 8787).expect("ipv4 wildcard"),
            "0.0.0.0:8787".parse::<SocketAddr>().expect("expected")
        );
        assert_eq!(
            parse_bind_addr("::1", 8787).expect("unbracketed ipv6 loopback"),
            "[::1]:8787".parse::<SocketAddr>().expect("expected")
        );
        assert_eq!(
            parse_bind_addr("[::1]", 8787).expect("bracketed ipv6 loopback"),
            "[::1]:8787".parse::<SocketAddr>().expect("expected")
        );
        assert_eq!(
            parse_bind_addr("::", 8787).expect("unbracketed ipv6 wildcard"),
            "[::]:8787".parse::<SocketAddr>().expect("expected")
        );
        assert_eq!(
            parse_bind_addr("[::]", 8787).expect("bracketed ipv6 wildcard"),
            "[::]:8787".parse::<SocketAddr>().expect("expected")
        );
    }
}
