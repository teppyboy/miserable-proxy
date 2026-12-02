//! Cross-platform OS keyring integration compatible with Mistral Vibe.
//!
//! Service & account conventions:
//! - Primary API key service: `ai.mistral.vibe` (legacy read/delete fallback: `vibe`)
//! - OIDC token session service: `ai.mistral.vibe.oidc`, account: `cli-oidc:v1:tokens`
//!
//! Honors `VIBE_TEST_DISABLE_KEYRING=1` to cleanly bypass OS keyring I/O in tests.
//! All blocking keyring calls execute on a dedicated `vibe-keyring` OS thread.

use std::sync::{mpsc, OnceLock};

use tokio::sync::oneshot;

use crate::error::ProxyError;

/// Primary Mistral Vibe keyring service name for API keys.
pub const VIBE_KEYRING_SERVICE: &str = "ai.mistral.vibe";

/// Legacy Mistral Vibe keyring service name checked as a read/delete fallback.
pub const VIBE_LEGACY_KEYRING_SERVICE: &str = "vibe";

/// Mistral Vibe keyring service name for CLI OIDC token sessions.
pub const VIBE_OIDC_KEYRING_SERVICE: &str = "ai.mistral.vibe.oidc";

/// Keyring account name for serialized CLI OIDC token JSON.
pub const VIBE_OIDC_TOKENS_ACCOUNT: &str = "cli-oidc:v1:tokens";

/// Returns `true` when `VIBE_TEST_DISABLE_KEYRING` is set to `1` or `true`.
pub fn is_keyring_disabled() -> bool {
    std::env::var("VIBE_TEST_DISABLE_KEYRING")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true"))
}

enum KeyringCommand {
    Get {
        service: String,
        account: String,
        reply: oneshot::Sender<Result<Option<String>, ProxyError>>,
    },
    Set {
        service: String,
        account: String,
        value: String,
        reply: oneshot::Sender<Result<(), ProxyError>>,
    },
    Delete {
        service: String,
        account: String,
        reply: oneshot::Sender<Result<bool, ProxyError>>,
    },
}

fn worker_tx() -> Result<&'static mpsc::Sender<KeyringCommand>, ProxyError> {
    static WORKER: OnceLock<Result<mpsc::Sender<KeyringCommand>, String>> = OnceLock::new();

    let init = WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<KeyringCommand>();
        std::thread::Builder::new()
            .name("vibe-keyring".to_owned())
            .spawn(move || {
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        KeyringCommand::Get {
                            service,
                            account,
                            reply,
                        } => {
                            let res = platform_get(&service, &account);
                            let _ = reply.send(res);
                        }
                        KeyringCommand::Set {
                            service,
                            account,
                            value,
                            reply,
                        } => {
                            let res = platform_set(&service, &account, &value);
                            let _ = reply.send(res);
                        }
                        KeyringCommand::Delete {
                            service,
                            account,
                            reply,
                        } => {
                            let res = platform_delete(&service, &account);
                            let _ = reply.send(res);
                        }
                    }
                }
            })
            .map_err(|err| format!("Failed to spawn vibe-keyring thread: {err}"))?;
        Ok(tx)
    });

    init.as_ref().map_err(|msg| ProxyError::Config(msg.clone()))
}

/// Read a secret from the OS keyring.
pub async fn get_secret(service: &str, account: &str) -> Result<Option<String>, ProxyError> {
    if is_keyring_disabled() {
        return Ok(None);
    }

    let (tx, rx) = oneshot::channel();
    worker_tx()?
        .send(KeyringCommand::Get {
            service: service.to_owned(),
            account: account.to_owned(),
            reply: tx,
        })
        .map_err(|_| ProxyError::Config("Keyring worker thread is unavailable".to_owned()))?;

    rx.await
        .map_err(|_| ProxyError::Config("Keyring worker dropped response".to_owned()))?
}

