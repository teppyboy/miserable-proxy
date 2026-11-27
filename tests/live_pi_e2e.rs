//! Live end-to-end tests running the real `miserable-proxy` server against the real
//! Mistral Vibe API (`https://api.mistral.ai/v1`) and exercising it through the real
//! Pi Coding Agent CLI (`pi`).
//!
//! Run explicitly with:
//! `cargo test --test live_pi_e2e -- --ignored --nocapture`

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use miserable_proxy::{
    accounts::AccountPool,
    auth::{AuthManager, ResolvedCredential},
    catalog::ModelCatalog,
    config::ProxyConfig,
    error::ProxyError,
    server::{
        build_router,
        pi_config::{build_pi_models_file_json, PiProviderOptions},
        routes::AppState,
    },
    upstream::{CredentialProvider, MistralUpstreamClient},
};

struct AuthAdapter(Arc<AuthManager>);

impl CredentialProvider for AuthAdapter {
    fn resolve<'a>(
        &'a self,
        target_url: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<ResolvedCredential, ProxyError>> + Send + 'a>,
    > {
        Box::pin(async move { self.0.resolve(target_url).await })
    }

    fn on_unauthorized<'a>(
        &'a self,
        observed_revision: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, ProxyError>> + Send + 'a>>
    {
        Box::pin(async move { self.0.on_unauthorized(observed_revision).await })
    }
}

fn find_pi_launcher() -> PathBuf {
    let home = miserable_proxy::config::home_dir().expect("home directory must exist");
    let launcher = home.join(".pi").join("agent").join("bin").join("pi-launcher.js");
    assert!(
        launcher.is_file(),
        "Pi launcher not found at {}",
        launcher.display()
    );
    launcher
}

fn find_pi_discovery_extension() -> Option<PathBuf> {
    let home = miserable_proxy::config::home_dir()?;
    let ext = home
        .join(".pi")
        .join("agent")
        .join("git")
        .join("github.com")
        .join("teppyboy")
        .join("pi-openai-model-discovery")
        .join("extensions")
        .join("openai-model-discovery.ts");
    ext.is_file().then_some(ext)
}

