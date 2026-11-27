//! CLI entrypoint for `miserable-proxy`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use tracing_subscriber::{fmt, EnvFilter};

use miserable_proxy::{
    auth::{
        whoami::{derive_user_plan, sanitize_tenant_url},
        AuthManager, CredentialKind,
    },
    catalog::ModelCatalog,
    config::{
        ProxyConfig, DEFAULT_LISTEN_HOST, DEFAULT_LISTEN_PORT, VIBE_VERSION,
    },
    server::{
        self,
        pi_config::{
            build_pi_models_file_json, default_pi_models_path, merge_into_pi_models_file,
            PiProviderOptions,
        },
        routes::AppState,
    },
    upstream::{CredentialProvider, MistralUpstreamClient},
};

#[derive(Debug, Parser)]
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

    /// Override upstream Mistral API base URL (default: https://api.mistral.ai/v1).
    #[arg(long, global = true)]
    upstream: Option<String>,

    /// Override Mistral console base URL for browser sign-in and whoami.
    #[arg(long, global = true)]
    console_url: Option<String>,

    /// Force experimental CLI OIDC authentication mode.
    #[arg(long, global = true)]
    oidc: bool,

    /// Verbose debug logging.
    #[arg(short, long, global = true)]
    verbose: bool,

    #[command(subcommand)]
    command: Command,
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
}

#[derive(Debug, Args)]
struct ServeArgs {
    /// Bind address (default: 127.0.0.1).
    #[arg(long, env = "MISERABLE_PROXY_HOST", default_value = DEFAULT_LISTEN_HOST)]
    host: String,

    /// Bind port (default: 8787).
    #[arg(long, env = "MISERABLE_PROXY_PORT", default_value_t = DEFAULT_LISTEN_PORT)]
    port: u16,

    /// Optional bearer token required from downstream clients (Pi).
    #[arg(long, env = "MISERABLE_PROXY_API_KEY")]
    proxy_api_key: Option<String>,

    /// Default model used if a request supplies an empty model name.
    #[arg(long)]
    default_model: Option<String>,

    /// Disable automatic 9-character alphanumeric tool_call_id normalization.
    #[arg(long)]
    no_normalize_tool_ids: bool,

    /// HTTP request timeout in seconds.
    #[arg(long)]
    timeout_secs: Option<u64>,

    /// Skip fetching the remote model catalog during startup.
    #[arg(long)]
    no_startup_catalog_refresh: bool,
}

#[derive(Debug, Args)]
struct LoginArgs {
    /// Authenticate via Mistral Vibe browser PKCE sign-in (default if no other mode is passed).
    #[arg(long, conflicts_with_all = ["oidc_login", "set_api_key"])]
    browser: bool,

    /// Authenticate via Mistral Vibe CLI OIDC browser flow (auth.mistral.ai).
    #[arg(long = "oidc-flow", conflicts_with_all = ["browser", "set_api_key"])]
    oidc_login: bool,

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

#[derive(Debug, Args)]
struct ModelsArgs {
    /// Output raw OpenAI /v1/models JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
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

/// Adapter bridging `AuthManager` to `upstream::CredentialProvider`.
struct AuthCredentialAdapter(Arc<AuthManager>);

impl CredentialProvider for AuthCredentialAdapter {
    fn resolve<'a>(
        &'a self,
        target_url: &'a str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        miserable_proxy::auth::ResolvedCredential,
                        miserable_proxy::error::ProxyError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move { self.0.resolve(target_url).await })
    }

    fn on_unauthorized<'a>(
        &'a self,
        observed_revision: &'a str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<bool, miserable_proxy::error::ProxyError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move { self.0.on_unauthorized(observed_revision).await })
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
    if let Some(upstream) = cli.upstream {
        config.api_base = upstream.trim_end_matches('/').to_owned();
        config.preserve_api_base = true;
    }
    if let Some(console_url) = cli.console_url {
        config.console_base_url = console_url.trim_end_matches('/').to_owned();
    }
    if cli.oidc {
        config.oidc_enabled = true;
    }

    match cli.command {
        Command::Serve(args) => cmd_serve(config, args).await,
        Command::Login(args) => cmd_login(config, args).await,
        Command::Logout => cmd_logout(config).await,
        Command::Status => cmd_status(config).await,
        Command::Models(args) => cmd_models(config, args).await,
        Command::PiConfig(args) => cmd_pi_config(config, args).await,
    }
}

fn init_tracing(verbose: bool) {
    let default_filter = if verbose {
        "miserable_proxy=debug,tower_http=debug"
    } else {
        "miserable_proxy=info,tower_http=info"
    };
    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(default_filter));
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
        Err(err) => tracing::warn!(error = %err, "failed to refresh model catalog; using built-in defaults"),
    }
}

