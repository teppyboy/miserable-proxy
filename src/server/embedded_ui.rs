//! Build-time embedded Rune Web UI assets, HTTP `Accept-Encoding` / `If-None-Match` negotiation,
//! and on-demand gzip decompression for clients that do not advertise gzip support.

use std::io::Read as _;

use axum::http::{header, HeaderMap};
use flate2::read::GzDecoder;

/// A single Web UI static asset embedded into the binary at build time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbeddedAsset {
    pub path: &'static str,
    pub content_type: &'static str,
    pub etag: &'static str,
    pub is_gzip: bool,
    pub raw_len: usize,
    pub data: &'static [u8],
}

include!(concat!(env!("OUT_DIR"), "/embedded_ui_assets.rs"));

/// Return `true` if a complete Rune Web UI bundle (`index.html`) is embedded in this binary.
pub fn has_embedded_ui() -> bool {
    lookup_embedded_asset("index.html").is_some()
}

/// Look up an embedded asset by normalized forward-slash relative path (e.g. `"app_bg.wasm"`).
pub fn lookup_embedded_asset(rel_path: &str) -> Option<&'static EmbeddedAsset> {
    EMBEDDED_UI_ASSETS
        .binary_search_by_key(&rel_path, |asset| asset.path)
        .ok()
        .and_then(|idx| EMBEDDED_UI_ASSETS.get(idx))
}

/// Return all embedded UI assets sorted by relative path.
pub fn embedded_assets() -> &'static [EmbeddedAsset] {
    EMBEDDED_UI_ASSETS
}

/// Number of static Web UI assets embedded in this binary.
pub fn embedded_asset_count() -> usize {
    EMBEDDED_UI_ASSETS.len()
}

/// Total bytes stored in the binary for embedded Web UI assets (after build-time compression).
pub fn embedded_total_compressed_bytes() -> usize {
    EMBEDDED_UI_ASSETS.iter().map(|asset| asset.data.len()).sum()
}

/// Determine whether the request's `Accept-Encoding` headers allow `gzip` (or `x-gzip`) responses.
pub fn accepts_gzip(headers: &HeaderMap) -> bool {
    let mut explicit_gzip: Option<f32> = None;
    let mut wildcard: Option<f32> = None;

    for header_value in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(raw) = header_value.to_str() else {
            continue;
        };

        for item in raw.split(',') {
            let mut parts = item.split(';');
            let Some(coding) = parts.next().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };

            let mut weight = 1.0_f32;
            let mut invalid_q = false;
            for param in parts {
                if let Some((key, val)) = param.split_once('=') {
                    if key.trim().eq_ignore_ascii_case("q") {
                        match parse_qvalue(val.trim()) {
                            Some(q) => weight = q,
                            None => invalid_q = true,
                        }
                    }
                }
            }
            if invalid_q {
                continue;
            }

            if coding.eq_ignore_ascii_case("gzip") || coding.eq_ignore_ascii_case("x-gzip") {
                explicit_gzip = Some(match explicit_gzip {
                    Some(prev) => prev.max(weight),
                    None => weight,
                });
            } else if coding == "*" {
                wildcard = Some(match wildcard {
                    Some(prev) => prev.max(weight),
                    None => weight,
                });
            }
        }
    }

    if let Some(weight) = explicit_gzip {
        weight > 0.0
    } else if let Some(weight) = wildcard {
        weight > 0.0
    } else {
        false
    }
}

fn parse_qvalue(raw: &str) -> Option<f32> {
    if raw.is_empty() {
        return None;
    }
    let val = raw.parse::<f32>().ok()?;
    if val.is_finite() && (0.0..=1.0).contains(&val) {
        Some(val)
    } else {
        None
    }
}

/// Return `true` if any `If-None-Match` header entry matches `etag` (supporting weak `W/` and `*`).
pub fn etag_matches(headers: &HeaderMap, etag: &str) -> bool {
    for header_value in headers.get_all(header::IF_NONE_MATCH) {
        let Ok(raw) = header_value.to_str() else {
            continue;
        };
        for candidate in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if candidate == "*" {
                return true;
            }
            let normalized = candidate.strip_prefix("W/").unwrap_or(candidate);
            if normalized == etag {
                return true;
            }
        }
    }
    false
}

/// Decompress a gzip-encoded embedded asset into raw bytes.
pub fn decompress_gzip(compressed: &[u8]) -> Result<Vec<u8>, std::io::Error> {
    decompress_gzip_with_capacity(compressed, 0)
}