/// Store a secret in the OS keyring.
pub async fn set_secret(service: &str, account: &str, value: &str) -> Result<(), ProxyError> {
    if is_keyring_disabled() {
        return Err(ProxyError::Config(
            "OS keyring is disabled via VIBE_TEST_DISABLE_KEYRING".to_owned(),
        ));
    }

    let (tx, rx) = oneshot::channel();
    worker_tx()?
        .send(KeyringCommand::Set {
            service: service.to_owned(),
            account: account.to_owned(),
            value: value.to_owned(),
            reply: tx,
        })
        .map_err(|_| ProxyError::Config("Keyring worker thread is unavailable".to_owned()))?;

    rx.await
        .map_err(|_| ProxyError::Config("Keyring worker dropped response".to_owned()))?
}

/// Delete a secret from the OS keyring. Returns `Ok(true)` if an entry existed and was deleted.
pub async fn delete_secret(service: &str, account: &str) -> Result<bool, ProxyError> {
    if is_keyring_disabled() {
        return Ok(false);
    }

    let (tx, rx) = oneshot::channel();
    worker_tx()?
        .send(KeyringCommand::Delete {
            service: service.to_owned(),
            account: account.to_owned(),
            reply: tx,
        })
        .map_err(|_| ProxyError::Config("Keyring worker thread is unavailable".to_owned()))?;

    rx.await
        .map_err(|_| ProxyError::Config("Keyring worker dropped response".to_owned()))?
}

/// Look up a Mistral API key in `ai.mistral.vibe`, falling back to legacy `vibe`.
///
/// Returns `Ok(Some((service_name, secret)))` if found and non-empty.
pub async fn get_api_key(account: &str) -> Result<Option<(String, String)>, ProxyError> {
    for service in [VIBE_KEYRING_SERVICE, VIBE_LEGACY_KEYRING_SERVICE] {
        if let Some(secret) = get_secret(service, account).await? {
            let trimmed = secret.trim();
            if !trimmed.is_empty() {
                return Ok(Some((service.to_owned(), trimmed.to_owned())));
            }
        }
    }
    Ok(None)
}

/// Persist a Mistral API key in the primary `ai.mistral.vibe` keyring service.
pub async fn set_api_key(account: &str, api_key: &str) -> Result<(), ProxyError> {
    set_secret(VIBE_KEYRING_SERVICE, account, api_key).await
}

/// Delete a Mistral API key from both `ai.mistral.vibe` and legacy `vibe` services.
pub async fn delete_api_key(account: &str) -> Result<bool, ProxyError> {
    let mut deleted = false;
    for service in [VIBE_KEYRING_SERVICE, VIBE_LEGACY_KEYRING_SERVICE] {
        match delete_secret(service, account).await {
            Ok(true) => deleted = true,
            Ok(false) => {}
            Err(err) => {
                tracing::debug!(service, account, error = %err, "Failed to delete keyring entry");
            }
        }
    }
    Ok(deleted)
}

/// Read the serialized Mistral Vibe CLI OIDC tokens JSON from the OS keyring.
pub async fn get_oidc_tokens_json() -> Result<Option<String>, ProxyError> {
    get_secret(VIBE_OIDC_KEYRING_SERVICE, VIBE_OIDC_TOKENS_ACCOUNT).await
}

/// Store the serialized Mistral Vibe CLI OIDC tokens JSON in the OS keyring.
pub async fn set_oidc_tokens_json(json: &str) -> Result<(), ProxyError> {
    set_secret(VIBE_OIDC_KEYRING_SERVICE, VIBE_OIDC_TOKENS_ACCOUNT, json).await
}

/// Delete the Mistral Vibe CLI OIDC tokens entry from the OS keyring.
pub async fn delete_oidc_tokens_json() -> Result<bool, ProxyError> {
    delete_secret(VIBE_OIDC_KEYRING_SERVICE, VIBE_OIDC_TOKENS_ACCOUNT).await
}

// ---------------------------------------------------------------------------
// Windows backend (WinVaultKeyring-compatible via keyring 4.2 + keyring-core)
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
fn ensure_windows_store() -> Result<(), ProxyError> {
    match keyring::Entry::store_status() {
        Ok(()) => Ok(()),
        Err(err) => Err(ProxyError::Config(format!(
            "Windows Credential Manager store unavailable: {err}"
        ))),
    }
}

#[cfg(target_os = "windows")]
fn windows_entry_for_target(target: &str) -> Result<keyring_core::Entry, ProxyError> {
    use std::collections::HashMap;

    ensure_windows_store()?;
    let modifiers = HashMap::from([("target", target)]);
    keyring_core::Entry::new_with_modifiers(target, target, &modifiers).map_err(|err| {
        ProxyError::Config(format!(
            "Failed to open Windows keyring target `{target}`: {err}"
        ))
    })
}