async fn spawn_live_proxy() -> (String, Vec<miserable_proxy::catalog::ModelInfo>) {
    let config = ProxyConfig::load_default();
    let auth = Arc::new(AuthManager::new(config.clone()).expect("auth manager"));
    let cred = auth
        .resolve(&config.api_base)
        .await
        .expect("MISTRAL_VIBE_API_KEY or Mistral credentials must be present for live E2E");

    let http = miserable_proxy::auth::build_http_client(
        Duration::from_secs(15),
        config.enable_system_trust_store,
        true,
    )
    .expect("http client");
    let catalog = Arc::new(ModelCatalog::new(config.clone(), http));

    let mut headers = vec![(
        "Authorization".to_owned(),
        format!("Bearer {}", cred.bearer_token),
    )];
    headers.extend(cred.extra_headers);
    catalog
        .refresh_with_headers(
            &config.api_base,
            &config.user_agent,
            &headers,
            cred.follow_redirects,
        )
        .await
        .expect("refresh live Mistral Vibe catalog");

    let models = catalog.list_models().await;
    assert!(!models.is_empty(), "live catalog returned zero models");

    let cred_provider: Arc<dyn CredentialProvider> = Arc::new(AuthAdapter(Arc::clone(&auth)));
    let upstream = Arc::new(
        MistralUpstreamClient::new(config.clone(), cred_provider).expect("upstream client"),
    );
    let accounts = Arc::new(AccountPool::empty(config.clone(), Arc::clone(&auth)));

    let state = Arc::new(AppState::new(
        config,
        auth,
        catalog,
        upstream,
        accounts,
        "http://127.0.0.1:8787",
    ));
    let app = build_router(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    (format!("http://{addr}/v1"), models)
}

struct PiRunResult {
    exit_code: i32,
    stdout: String,
    stderr: String,
    events: Vec<Value>,
}

impl PiRunResult {
    fn assistant_messages(&self) -> Vec<&Value> {
        self.events
            .iter()
            .filter(|ev| {
                ev.get("type").and_then(Value::as_str) == Some("message_end")
                    && ev.pointer("/message/role").and_then(Value::as_str) == Some("assistant")
            })
            .collect()
    }

    fn final_assistant_text(&self) -> String {
        let Some(last) = self.assistant_messages().last().copied() else {
            return String::new();
        };
        last.pointer("/message/content")
            .and_then(Value::as_array)
            .map(|blocks| {
                blocks
                    .iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default()
    }

    fn has_thinking_block(&self) -> bool {
        self.assistant_messages().iter().any(|ev| {
            ev.pointer("/message/content")
                .and_then(Value::as_array)
                .is_some_and(|blocks| {
                    blocks.iter().any(|b| {
                        b.get("type").and_then(Value::as_str) == Some("thinking")
                            && b.get("thinking")
                                .and_then(Value::as_str)
                                .is_some_and(|t| !t.trim().is_empty())
                    })
                })
        })
    }

    fn executed_tools(&self) -> Vec<(String, bool)> {
        self.events
            .iter()
            .filter(|ev| ev.get("type").and_then(Value::as_str) == Some("tool_execution_end"))
            .map(|ev| {
                let name = ev
                    .get("toolName")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let is_err = ev
                    .get("isError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                (name, is_err)
            })
            .collect()
    }

    fn total_usage_tokens(&self) -> u64 {
        self.assistant_messages()
            .iter()
            .filter_map(|ev| ev.pointer("/message/usage/totalTokens").and_then(Value::as_u64))
            .sum()
    }
}

fn run_pi(
    agent_dir: &Path,
    work_dir: &Path,
    extra_args: &[&str],
    prompt: &str,
) -> PiRunResult {
    let launcher = find_pi_launcher();
    let mut cmd = Command::new("node");
    cmd.arg(&launcher)
        .current_dir(work_dir)
        .arg("--agent-dir")
        .arg(agent_dir)
        .arg("--offline")
        .arg("--no-mcp")
        .arg("--no-skills")
        .arg("--no-prompt-templates")
        .arg("--no-themes")
        .arg("--no-context-files")
        .arg("--mode")
        .arg("json")
        .arg("-p");
    for arg in extra_args {
        cmd.arg(arg);
    }
    cmd.arg("--").arg(prompt);

    let output = cmd.output().expect("failed to execute pi via node");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let events = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect();

    PiRunResult {
        exit_code: output.status.code().unwrap_or(-1),
        stdout,
        stderr,
        events,
    }
}

#[tokio::test]
#[ignore = "live end-to-end test requiring MISTRAL_VIBE_API_KEY and local pi CLI"]
async fn live_pi_e2e_full_suite() {
    let (base_url, models) = spawn_live_proxy().await;
    println!("[E2E] Live proxy listening at {base_url} with {} models", models.len());

    // Prepare isolated Pi agent dir with explicit models.json
    let agent_tmp = tempfile::tempdir().expect("agent temp dir");
    let work_tmp = tempfile::tempdir().expect("work temp dir");

    let models_json = build_pi_models_file_json(
        &PiProviderOptions {
            provider_name: "mistral-vibe".to_owned(),
            base_url: base_url.clone(),
            api_key: "local-e2e-key".to_owned(),
            dynamic_discovery: false,
        },
        &models,
    );
    std::fs::write(
        agent_tmp.path().join("models.json"),
        serde_json::to_string_pretty(&models_json).unwrap(),
    )
    .expect("write models.json");

    // ------------------------------------------------------------------
    // 1. Streaming + Reasoning (`mistral-large-4-0`, --thinking low)
    // ------------------------------------------------------------------
    println!("[E2E 1] Streaming + reasoning on mistral-large-4-0...");
    let r1 = run_pi(
        agent_tmp.path(),
        work_tmp.path(),
        &[
            "--no-extensions",
            "--no-session",
            "--no-tools",
            "--provider",
            "mistral-vibe",
            "--model",
            "mistral-large-4-0",
            "--thinking",
            "low",
        ],
        "Compute 17 * 23 and reply with just the integer result.",
    );
    assert_eq!(
        r1.exit_code, 0,
        "E2E 1 failed:\nstderr={}\nstdout={}",
        r1.stderr, r1.stdout
    );
    let text1 = r1.final_assistant_text();
    println!("[E2E 1] text={text1:?}, thinking={}, tokens={}", r1.has_thinking_block(), r1.total_usage_tokens());
    assert!(text1.contains("391"), "expected 391 in {text1:?}");
    assert!(r1.has_thinking_block(), "expected thinking block from mistral-large-4-0");
    assert!(r1.total_usage_tokens() > 0, "expected non-zero token usage");

    // ------------------------------------------------------------------
    // 2. Reasoning fitting edge cases: mistral-large-4-0 (--thinking off -> fits to low)
    //    AND mistral-medium-latest (--thinking high)
    // ------------------------------------------------------------------
    println!("[E2E 2] Reasoning effort fitting on mistral-large-4-0 (--thinking off) & mistral-medium-latest...");
    let r2a = run_pi(
        agent_tmp.path(),
        work_tmp.path(),
        &[
            "--no-extensions",
            "--no-session",
            "--no-tools",
            "--provider",
            "mistral-vibe",
            "--model",
            "mistral-large-4-0",
            "--thinking",
            "off",
        ],
        "Reply with the single word PONG.",
    );
    assert_eq!(
        r2a.exit_code, 0,
        "E2E 2a failed:\nstderr={}\nstdout={}",
        r2a.stderr, r2a.stdout
    );
    assert!(
        r2a.final_assistant_text().to_uppercase().contains("PONG"),
        "expected PONG in {:?}",
        r2a.final_assistant_text()
    );

    let r2b = run_pi(
        agent_tmp.path(),
        work_tmp.path(),
        &[
            "--no-extensions",
            "--no-session",
            "--no-tools",
            "--provider",
            "mistral-vibe",
            "--model",
            "mistral-medium-latest",
            "--thinking",
            "high",
        ],
        "Reply with the single word MEDIUM_OK.",
    );
    assert_eq!(
        r2b.exit_code, 0,
        "E2E 2b failed:\nstderr={}\nstdout={}",
        r2b.stderr, r2b.stdout
    );
    assert!(
        r2b.final_assistant_text().contains("MEDIUM_OK"),
        "expected MEDIUM_OK in {:?}",
        r2b.final_assistant_text()
    );

    // Also test another Mistral-hosted catalog model if present (e.g. deepseek-v4-1-flash-1017)
    if models.iter().any(|m| m.id == "deepseek-v4-1-flash-1017") {
        let r2c = run_pi(
            agent_tmp.path(),
            work_tmp.path(),
            &[
                "--no-extensions",
                "--no-session",
                "--no-tools",
                "--provider",
                "mistral-vibe",
                "--model",
                "deepseek-v4-1-flash-1017",
                "--thinking",
                "low",
            ],
            "Reply with the single word DEEPSEEK_OK.",
        );
        assert_eq!(
            r2c.exit_code, 0,
            "E2E 2c (deepseek-v4-1-flash-1017) failed:\nstderr={}\nstdout={}",
            r2c.stderr, r2c.stdout
        );
        assert!(
            r2c.final_assistant_text().contains("DEEPSEEK_OK"),
            "expected DEEPSEEK_OK in {:?}",
            r2c.final_assistant_text()
        );
    }

    // ------------------------------------------------------------------
    // 3. Real Tool Calling loop in Pi: read -> write -> edit -> verify
    // ------------------------------------------------------------------
    println!("[E2E 3] Tool calls in Pi (read, write, edit)...");
    std::fs::write(work_tmp.path().join("input.txt"), "ALPHA=14\nBETA=28\n").unwrap();

    let r3 = run_pi(
        agent_tmp.path(),
        work_tmp.path(),
        &[
            "--no-extensions",
            "--no-session",
            "--tools",
            "read,write,edit",
            "--provider",
            "mistral-vibe",
            "--model",
            "mistral-large-4-0",
            "--thinking",
            "low",
        ],
        "Use the read tool to read `input.txt`. Then use the write tool to create `output.txt` containing `SUM=<ALPHA+BETA>` (just that single line). Then use the edit tool on `output.txt` to replace `SUM=` with `TOTAL=`. Finally reply with DONE and the final contents of `output.txt`.",
    );
    assert_eq!(
        r3.exit_code, 0,
        "E2E 3 failed:\nstderr={}\nstdout={}",
        r3.stderr, r3.stdout
    );
    let tools3 = r3.executed_tools();
    println!("[E2E 3] tools={tools3:?}, reply={:?}", r3.final_assistant_text());
    assert!(
        tools3.iter().any(|(name, err)| name == "read" && !err),
        "expected successful read tool call, got {tools3:?}"
    );
    assert!(
        tools3.iter().any(|(name, err)| name == "write" && !err),
        "expected successful write tool call, got {tools3:?}"
    );
    assert!(
        tools3.iter().any(|(name, err)| name == "edit" && !err),
        "expected successful edit tool call, got {tools3:?}"
    );
    let written = std::fs::read_to_string(work_tmp.path().join("output.txt"))
        .expect("output.txt should be created by Pi write/edit tools");
    assert!(
        written.trim().contains("TOTAL=42"),
        "expected TOTAL=42 in output.txt, got {written:?}"
    );

    // ------------------------------------------------------------------
    // 4. Parallel / Multi-Tool Calls in Pi (read two files + powershell/bash)
    // ------------------------------------------------------------------
    println!("[E2E 4] Parallel tool calls + powershell tool in Pi...");
    std::fs::write(work_tmp.path().join("part1.txt"), "MISTRAL").unwrap();
    std::fs::write(work_tmp.path().join("part2.txt"), "VIBE").unwrap();

    let r4 = run_pi(
        agent_tmp.path(),
        work_tmp.path(),
        &[
            "--no-extensions",
            "--no-session",
            "--tools",
            "read,powershell",
            "--provider",
            "mistral-vibe",
            "--model",
            "mistral-large-4-0",
            "--thinking",
            "low",
        ],
        "Call the read tool for BOTH `part1.txt` and `part2.txt` in parallel in your first step, then run a quick powershell command `Write-Output 'PS_OK'` using the powershell tool, and finally reply with `<part1>-<part2>-PS_OK`.",
    );
    assert_eq!(
        r4.exit_code, 0,
        "E2E 4 failed:\nstderr={}\nstdout={}",
        r4.stderr, r4.stdout
    );
    let tools4 = r4.executed_tools();
    println!("[E2E 4] tools={tools4:?}, reply={:?}", r4.final_assistant_text());
    let read_count = tools4.iter().filter(|(n, e)| n == "read" && !e).count();
    assert!(read_count >= 2, "expected >=2 read tool calls, got {tools4:?}");
    assert!(
        tools4.iter().any(|(n, e)| n == "powershell" && !e),
        "expected successful powershell tool call, got {tools4:?}"
    );
    assert!(
        r4.final_assistant_text().contains("MISTRAL-VIBE-PS_OK"),
        "expected MISTRAL-VIBE-PS_OK in {:?}",
        r4.final_assistant_text()
    );

    // ------------------------------------------------------------------
    // 5. Multi-Turn Session Persistence (--session across 3 separate Pi runs!)
    // ------------------------------------------------------------------
    println!("[E2E 5] Multi-turn session across 3 separate Pi CLI runs...");
    let session_file = work_tmp.path().join("multiturn.jsonl");
    let session_str = session_file.to_str().unwrap();
    std::fs::write(work_tmp.path().join("secret.txt"), "VAULT-99").unwrap();

    let mt1 = run_pi(
        agent_tmp.path(),
        work_tmp.path(),
        &[
            "--no-extensions",
            "--session",
            session_str,
            "--tools",
            "read,write",
            "--provider",
            "mistral-vibe",
            "--model",
            "mistral-large-4-0",
            "--thinking",
            "low",
        ],
        "Remember the exact codename ORANGE-FALCON-42. Do not call any tools yet; just reply ACKNOWLEDGED.",
    );
    assert_eq!(mt1.exit_code, 0, "MT1 failed:\n{}", mt1.stderr);
    println!("[E2E 5 Turn 1] reply={:?}", mt1.final_assistant_text());

    let mt2 = run_pi(
        agent_tmp.path(),
        work_tmp.path(),
        &[
            "--no-extensions",
            "--session",
            session_str,
            "--tools",
            "read,write",
            "--provider",
            "mistral-vibe",
            "--model",
            "mistral-large-4-0",
            "--thinking",
            "low",
        ],
        "Now use the read tool to read `secret.txt`, and reply with BOTH the codename from my first message and the contents of `secret.txt`.",
    );
    assert_eq!(mt2.exit_code, 0, "MT2 failed:\n{}", mt2.stderr);
    let mt2_text = mt2.final_assistant_text();
    println!("[E2E 5 Turn 2] tools={:?}, reply={mt2_text:?}", mt2.executed_tools());
    assert!(mt2_text.contains("ORANGE-FALCON-42"), "MT2 lost turn 1 context: {mt2_text:?}");
    assert!(mt2_text.contains("VAULT-99"), "MT2 missing secret.txt content: {mt2_text:?}");

    let mt3 = run_pi(
        agent_tmp.path(),
        work_tmp.path(),
        &[
            "--no-extensions",
            "--session",
            session_str,
            "--tools",
            "read,write",
            "--provider",
            "mistral-vibe",
            "--model",
            "mistral-large-4-0",
            "--thinking",
            "low",
        ],
        "Write a file named `summary.txt` containing `<codename>:<secret>` using the write tool, then reply SAVED.",
    );
    assert_eq!(mt3.exit_code, 0, "MT3 failed:\n{}", mt3.stderr);
    let summary = std::fs::read_to_string(work_tmp.path().join("summary.txt"))
        .expect("summary.txt written in Turn 3");
    println!("[E2E 5 Turn 3] summary.txt={summary:?}");
    assert!(
        summary.contains("ORANGE-FALCON-42") && summary.contains("VAULT-99"),
        "expected both values in summary.txt, got {summary:?}"
    );

    // ------------------------------------------------------------------
    // 6. Pi Dynamic Model Discovery Extension (zero models[] in models.json!)
    // ------------------------------------------------------------------
    if let Some(discovery_ext) = find_pi_discovery_extension() {
        println!("[E2E 6] Testing with pi-openai-model-discovery extension...");
        let dyn_agent = tempfile::tempdir().expect("dyn agent dir");
        let dyn_models_json = build_pi_models_file_json(
            &PiProviderOptions {
                provider_name: "mistral-vibe".to_owned(),
                base_url: base_url.clone(),
                api_key: "local-e2e-key".to_owned(),
                dynamic_discovery: true,
            },
            &models,
        );
        std::fs::write(
            dyn_agent.path().join("models.json"),
            serde_json::to_string_pretty(&dyn_models_json).unwrap(),
        )
        .unwrap();

        let launcher = find_pi_launcher();
        let ext_str = discovery_ext.to_str().unwrap();

        // Run without --offline so pi-openai-model-discovery fetches http://127.0.0.1:<port>/v1/models
        let out = Command::new("node")
            .arg(&launcher)
            .current_dir(work_tmp.path())
            .arg("--agent-dir")
            .arg(dyn_agent.path())
            .arg("--no-extensions")
            .arg("-e")
            .arg(ext_str)
            .arg("--no-mcp")
            .arg("--no-skills")
            .arg("--no-prompt-templates")
            .arg("--no-themes")
            .arg("--no-context-files")
            .arg("--no-session")
            .arg("--no-tools")
            .arg("--provider")
            .arg("mistral-vibe")
            .arg("--model")
            .arg("mistral-large-4-0")
            .arg("--mode")
            .arg("json")
            .arg("-p")
            .arg("--")
            .arg("Reply with DISCOVERY_OK.")
            .output()
            .expect("run pi with discovery extension");

        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "E2E 6 discovery failed:\nstderr={stderr}\nstdout={stdout}"
        );
        assert!(
            stdout.contains("DISCOVERY_OK"),
            "E2E 6 missing DISCOVERY_OK:\nstdout={stdout}"
        );
        println!("[E2E 6] Dynamic model discovery verified!");
    } else {
        println!("[E2E 6] Skipping dynamic discovery test (extension not installed)");
    }

    println!("[E2E] ALL LIVE PI TESTS PASSED!");
}
