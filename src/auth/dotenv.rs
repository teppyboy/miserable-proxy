//! Pure-Rust `python-dotenv`-compatible `.env` parser and file mutator.
//!
//! Supports:
//! - Optional `export ` prefix (`export KEY=VALUE`)
//! - Single-quoted values (`'...'`), double-quoted values (`"..."`) with escape
//!   sequences (`\n`, `\r`, `\t`, `\"`, `\\`), and unquoted values
//! - Inline `#` comments on unquoted values and comment-only lines
//! - Blank lines and both CRLF and LF line endings
//! - Comment/order-preserving upsert and removal with `0600`/`0700` Unix permissions

use std::path::Path;

use crate::error::ProxyError;

/// Internal representation of a `.env` file split into raw non-entry lines and
/// parsed `KEY=VALUE` entries so edits preserve comments, blank lines, and formatting.
#[derive(Debug, Clone)]
enum Segment {
    /// Blank line, comment line, or unparseable line preserved verbatim (including line ending).
    Raw(String),
    /// Parsed `KEY=VALUE` entry with its original raw text (including line ending).
    Entry {
        raw: String,
        key: String,
        value: String,
    },
}

/// Parse `.env` file contents into an ordered list of `(key, value)` pairs.
///
/// Compatible with `python-dotenv` syntax:
/// - Strips a leading UTF-8 BOM if present.
/// - Handles CRLF and LF line endings.
/// - Supports `export KEY=VALUE`.
/// - Supports single-quoted values, double-quoted values with `\n`, `\r`, `\t`,
///   `\"`, `\\` escapes, and unquoted values with inline `#` comments.
pub fn parse_dotenv(content: &str) -> Vec<(String, String)> {
    parse_segments(content)
        .into_iter()
        .filter_map(|seg| match seg {
            Segment::Entry { key, value, .. } => Some((key, value)),
            Segment::Raw(_) => None,
        })
        .collect()
}

/// Read a single variable from a `.env` file, returning the last occurrence if repeated.
///
/// Returns `None` if the file cannot be read or the key is not present.
pub fn read_dotenv_var(path: &Path, key: &str) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    parse_dotenv(&content)
        .into_iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

/// Insert or update `key=value` in the `.env` file at `path`.
///
/// Preserves existing entries, comments, blank lines, and line-ending style.
/// Creates parent directories if missing. On Unix, ensures the parent directory
/// has mode `0700` (when created or tightened) and the `.env` file has mode `0600`.
pub fn upsert_dotenv_var(path: &Path, key: &str, value: &str) -> Result<(), ProxyError> {
    validate_env_key(key)?;

    let existing = match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(ProxyError::Config(format!(
                "Failed to read .env file `{}`: {err}",
                path.display()
            )));
        }
    };

    let line_ending = existing
        .as_deref()
        .map(detect_line_ending)
        .unwrap_or("\n");
    let formatted_value = format_dotenv_value(value);

    let mut out = String::new();
    if let Some(content) = existing {
        let segments = parse_segments(&content);
        let mut replaced = false;
        let mut last_had_newline = true;

        for seg in segments {
            match seg {
                Segment::Raw(raw) => {
                    last_had_newline = raw.ends_with('\n');
                    out.push_str(&raw);
                }
                Segment::Entry {
                    raw,
                    key: existing_key,
                    ..
                } => {
                    if existing_key == key {
                        if !replaced {
                            let prefix = preserve_export_prefix(&raw);
                            let had_nl = raw.ends_with('\n');
                            let nl = if had_nl { line_ending } else { "" };
                            out.push_str(prefix);
                            out.push_str(key);
                            out.push('=');
                            out.push_str(&formatted_value);
                            out.push_str(nl);
                            last_had_newline = had_nl;
                            replaced = true;
                        }
                        // Drop duplicate definitions of the same key.
                    } else {
                        last_had_newline = raw.ends_with('\n');
                        out.push_str(&raw);
                    }
                }
            }
        }

        if !replaced {
            if !out.is_empty() && !last_had_newline {
                out.push_str(line_ending);
            }
            out.push_str(key);
            out.push('=');
            out.push_str(&formatted_value);
            out.push_str(line_ending);
        } else if !out.ends_with('\n') {
            out.push_str(line_ending);
        }
    } else {
        out.push_str(key);
        out.push('=');
        out.push_str(&formatted_value);
        out.push_str(line_ending);
    }

    write_dotenv_secure(path, &out)
}