async fn cmd_serve(mut config: ProxyConfig, args: ServeArgs) -> Result<()> {
    if let Some(proxy_key) = args.proxy_api_key.filter(|s| !s.trim().is_empty()) {
        config.proxy_api_key = Some(proxy_key);
    }
    if let Some(model) = args.default_model.filter(|s| !s.trim().is_empty()) {
        config.default_model = Some(model);
    }
    if args.no_normalize_tool_ids {
        config.normalize_tool_call_ids = false;
    }
    if let Some(secs) = args.timeout_secs {
        config.timeout = Duration::from_secs(secs);
    }

    let mut auth = Arc::new(AuthManager::new(config.clone())?);
    let http = miserable_proxy::auth::build_http_client(
        Duration::from_secs(15),
        config.enable_system_trust_store,
        true,
    )?;
    let catalog = Arc::new(ModelCatalog::new(config.clone(), http));

    // Verify credentials early and report clearly if missing (still start server if user wants /health).
    match auth.resolve(&config.api_base).await {
        Ok(cred) => {
            tracing::info!(
                kind = ?cred.kind,
                source = ?cred.source,
                "resolved Mistral Vibe credentials"
            );
            if !config.preserve_api_base && cred.kind == CredentialKind::ApiKey {
                if let Ok(Ok(info)) =
                    tokio::time::timeout(Duration::from_secs(5), auth.whoami()).await
                {
                    let plan = format_plan(&info);
                    tracing::info!(plan = %plan, "verified Mistral Vibe account via /whoami");
                    if let Some(tenant_api) = info
                        .api_base_url
                        .as_deref()
                        .and_then(sanitize_tenant_url)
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
            if !args.no_startup_catalog_refresh {
                refresh_catalog_best_effort(&config, &auth, &catalog).await;
            }
        }
        Err(err) => {
            tracing::warn!(error = %err, "starting proxy without active Mistral credentials");
        }
    }

    let cred_provider: Arc<dyn CredentialProvider> = Arc::new(AuthCredentialAdapter(Arc::clone(&auth)));
    let upstream = Arc::new(MistralUpstreamClient::new(config.clone(), cred_provider)?);

    let state = Arc::new(AppState {
        config: config.clone(),
        auth,
        catalog,
        upstream,
    });

    let addr: SocketAddr = format!("{}:{}", args.host, args.port)
        .parse()
        .with_context(|| format!("invalid bind address {}:{}", args.host, args.port))?;

    if !addr.ip().is_loopback() && config.proxy_api_key.is_none() {
        tracing::warn!(
            listen = %addr,
            "binding to non-loopback address without --proxy-api-key; consider setting MISERABLE_PROXY_API_KEY"
        );
    }

    tracing::info!(
        listen = %addr,
        endpoint = %format!("http://{addr}/v1"),
        upstream = %config.api_base,
        vibe_version = VIBE_VERSION,
        auth_required = config.proxy_api_key.is_some(),
        "starting miserable-proxy OpenAI-compatible server"
    );

    server::serve(addr, state).await
}

async fn cmd_login(config: ProxyConfig, args: LoginArgs) -> Result<()> {
    let oidc_enabled = config.oidc_enabled;
    let auth = AuthManager::new(config)?;
    let outcome = if let Some(key) = args.set_api_key {
        auth.login_api_key(&key, args.save_env.as_deref()).await?
    } else if args.oidc_login || oidc_enabled {
        auth.login_oidc(!args.no_browser, |url| {
            println!("Open this URL in your browser to sign in with Mistral OIDC:\n  {url}");
        })
        .await?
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
    println!("Vibe User-Agent   : {}", config.user_agent);

    match auth.resolve(&config.api_base).await {
        Ok(cred) => {
            let kind = match cred.kind {
                CredentialKind::ApiKey => "API key",
                CredentialKind::OidcIdToken => "OIDC ID token",
            };
            println!("Credential status : ready ({kind})");
            println!("Credential source : {:?}", cred.source);
            println!("Revision (sha256) : {}", &cred.revision[..16.min(cred.revision.len())]);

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
    let http = miserable_proxy::auth::build_http_client(
        Duration::from_secs(15),
        config.enable_system_trust_store,
        true,
    )?;
    let catalog = ModelCatalog::new(config.clone(), http);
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
    let http = miserable_proxy::auth::build_http_client(
        Duration::from_secs(15),
        config.enable_system_trust_store,
        true,
    )?;
    let catalog = ModelCatalog::new(config.clone(), http);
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
