//! Vibe's OIDC token storage modes and on-disk format.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{dotenv, keyring};
use crate::error::ProxyError;

const NORMAL: &str = keyring::VIBE_OIDC_TOKENS_ACCOUNT;
const OVERFLOW: &str = "cli-oidc:v1:tokens:overflow";

#[derive(Default)]
enum Mode {
    #[default]
    Auto,
    Keyring,
    File,
    Memory,
}

#[derive(Default)]
pub(super) struct OidcStore {
    mode: Mode,
    path: PathBuf,
}

#[derive(Deserialize, Serialize)]
struct FileStore {
    version: u32,
    entries: BTreeMap<String, String>,
}

impl OidcStore {
    pub(super) fn new(home: &Path, setting: Option<String>) -> Result<Self, ProxyError> {
        let mode = match setting
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "" => Mode::Auto,
            "keyring" => Mode::Keyring,
            "file" => Mode::File,
            "memory" => Mode::Memory,
            _ => {
                return Err(ProxyError::Config(
                    "VIBE_TOKEN_STORE must be keyring, file, or memory".to_owned(),
                ))
            }
        };
        Ok(Self {
            mode,
            path: home.join("oidc_tokens.json"),
        })
    }

    pub(super) fn is_memory(&self) -> bool {
        matches!(self.mode, Mode::Memory)
    }

    pub(super) async fn read(&self) -> Result<Option<String>, ProxyError> {
        match self.mode {
            Mode::Memory => Ok(None),
            Mode::Keyring => keyring::get_oidc_tokens_json().await,
            Mode::File => Ok(self.read_file()?.remove(NORMAL)),
            Mode::Auto => match keyring::get_oidc_tokens_json().await {
                Ok(Some(raw)) => Ok(Some(raw)),
                keyring_result => {
                    let mut entries = self.read_file()?;
                    if let Some(raw) = entries.remove(OVERFLOW).or_else(|| entries.remove(NORMAL)) {
                        Ok(Some(raw))
                    } else {
                        keyring_result
                    }
                }
            },
        }
    }

    pub(super) async fn save(&self, raw: String) -> Result<String, ProxyError> {
        match self.mode {
            Mode::Memory => Ok("process memory (not reusable across commands)".to_owned()),
            Mode::Keyring => Self::save_keyring(&raw).await,
            Mode::File => self.write_file(NORMAL, raw),
            Mode::Auto => {
                #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
                if !self.path.as_os_str().is_empty()
                    && !keyring::is_keyring_disabled()
                    && !tokio::task::spawn_blocking(|| ::keyring::Entry::store_status().is_ok())
                        .await
                        .map_err(|_| {
                            ProxyError::Internal(
                                "Could not check OS keyring availability".to_owned(),
                            )
                        })?
                {
                    tracing::warn!(path = %self.path.display(), "OS keyring unavailable; saving OIDC tokens to a local file");
                    return self.write_file(NORMAL, raw);
                }
                let existing_keyring = keyring::get_oidc_tokens_json().await;
                if !matches!(existing_keyring, Ok(Some(_))) {
                    let entries = self.read_file()?;
                    if entries.contains_key(OVERFLOW) {
                        return self.write_file(OVERFLOW, raw);
                    }
                    if entries.contains_key(NORMAL) {
                        return self.write_file(NORMAL, raw);
                    }
                }
                // Vibe's Windows keyring uses UTF-16 for password strings.
                if !self.path.as_os_str().is_empty()
                    && cfg!(windows)
                    && raw.encode_utf16().count() > 1280
                {
                    let storage = self.write_file(OVERFLOW, raw)?;
                    if let Err(err) = keyring::delete_oidc_tokens_json().await {
                        let _ = self.remove_file_entry(OVERFLOW);
                        return Err(err);
                    }
                    return Ok(storage);
                }
                let storage = Self::save_keyring(&raw).await?;
                if let Err(err) = self.remove_file_entry(OVERFLOW) {
                    tracing::warn!(%err, "Could not clear stale OIDC overflow entry");
                }
                Ok(storage)
            }
        }
    }

    async fn save_keyring(raw: &str) -> Result<String, ProxyError> {
        keyring::set_oidc_tokens_json(raw).await?;
        Ok("OS keyring (ai.mistral.vibe.oidc / cli-oidc:v1:tokens)".to_owned())
    }

    pub(super) async fn stored_for_logout(&self) -> Vec<String> {
        let mut bundles = Vec::new();
        match keyring::get_oidc_tokens_json().await {
            Ok(Some(raw)) => bundles.push(raw),
            Ok(None) => {}
            Err(err) => tracing::debug!(%err, "Could not read leftover OIDC keyring entry"),
        }
        match self.read_file() {
            Ok(mut entries) => bundles.extend(
                [NORMAL, OVERFLOW]
                    .into_iter()
                    .filter_map(|key| entries.remove(key)),
            ),
            Err(err) => tracing::debug!(%err, "Could not read leftover OIDC file entries"),
        }
        bundles
    }

    pub(super) async fn clear(&self) -> Result<(), ProxyError> {
        let file_result = self.clear_file();
        let keyring_result = keyring::delete_oidc_tokens_json().await;
        file_result?;
        if matches!(self.mode, Mode::File | Mode::Memory) {
            // Also clear stale keyring credentials when the backend is available.
            if let Err(err) = keyring_result {
                tracing::debug!(%err, "Could not clear leftover OIDC keyring entry");
            }
            Ok(())
        } else {
            keyring_result.map(|_| ())
        }
    }

    fn read_file(&self) -> Result<BTreeMap<String, String>, ProxyError> {
        if self.path.as_os_str().is_empty() {
            return Ok(BTreeMap::new());
        }
        let file = match open_private_store(&self.path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(err) => return Err(store_io_error(err)),
        };

        // OIDC bundles are small; reject oversized files without reading them into memory.
        let mut bytes = Vec::new();
        file.take(1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(store_io_error)?;
        let store: FileStore = serde_json::from_slice(&bytes)
            .map_err(|_| ProxyError::Config("Invalid OIDC token store file".to_owned()))?;
        if bytes.len() > 1024 * 1024 || store.version != 1 {
            return Err(ProxyError::Config(
                "Unsupported OIDC token store file".to_owned(),
            ));
        }
        Ok(store.entries)
    }

    fn write_file(&self, key: &str, raw: String) -> Result<String, ProxyError> {
        // Preserve keys written by a newer client in the same format, and reject unknown formats.
        let mut entries = self.read_file()?;
        entries.remove(NORMAL);
        entries.remove(OVERFLOW);
        entries.insert(key.to_owned(), raw);
        self.write_entries(entries)?;
        Ok(self.path.display().to_string())
    }

    pub(super) fn clear_file(&self) -> Result<(), ProxyError> {
        self.remove_file_entry(NORMAL)?;
        self.remove_file_entry(OVERFLOW)
    }

    fn remove_file_entry(&self, key: &str) -> Result<(), ProxyError> {
        let mut entries = self.read_file()?;
        let changed = entries.remove(key).is_some();
        if !changed {
            return Ok(());
        }
        if entries.is_empty() {
            return match fs::remove_file(&self.path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(store_io_error(err)),
            };
        }
        self.write_entries(entries)
    }

    fn write_entries(&self, entries: BTreeMap<String, String>) -> Result<(), ProxyError> {
        let data = serde_json::to_string(&FileStore {
            version: 1,
            entries,
        })
        .map_err(|_| ProxyError::Internal("Could not serialize OIDC token store".to_owned()))?;
        dotenv::write_private_file(&self.path, &data)
    }
}

#[cfg(unix)]
fn open_private_store(path: &Path) -> std::io::Result<fs::File> {
    use rustix::fs::{open, Mode, OFlags};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let fd = open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let file = fs::File::from(fd);
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != rustix::process::geteuid().as_raw() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "OIDC token store must be a regular file owned by the current user",
        ));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        tracing::warn!(path = %path.display(), "Restricted OIDC token file permissions to 0600");
    }
    Ok(file)
}

#[cfg(not(unix))]
fn open_private_store(path: &Path) -> std::io::Result<fs::File> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "OIDC token store must be a regular file, not a symlink",
        ));
    }
    fs::File::open(path)
}

fn store_io_error(err: std::io::Error) -> ProxyError {
    ProxyError::Config(format!("Could not access OIDC token store file: {err}"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn file_store_refuses_symlinks_and_tightens_regular_files() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("oidc_tokens.json");
        let other = home.path().join("other.json");
        fs::write(&other, "{}").unwrap();
        symlink(&other, &path).unwrap();
        assert!(open_private_store(&path).is_err());
        fs::remove_file(&path).unwrap();
        fs::write(&path, "{}").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let file = open_private_store(&path).unwrap();
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
}