/// Remove all occurrences of `key` from the `.env` file at `path`.
///
/// Returns `Ok(true)` if at least one matching entry was removed, or `Ok(false)`
/// if the file did not exist or did not contain `key`.
pub fn remove_dotenv_var(path: &Path, key: &str) -> Result<bool, ProxyError> {
    let content = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(ProxyError::Config(format!(
                "Failed to read .env file `{}`: {err}",
                path.display()
            )));
        }
    };

    let segments = parse_segments(&content);
    let mut removed = false;
    let mut out = String::with_capacity(content.len());

    for seg in segments {
        match seg {
            Segment::Raw(raw) => out.push_str(&raw),
            Segment::Entry {
                raw,
                key: existing_key,
                ..
            } => {
                if existing_key == key {
                    removed = true;
                } else {
                    out.push_str(&raw);
                }
            }
        }
    }

    if !removed {
        return Ok(false);
    }

    write_dotenv_secure(path, &out)?;
    Ok(true)
}

fn validate_env_key(key: &str) -> Result<(), ProxyError> {
    if key.is_empty()
        || !key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        || key.chars().next().is_some_and(|c| c.is_ascii_digit())
    {
        return Err(ProxyError::Config(format!(
            "Invalid environment variable key `{key}`"
        )));
    }
    Ok(())
}

fn detect_line_ending(content: &str) -> &'static str {
    if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

fn preserve_export_prefix(raw: &str) -> &str {
    let trimmed_start = raw.trim_start_matches([' ', '\t']);
    let leading_ws_len = raw.len() - trimmed_start.len();
    if let Some(after_export) = trimmed_start.strip_prefix("export") {
        if after_export.starts_with([' ', '\t']) {
            let after_ws = after_export.trim_start_matches([' ', '\t']);
            let prefix_len = leading_ws_len + (trimmed_start.len() - after_ws.len());
            return &raw[..prefix_len];
        }
    }
    &raw[..leading_ws_len]
}

fn format_dotenv_value(value: &str) -> String {
    let needs_quotes = value.is_empty()
        || value.starts_with([' ', '\t', '\'', '"'])
        || value.ends_with([' ', '\t'])
        || value.chars().any(|c| {
            matches!(
                c,
                '\n' | '\r' | '\t' | '#' | '"' | '\'' | '\\' | ' ' | '$' | '`'
            )
        });

    if !needs_quotes {
        return value.to_owned();
    }

    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            other => escaped.push(other),
        }
    }
    escaped.push('"');
    escaped
}

fn write_dotenv_secure(path: &Path, content: &str) -> Result<(), ProxyError> {
    use std::io::Write;

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let existed = parent.exists();
    std::fs::create_dir_all(parent).map_err(|err| {
        ProxyError::Config(format!(
            "Failed to create directory `{}`: {err}",
            parent.display()
        ))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if !existed || parent.file_name().is_some_and(|n| n == ".vibe") {
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    #[cfg(not(unix))]
    let _ = existed;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(".env");
    let tmp_path = parent.join(format!(".{file_name}.{}.tmp", uuid::Uuid::new_v4()));

    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(ProxyError::Config(format!(
            "Failed to write temporary .env file `{}`: {err}",
            tmp_path.display()
        )));
    }

    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(ProxyError::Config(format!(
            "Failed to atomically replace .env file `{}`: {err}",
            path.display()
        )));
    }

    Ok(())
}

/// Cursor-based parser splitting `.env` content into `Raw` and `Entry` segments.
fn parse_segments(input: &str) -> Vec<Segment> {
    let bytes = input.as_bytes();
    let mut pos = 0usize;
    let mut segments = Vec::new();

    // Strip leading UTF-8 BOM if present.
    if input.starts_with('\u{feff}') {
        pos = '\u{feff}'.len_utf8();
    }

    while pos < bytes.len() {
        let line_start = pos;

        // Skip leading horizontal whitespace to inspect the line.
        let mut cursor = pos;
        while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
            cursor += 1;
        }

        // Blank line or comment-only line.
        if cursor >= bytes.len() || matches!(bytes[cursor], b'\n' | b'\r' | b'#') {
            let line_end = advance_to_next_line(input, cursor);
            segments.push(Segment::Raw(input[line_start..line_end].to_owned()));
            pos = line_end;
            continue;
        }

        // Optional `export` prefix followed by horizontal whitespace.
        let mut key_start = cursor;
        if let Some(after_export) = input[cursor..].strip_prefix("export") {
            if after_export.starts_with([' ', '\t']) {
                key_start = cursor + "export".len();
                while key_start < bytes.len() && matches!(bytes[key_start], b' ' | b'\t') {
                    key_start += 1;
                }
            }
        }

        // Find `=` on the current line.
        let line_eol = find_line_eol(input, key_start);
        let Some(eq_rel) = input[key_start..line_eol].find('=') else {
            let line_end = advance_to_next_line(input, line_eol);
            segments.push(Segment::Raw(input[line_start..line_end].to_owned()));
            pos = line_end;
            continue;
        };

        let raw_key = input[key_start..key_start + eq_rel].trim();
        let key = unquote_key(raw_key);
        if key.is_empty() || key.contains([' ', '\t', '#']) {
            let line_end = advance_to_next_line(input, line_eol);
            segments.push(Segment::Raw(input[line_start..line_end].to_owned()));
            pos = line_end;
            continue;
        }

        // Parse value starting after `=`.
        let mut val_start = key_start + eq_rel + 1;
        while val_start < line_eol && matches!(bytes[val_start], b' ' | b'\t') {
            val_start += 1;
        }

        if val_start < bytes.len() && bytes[val_start] == b'"' {
            let (value, after_quote) = parse_double_quoted(input, val_start);
            let seg_end = advance_to_next_line(input, after_quote);
            segments.push(Segment::Entry {
                raw: input[line_start..seg_end].to_owned(),
                key: key.to_owned(),
                value,
            });
            pos = seg_end;
        } else if val_start < bytes.len() && bytes[val_start] == b'\'' {
            let (value, after_quote) = parse_single_quoted(input, val_start);
            let seg_end = advance_to_next_line(input, after_quote);
            segments.push(Segment::Entry {
                raw: input[line_start..seg_end].to_owned(),
                key: key.to_owned(),
                value,
            });
            pos = seg_end;
        } else {
            let raw_val = &input[val_start..line_eol];
            let value = parse_unquoted_value(raw_val);
            let seg_end = advance_to_next_line(input, line_eol);
            segments.push(Segment::Entry {
                raw: input[line_start..seg_end].to_owned(),
                key: key.to_owned(),
                value,
            });
            pos = seg_end;
        }
    }

    segments
}