#[cfg(target_os = "windows")]
fn platform_get(service: &str, account: &str) -> Result<Option<String>, ProxyError> {
    ensure_windows_store()?;

    // 1. Python WinVaultKeyring primary target: bare `service`, verifying `username == account`.
    let bare = windows_entry_for_target(service)?;
    match bare.get_attributes() {
        Ok(attrs) => {
            if attrs.get("username").map(String::as_str) == Some(account) {
                match bare.get_password() {
                    Ok(pw) => return Ok(Some(pw)),
                    Err(keyring_core::Error::NoEntry) => {}
                    Err(err) => {
                        return Err(ProxyError::Config(format!(
                            "Failed to read Windows keyring credential: {err}"
                        )));
                    }
                }
            }
        }
        Err(keyring_core::Error::NoEntry) => {}
        Err(err) => {
            tracing::debug!(service, account, error = %err, "Bare Windows credential lookup failed");
        }
    }

    // 2. Python WinVaultKeyring secondary target: `{account}@{service}`.
    let compound = format!("{account}@{service}");
    let compound_entry = windows_entry_for_target(&compound)?;
    match compound_entry.get_password() {
        Ok(pw) => return Ok(Some(pw)),
        Err(keyring_core::Error::NoEntry) => {}
        Err(err) => {
            return Err(ProxyError::Config(format!(
                "Failed to read Windows keyring credential: {err}"
            )));
        }
    }

    // 3. Fallback to default `keyring::Entry::new(service, account)` naming (`{account}.{service}`).
    let default_entry = keyring::Entry::new(service, account).map_err(|err| {
        ProxyError::Config(format!(
            "Failed to build default Windows keyring entry: {err}"
        ))
    })?;
    match default_entry.get_password() {
        Ok(pw) => Ok(Some(pw)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(err) => Err(ProxyError::Config(format!(
            "Failed to read Windows keyring credential: {err}"
        ))),
    }
}

#[cfg(target_os = "windows")]
fn platform_set(service: &str, account: &str, value: &str) -> Result<(), ProxyError> {
    use std::collections::HashMap;

    ensure_windows_store()?;

    let bare = windows_entry_for_target(service)?;
    let use_bare = match bare.get_attributes() {
        Err(keyring_core::Error::NoEntry) => true,
        Ok(attrs) => {
            let existing_user = attrs.get("username").map(String::as_str).unwrap_or("");
            existing_user.is_empty() || existing_user == account
        }
        Err(_) => false,
    };

    let target = if use_bare {
        service.to_owned()
    } else {
        format!("{account}@{service}")
    };

    let entry = windows_entry_for_target(&target)?;
    entry.set_password(value).map_err(|err| {
        ProxyError::Config(format!("Failed to store Windows keyring credential: {err}"))
    })?;

    // Set the credential's `username` attribute to match Python WinVaultKeyring.
    let attrs = HashMap::from([("username", account)]);
    if let Err(err) = entry.update_attributes(&attrs) {
        tracing::debug!(
            service,
            account,
            error = %err,
            "Failed to set Windows credential username attribute"
        );
    }

    Ok(())
}

#[cfg(target_os = "windows")]
fn platform_delete(service: &str, account: &str) -> Result<bool, ProxyError> {
    ensure_windows_store()?;
    let mut deleted = false;

    // 1. Delete bare `service` only if its username matches `account` (or is unset).
    if let Ok(bare) = windows_entry_for_target(service) {
        if let Ok(attrs) = bare.get_attributes() {
            let existing_user = attrs.get("username").map(String::as_str).unwrap_or("");
            if existing_user == account || existing_user.is_empty() {
                match bare.delete_credential() {
                    Ok(()) => deleted = true,
                    Err(keyring_core::Error::NoEntry) => {}
                    Err(err) => {
                        return Err(ProxyError::Config(format!(
                            "Failed to delete Windows keyring credential: {err}"
                        )));
                    }
                }
            }
        }
    }

    // 2. Delete `{account}@{service}` if present.
    let compound = format!("{account}@{service}");
    if let Ok(compound_entry) = windows_entry_for_target(&compound) {
        match compound_entry.delete_credential() {
            Ok(()) => deleted = true,
            Err(keyring_core::Error::NoEntry) => {}
            Err(err) => {
                return Err(ProxyError::Config(format!(
                    "Failed to delete Windows keyring credential: {err}"
                )));
            }
        }
    }

    // 3. Delete default `keyring::Entry::new(service, account)` if present.
    if let Ok(default_entry) = keyring::Entry::new(service, account) {
        match default_entry.delete_credential() {
            Ok(()) => deleted = true,
            Err(keyring::Error::NoEntry) => {}
            Err(err) => {
                return Err(ProxyError::Config(format!(
                    "Failed to delete Windows keyring credential: {err}"
                )));
            }
        }
    }

    Ok(deleted)
}

// ---------------------------------------------------------------------------
// macOS backend (/usr/bin/security)
// ---------------------------------------------------------------------------

/// Safely quote a single argument for `/usr/bin/security -i` interactive stdin commands.
///
/// Rejects NUL and newline/CR characters (which could split commands in interactive mode)
/// and escapes backslashes and double quotes inside double quotes.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn quote_macos_security_arg(arg: &str) -> Result<String, ProxyError> {
    if arg.contains('\0') || arg.contains('\n') || arg.contains('\r') {
        return Err(ProxyError::Config(
            "macOS Keychain argument must not contain newline, carriage return, or NUL characters"
                .to_owned(),
        ));
    }

    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for ch in arg.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            other => out.push(other),
        }
    }
    out.push('"');
    Ok(out)
}