/// Decompress a gzip-encoded embedded asset into a pre-allocated buffer of `capacity_hint` bytes.
pub fn decompress_gzip_with_capacity(
    compressed: &[u8],
    capacity_hint: usize,
) -> Result<Vec<u8>, std::io::Error> {
    let mut decoder = GzDecoder::new(compressed);
    let mut out = Vec::with_capacity(capacity_hint);
    decoder.read_to_end(&mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::path::Path;

    use axum::http::HeaderValue;
    use flate2::{write::GzEncoder, Compression};

    use super::*;
    use crate::server::admin::{active_ui_mode, resolve_ui_dir};

    fn headers_with(name: header::HeaderName, values: &[&str]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for val in values {
            map.append(name.clone(), HeaderValue::from_str(val).unwrap());
        }
        map
    }

    #[test]
    fn accepts_gzip_respects_weights_wildcards_and_exclusions() {
        assert!(!accepts_gzip(&HeaderMap::new()));
        assert!(accepts_gzip(&headers_with(
            header::ACCEPT_ENCODING,
            &["gzip, deflate, br"],
        )));
        assert!(accepts_gzip(&headers_with(
            header::ACCEPT_ENCODING,
            &["GZIP"],
        )));
        assert!(accepts_gzip(&headers_with(
            header::ACCEPT_ENCODING,
            &["x-gzip;q=0.5"],
        )));
        assert!(!accepts_gzip(&headers_with(
            header::ACCEPT_ENCODING,
            &["br, deflate"],
        )));
        assert!(accepts_gzip(&headers_with(
            header::ACCEPT_ENCODING,
            &["*"],
        )));
        assert!(!accepts_gzip(&headers_with(
            header::ACCEPT_ENCODING,
            &["*;q=0"],
        )));
        assert!(!accepts_gzip(&headers_with(
            header::ACCEPT_ENCODING,
            &["gzip;q=0, *;q=1.0"],
        )));
        assert!(!accepts_gzip(&headers_with(
            header::ACCEPT_ENCODING,
            &["gzip;q=0.0"],
        )));
        assert!(!accepts_gzip(&headers_with(
            header::ACCEPT_ENCODING,
            &["gzip;q=invalid"],
        )));
        assert!(accepts_gzip(&headers_with(
            header::ACCEPT_ENCODING,
            &["deflate", "br, gzip;q=0.8"],
        )));
    }

    #[test]
    fn etag_matches_handles_exact_weak_lists_and_wildcard() {
        let etag = "\"sha256-0123456789abcdef\"";
        assert!(!etag_matches(&HeaderMap::new(), etag));
        assert!(etag_matches(
            &headers_with(header::IF_NONE_MATCH, &[etag]),
            etag,
        ));
        assert!(etag_matches(
            &headers_with(header::IF_NONE_MATCH, &["W/\"sha256-0123456789abcdef\""]),
            etag,
        ));
        assert!(etag_matches(
            &headers_with(
                header::IF_NONE_MATCH,
                &["\"other\", W/\"sha256-0123456789abcdef\", \"another\""],
            ),
            etag,
        ));
        assert!(etag_matches(
            &headers_with(header::IF_NONE_MATCH, &["*"]),
            etag,
        ));
        assert!(!etag_matches(
            &headers_with(header::IF_NONE_MATCH, &["\"sha256-ffffffffffffffff\""]),
            etag,
        ));
    }

    #[test]
    fn decompress_gzip_round_trips_and_rejects_corrupt_input() {
        let original = b"\0asm\x01\0\0\0hello-embedded-rune-ui-payload-payload-payload";
        let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
        encoder.write_all(original).unwrap();
        let compressed = encoder.finish().unwrap();

        let restored = decompress_gzip(&compressed).unwrap();
        assert_eq!(restored, original);
        assert!(decompress_gzip(b"not-valid-gzip-bytes").is_err());
    }

    #[test]
    fn active_ui_mode_reports_expected_precedence() {
        assert_eq!(
            active_ui_mode(Some(Path::new("custom-ui-dir"))),
            "custom-dir"
        );
        let expected_default = if has_embedded_ui() {
            "embedded"
        } else if resolve_ui_dir(None).is_some() {
            "disk-dir"
        } else {
            "fallback"
        };
        assert_eq!(active_ui_mode(None), expected_default);

        if has_embedded_ui() {
            assert!(embedded_asset_count() >= 3);
            assert!(embedded_total_compressed_bytes() > 0);
            assert!(lookup_embedded_asset("index.html").is_some());
            assert!(lookup_embedded_asset("app.js").is_some());
            assert!(lookup_embedded_asset("app_bg.wasm").is_some());
        } else {
            assert_eq!(embedded_asset_count(), 0);
            assert_eq!(embedded_total_compressed_bytes(), 0);
        }
    }
}