fn unquote_key(raw: &str) -> &str {
    if raw.len() >= 2
        && ((raw.starts_with('"') && raw.ends_with('"'))
            || (raw.starts_with('\'') && raw.ends_with('\'')))
    {
        &raw[1..raw.len() - 1]
    } else {
        raw
    }
}

fn find_line_eol(input: &str, start: usize) -> usize {
    let bytes = input.as_bytes();
    let mut i = start;
    while i < bytes.len() && !matches!(bytes[i], b'\n' | b'\r') {
        i += 1;
    }
    i
}

fn advance_to_next_line(input: &str, from: usize) -> usize {
    let bytes = input.as_bytes();
    let mut i = from;
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'\n' {
        i += 1;
    }
    i
}

fn parse_double_quoted(input: &str, quote_pos: usize) -> (String, usize) {
    let mut out = String::new();
    let mut chars = input[quote_pos + 1..].char_indices();

    while let Some((rel_idx, ch)) = chars.next() {
        match ch {
            '"' => {
                let end_pos = quote_pos + 1 + rel_idx + 1;
                return (out, end_pos);
            }
            '\\' => {
                if let Some((_, esc)) = chars.next() {
                    match esc {
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        '\'' => out.push('\''),
                        other => {
                            out.push('\\');
                            out.push(other);
                        }
                    }
                } else {
                    out.push('\\');
                }
            }
            '\r' => {
                // Normalize CRLF inside multiline double-quoted values to LF, or keep lone CR.
                let next_pos = quote_pos + 1 + rel_idx + 1;
                if input.as_bytes().get(next_pos) != Some(&b'\n') {
                    out.push('\r');
                }
            }
            other => out.push(other),
        }
    }

    (out, input.len())
}

fn parse_single_quoted(input: &str, quote_pos: usize) -> (String, usize) {
    let mut out = String::new();
    let mut chars = input[quote_pos + 1..].char_indices();

    while let Some((rel_idx, ch)) = chars.next() {
        match ch {
            '\'' => {
                let end_pos = quote_pos + 1 + rel_idx + 1;
                return (out, end_pos);
            }
            '\\' => {
                // python-dotenv unescapes `\'` inside single quotes and preserves other backslashes.
                let rest = &input[quote_pos + 1 + rel_idx + 1..];
                if rest.starts_with('\'') {
                    let _ = chars.next();
                    out.push('\'');
                } else {
                    out.push('\\');
                }
            }
            '\r' => {
                let next_pos = quote_pos + 1 + rel_idx + 1;
                if input.as_bytes().get(next_pos) != Some(&b'\n') {
                    out.push('\r');
                }
            }
            other => out.push(other),
        }
    }

    (out, input.len())
}