/// Format an `add-generic-password` command for `/usr/bin/security -i` stdin so the secret
/// value is never exposed in process `argv` and Keychain ACLs remain enforced (no `-A`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn format_macos_security_add_command(
    service: &str,
    account: &str,
    value: &str,
) -> Result<String, ProxyError> {
    let q_service = quote_macos_security_arg(service)?;
    let q_account = quote_macos_security_arg(account)?;
    let q_value = quote_macos_security_arg(value)?;
    Ok(format!(
        "add-generic-password -U -s {q_service} -a {q_account} -w {q_value}\n"
    ))
}

#[cfg(target_os = "macos")]
fn platform_get(service: &str, account: &str) -> Result<Option<String>, ProxyError> {
    let output = std::process::Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", service, "-a", account, "-w"])
        .output()
        .map_err(|err| ProxyError::Config(format!("Failed to invoke /usr/bin/security: {err}")))?;

    if output.status.success() {
        let mut raw = String::from_utf8(output.stdout).map_err(|_| {
            ProxyError::Config("macOS Keychain entry is not valid UTF-8".to_owned())
        })?;
        if raw.ends_with('\n') {
            raw.pop();
            if raw.ends_with('\r') {
                raw.pop();
            }
        }
        return Ok(Some(raw));
    }

    if output.status.code() == Some(44) {
        return Ok(None);
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(ProxyError::Config(format!(
        "macOS Keychain read failed (exit {:?}): {}",
        output.status.code(),
        stderr.trim()
    )))
}

#[cfg(target_os = "macos")]
fn platform_set(service: &str, account: &str, value: &str) -> Result<(), ProxyError> {
    use std::io::Write;
    use std::process::Stdio;

    let cmd_line = format_macos_security_add_command(service, account, value)?;

    let mut child = std::process::Command::new("/usr/bin/security")
        .arg("-i")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| ProxyError::Config(format!("Failed to invoke /usr/bin/security: {err}")))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(cmd_line.as_bytes()).map_err(|err| {
            ProxyError::Config(format!(
                "Failed to write command to /usr/bin/security stdin: {err}"
            ))
        })?;
    }

    let output = child.wait_with_output().map_err(|err| {
        ProxyError::Config(format!("Failed waiting for /usr/bin/security: {err}"))
    })?;

    if output.status.success() {
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(ProxyError::Config(format!(
        "macOS Keychain write failed (exit {:?}): {}",
        output.status.code(),
        stderr.trim()
    )))
}

