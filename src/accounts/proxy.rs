//! Per-account proxy URL validation, password redaction, and API key masking helpers.

use url::Url;

use crate::error::ProxyError;

/// Validate and trim a per-account proxy URL.
///
/// Accepts `http://`, `https://`, `socks5://`, and `socks5h://` URLs with a non-empty host
/// and no embedded whitespace or control characters.
pub fn validate_proxy_url(raw: &str) -> Result<String, ProxyError> {
    if raw.chars().any(|c| c == '\r' || c == '\n' || c.is_control()) {
        return Err(ProxyError::InvalidRequest(
            "Proxy URL must not contain newlines or control characters".to_owned(),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ProxyError::InvalidRequest(
            "Proxy URL cannot be empty".to_owned(),
        ));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(ProxyError::InvalidRequest(
            "Proxy URL must not contain whitespace".to_owned(),
        ));
    }

    let parsed = Url::parse(trimmed).map_err(|err| {
        ProxyError::InvalidRequest(format!(
            "Invalid proxy URL `{}`: {err}",
            redact_proxy_url(trimmed)
        ))
    })?;

    if !matches!(
        parsed.scheme(),
        "http" | "https" | "socks5" | "socks5h"
    ) {
        return Err(ProxyError::InvalidRequest(format!(
            "Unsupported proxy scheme `{}` (expected http, https, socks5, or socks5h)",
            parsed.scheme()
        )));
    }

    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(ProxyError::InvalidRequest(
            "Proxy URL must include a non-empty host".to_owned(),
        ));
    }

    Ok(trimmed.to_owned())
}

/// Redact any embedded password from a proxy URL while preserving scheme, username, host, and port.
///
/// Example: `socks5h://user:secret@host:1080` -> `socks5h://user:***@host:1080`.
pub fn redact_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let had_trailing_slash = trimmed.ends_with('/');
    match Url::parse(trimmed) {
        Ok(mut parsed) => {
            if parsed.password().is_some() {
                let _ = parsed.set_password(Some("***"));
            }
            let rendered = parsed.as_str();
            if !had_trailing_slash && rendered.ends_with('/') {
                rendered.trim_end_matches('/').to_owned()
            } else {
                rendered.to_owned()
            }
        }
        Err(_) => {
            if trimmed.contains('@') {
                "[REDACTED_PROXY]".to_owned()
            } else {
                trimmed.to_owned()
            }
        }
    }
}

/// Mask a secret API key for safe display in CLI tables, logs, and Admin API responses.
///
/// Keys of length >= 10 show the first 4 and last 4 characters separated by `…` (`ab12…yz89`);
/// shorter keys are replaced entirely with `***`.
pub fn mask_api_key(secret: &str) -> String {
    let trimmed = secret.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() < 10 {
        return "***".to_owned();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_supported_proxy_schemes_and_rejects_bad_inputs() {
        for good in [
            "http://127.0.0.1:8080",
            "https://proxy.example.com:8443",
            "socks5://127.0.0.1:1080",
            "socks5h://user:pass@proxy.example.com:1080",
            "  http://127.0.0.1:8888  ",
        ] {
            let validated = validate_proxy_url(good).expect("valid proxy");
            assert_eq!(validated, good.trim());
        }

        for bad in [
            "",
            "   ",
            "ftp://127.0.0.1:21",
            "socks4://127.0.0.1:1080",
            "http://",
            "socks5h://",
            "http://127.0.0.1:8080/has space",
            "http://127.0.0.1:8080\nfoo",
            "not-a-url",
        ] {
            assert!(
                validate_proxy_url(bad).is_err(),
                "expected `{bad}` to be rejected"
            );
        }
    }

    #[test]
    fn redacts_proxy_passwords_without_leaking() {
        assert_eq!(
            redact_proxy_url("socks5h://user:supersecret@host.example:1080"),
            "socks5h://user:***@host.example:1080"
        );
        assert_eq!(
            redact_proxy_url("http://alice:p@ss@127.0.0.1:8080"),
            "http://alice:***@127.0.0.1:8080"
        );
        assert_eq!(
            redact_proxy_url(":::malformed:secret@host"),
            "[REDACTED_PROXY]"
        );
        assert_eq!(
            redact_proxy_url("http://alice:s3cr3t@127.0.0.1:8080"),
            "http://alice:***@127.0.0.1:8080"
        );
        assert_eq!(
            redact_proxy_url("http://127.0.0.1:8080"),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            redact_proxy_url("socks5://onlyuser@127.0.0.1:1080"),
            "socks5://onlyuser@127.0.0.1:1080"
        );
    }

    #[test]
    fn masks_api_keys_safely() {
        assert_eq!(mask_api_key("ab12cdefghyz89"), "ab12…yz89");
        assert_eq!(mask_api_key("1234567890"), "1234…7890");
        assert_eq!(mask_api_key("shortkey9"), "***");
        assert_eq!(mask_api_key(""), "***");
    }
}