fn parse_unquoted_value(raw: &str) -> String {
    if raw.starts_with('#') {
        return String::new();
    }

    // Inline `#` comment begins when preceded by whitespace (matching python-dotenv).
    let mut prev_ws = false;
    for (idx, ch) in raw.char_indices() {
        if ch == '#' && prev_ws {
            return raw[..idx].trim_end_matches([' ', '\t']).to_owned();
        }
        prev_ws = matches!(ch, ' ' | '\t');
    }

    raw.trim_end_matches([' ', '\t']).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_basic_export_quotes_escapes_comments_and_crlf() {
        let input = "\u{feff}# leading comment\r\n\
            \r\n\
            PLAIN=hello_world\r\n\
            export EXPORTED = value_with_spaces   # trailing comment\r\n\
            INLINE_HASH=abc#notacomment # real comment\n\
            COMMENT_ONLY=# whole value is comment\n\
            SINGLE='literal \\n # not comment \\''\n\
            DOUBLE=\"line1\\nline2\\r\\t\\\"quoted\\\"\\\\end\" # after quote\n\
            EMPTY=\n";

        let pairs = parse_dotenv(input);
        assert_eq!(
            pairs,
            vec![
                ("PLAIN".to_owned(), "hello_world".to_owned()),
                ("EXPORTED".to_owned(), "value_with_spaces".to_owned()),
                ("INLINE_HASH".to_owned(), "abc#notacomment".to_owned()),
                ("COMMENT_ONLY".to_owned(), String::new()),
                (
                    "SINGLE".to_owned(),
                    "literal \\n # not comment '".to_owned()
                ),
                (
                    "DOUBLE".to_owned(),
                    "line1\nline2\r\t\"quoted\"\\end".to_owned()
                ),
                ("EMPTY".to_owned(), String::new()),
            ]
        );
    }

    #[test]
    fn read_dotenv_var_returns_last_occurrence() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(".env");
        std::fs::write(&path, "FOO=first\nBAR=keep\nFOO=second\n").expect("write");

        assert_eq!(read_dotenv_var(&path, "FOO").as_deref(), Some("second"));
        assert_eq!(read_dotenv_var(&path, "BAR").as_deref(), Some("keep"));
        assert_eq!(read_dotenv_var(&path, "MISSING"), None);
    }

    #[test]
    fn upsert_preserves_comments_other_entries_and_roundtrips_special_chars() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join(".env");

        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(
            &path,
            "# Top comment\nKEEP=1\nexport MISTRAL_API_KEY=old_key\n# Tail comment\n",
        )
        .expect("write");

        let special_value = "sk-abc \"quote\" \\slash\nline2 #hash";
        upsert_dotenv_var(&path, "MISTRAL_API_KEY", special_value).expect("upsert");

        let raw = std::fs::read_to_string(&path).expect("read");
        assert!(raw.contains("# Top comment"));
        assert!(raw.contains("KEEP=1"));
        assert!(raw.contains("# Tail comment"));
        assert!(raw.contains("export MISTRAL_API_KEY="));

        assert_eq!(
            read_dotenv_var(&path, "MISTRAL_API_KEY").as_deref(),
            Some(special_value)
        );
        assert_eq!(read_dotenv_var(&path, "KEEP").as_deref(), Some("1"));

        // Append a brand new key.
        upsert_dotenv_var(&path, "NEW_KEY", "simple123").expect("append");
        assert_eq!(
            read_dotenv_var(&path, "NEW_KEY").as_deref(),
            Some("simple123")
        );
    }

    #[test]
    fn remove_dotenv_var_preserves_rest_and_reports_existence() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(".env");

        // Missing file returns Ok(false).
        assert!(!remove_dotenv_var(&path, "MISTRAL_API_KEY").expect("missing"));

        std::fs::write(
            &path,
            "# header\nMISTRAL_API_KEY=secret1\nOTHER=ok\nexport MISTRAL_API_KEY=\"secret2\"\n",
        )
        .expect("write");

        assert!(remove_dotenv_var(&path, "MISTRAL_API_KEY").expect("remove"));
        assert!(!remove_dotenv_var(&path, "MISTRAL_API_KEY").expect("second remove"));

        let raw = std::fs::read_to_string(&path).expect("read");
        assert!(raw.contains("# header"));
        assert!(raw.contains("OTHER=ok"));
        assert!(!raw.contains("MISTRAL_API_KEY"));
    }

    #[cfg(unix)]
    #[test]
    fn upsert_sets_0600_file_permissions_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(".vibe").join(".env");
        upsert_dotenv_var(&path, "MISTRAL_API_KEY", "sk-test").expect("upsert");

        let file_mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        let dir_mode = std::fs::metadata(path.parent().expect("parent"))
            .expect("dir meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);
        assert_eq!(dir_mode, 0o700);
    }

    #[test]
    fn atomic_dotenv_write_replaces_cleanly_without_leftover_tmp_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(".env");

        upsert_dotenv_var(&path, "MISTRAL_API_KEY", "sk-first-value").expect("first upsert");
        upsert_dotenv_var(&path, "MISTRAL_API_KEY", "sk-second-value").expect("second upsert");
        assert_eq!(
            read_dotenv_var(&path, "MISTRAL_API_KEY").as_deref(),
            Some("sk-second-value")
        );

        let entries: Vec<String> = std::fs::read_dir(dir.path())
            .expect("read_dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec![".env".to_owned()]);
    }
}