#[cfg(target_os = "macos")]
fn platform_delete(service: &str, account: &str) -> Result<bool, ProxyError> {
    let output = std::process::Command::new("/usr/bin/security")
        .args(["delete-generic-password", "-s", service, "-a", account])
        .output()
        .map_err(|err| ProxyError::Config(format!("Failed to invoke /usr/bin/security: {err}")))?;

    if output.status.success() {
        return Ok(true);
    }

    if output.status.code() == Some(44) {
        return Ok(false);
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(ProxyError::Config(format!(
        "macOS Keychain delete failed (exit {:?}): {}",
        output.status.code(),
        stderr.trim()
    )))
}

// ---------------------------------------------------------------------------
// Linux / other Unix backend (keyring crate)
// ---------------------------------------------------------------------------

#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
fn platform_get(service: &str, account: &str) -> Result<Option<String>, ProxyError> {
    let entry = keyring::Entry::new(service, account)
        .map_err(|err| ProxyError::Config(format!("Failed to open OS keyring entry: {err}")))?;
    match entry.get_password() {
        Ok(pw) => Ok(Some(pw)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(err) => Err(ProxyError::Config(format!(
            "Failed to read OS keyring credential: {err}"
        ))),
    }
}

#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
fn platform_set(service: &str, account: &str, value: &str) -> Result<(), ProxyError> {
    let entry = keyring::Entry::new(service, account)
        .map_err(|err| ProxyError::Config(format!("Failed to open OS keyring entry: {err}")))?;
    entry
        .set_password(value)
        .map_err(|err| ProxyError::Config(format!("Failed to write OS keyring credential: {err}")))
}

#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
fn platform_delete(service: &str, account: &str) -> Result<bool, ProxyError> {
    let entry = keyring::Entry::new(service, account)
        .map_err(|err| ProxyError::Config(format!("Failed to open OS keyring entry: {err}")))?;
    match entry.delete_credential() {
        Ok(()) => Ok(true),
        Err(keyring::Error::NoEntry) => Ok(false),
        Err(err) => Err(ProxyError::Config(format!(
            "Failed to delete OS keyring credential: {err}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disabled_keyring_short_circuits_without_touching_os() {
        let _guard = crate::auth::test_env_lock().await;
        let prev = std::env::var_os("VIBE_TEST_DISABLE_KEYRING");
        std::env::set_var("VIBE_TEST_DISABLE_KEYRING", "1");

        assert!(is_keyring_disabled());
        assert_eq!(
            get_secret(VIBE_KEYRING_SERVICE, "MISTRAL_API_KEY")
                .await
                .expect("get"),
            None
        );
        assert!(
            set_secret(VIBE_KEYRING_SERVICE, "MISTRAL_API_KEY", "sk-test")
                .await
                .is_err()
        );
        assert!(!delete_secret(VIBE_KEYRING_SERVICE, "MISTRAL_API_KEY")
            .await
            .expect("delete"));

        match prev {
            Some(v) => std::env::set_var("VIBE_TEST_DISABLE_KEYRING", v),
            None => std::env::remove_var("VIBE_TEST_DISABLE_KEYRING"),
        }
    }

    #[test]
    fn macos_security_stdin_command_quotes_safely_and_omits_permissive_acl_flag() {
        let cmd = format_macos_security_add_command(
            "ai.mistral.vibe",
            "MISTRAL_API_KEY",
            r#"sk-test "quoted" \backslash $var"#,
        )
        .expect("format command");

        assert!(cmd.starts_with("add-generic-password -U -s "));
        assert!(
            !cmd.contains(" -A "),
            "must not pass -A permissive ACL flag: {cmd}"
        );
        assert!(cmd.ends_with('\n'));
        assert_eq!(
            cmd,
            "add-generic-password -U -s \"ai.mistral.vibe\" -a \"MISTRAL_API_KEY\" -w \"sk-test \\\"quoted\\\" \\\\backslash $var\"\n"
        );

        // Newlines, carriage returns, and NUL bytes must be rejected to prevent command splitting.
        assert!(
            format_macos_security_add_command("svc", "acc", "line1\nadd-generic-password").is_err()
        );
        assert!(format_macos_security_add_command("svc", "acc", "line1\rline2").is_err());
        assert!(format_macos_security_add_command("svc\0bad", "acc", "val").is_err());
        assert!(format_macos_security_add_command("svc", "acc\nbad", "val").is_err());
    }
}
