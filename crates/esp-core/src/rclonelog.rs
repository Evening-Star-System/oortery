//! rclone's own log for the engine daemon: where it lives, which of rclone's log flags apply to the
//! installed version, and a redacted tail for the shareable diagnostics.
//!
//! rclone writes and rotates the file itself (`--log-file`, and since v1.71.0
//! `--log-file-max-size` / `--log-file-max-backups`). Oortery only chooses the place and reads the end.

use std::path::{Path, PathBuf};

/// rclone gained its own log rotation flags in v1.71.0 (changelog, 2025-08-22: "log: Add log rotation
/// options when using --log-file").
const ROTATION_SINCE: (u32, u32, u32) = (1, 71, 0);
/// Rotate at this size, keeping this many old files.
const MAX_SIZE: &str = "10M";
const MAX_BACKUPS: &str = "3";
/// Without rotation support the file is truncated at start once it passes this size.
const MAX_BYTES_NO_ROTATION: u64 = 10 * 1024 * 1024;

/// `$XDG_STATE_HOME/oortery/logs` (or `~/.local/state/oortery/logs`): the XDG home for logs.
pub fn log_dir() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        Some(v) => PathBuf::from(v),
        None => PathBuf::from(std::env::var_os("HOME")?).join(".local/state"),
    };
    Some(base.join("oortery").join("logs"))
}

/// Parse the first line of `rclone version`, e.g. "rclone v1.76.0", "rclone v1.71.0-beta.1234.abcd",
/// "rclone v1.72.0-DEV". Returns (major, minor, patch).
pub fn parse_version(first_line: &str) -> Option<(u32, u32, u32)> {
    let word = first_line
        .split_whitespace()
        .find(|w| w.starts_with('v') && w[1..].starts_with(|c: char| c.is_ascii_digit()))?;
    let core = word[1..].split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u32>().ok());
    Some((
        parts.next()??,
        parts.next()??,
        parts.next().flatten().unwrap_or(0),
    ))
}

/// The installed rclone's version, asked once per process (`rclone version`).
pub fn installed_version() -> Option<(u32, u32, u32)> {
    static V: std::sync::OnceLock<Option<(u32, u32, u32)>> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        let out = std::process::Command::new("rclone")
            .arg("version")
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        parse_version(text.lines().next()?)
    })
}

/// The log level: INFO by default (it records each upload and "Copied (replaced existing)", the
/// evidence a re-upload diagnosis needs). `ESP_RCLONE_LOG_LEVEL` may choose NOTICE or INFO only; DEBUG
/// is refused because it logs every rc call's parameters.
pub fn level() -> &'static str {
    match std::env::var("ESP_RCLONE_LOG_LEVEL").ok().as_deref() {
        Some("NOTICE") => "NOTICE",
        _ => "INFO",
    }
}

/// rclone flags for logging into `dir`, for an rclone of `version` (unknown version: no rotation).
pub fn log_args(dir: &Path, version: Option<(u32, u32, u32)>) -> Vec<String> {
    let file = dir.join("rclone.log");
    let mut args = vec![
        "--log-file".to_string(),
        file.display().to_string(),
        "--log-level".to_string(),
        level().to_string(),
    ];
    if version.is_some_and(|v| v >= ROTATION_SINCE) {
        args.extend([
            "--log-file-max-size".to_string(),
            MAX_SIZE.to_string(),
            "--log-file-max-backups".to_string(),
            MAX_BACKUPS.to_string(),
        ]);
    }
    args
}

/// Prepare `dir` for a new daemon start: create it, keep the previous stderr capture as
/// `rclone.stderr.1` (so a crash trace survives the respawn), and, when rclone cannot rotate, truncate an
/// oversized log. Returns the path the new stderr capture should go to.
pub fn prepare(dir: &Path, version: Option<(u32, u32, u32)>) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let stderr = dir.join("rclone.stderr");
    if stderr.exists() {
        let _ = std::fs::rename(&stderr, dir.join("rclone.stderr.1"));
    }
    if !version.is_some_and(|v| v >= ROTATION_SINCE) {
        let log = dir.join("rclone.log");
        if std::fs::metadata(&log).is_ok_and(|m| m.len() > MAX_BYTES_NO_ROTATION) {
            let _ = std::fs::write(&log, b"");
        }
    }
    Ok(stderr)
}

/// The first few lines of a stderr capture, for a start-failure message.
pub fn stderr_head(path: &Path, lines: usize) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .take(lines)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Keys whose values are secrets, in rclone's `k=v` and Go `k:v` forms.
const SECRET_KEYS: &[&str] = &[
    "pass",
    "password",
    "token",
    "secret",
    "client_secret",
    "key",
    "access_token",
    "refresh_token",
    "authorization",
    "x-amz-signature",
];

/// Remove secrets from one log line: URL query strings, and the value after any secret key written as
/// `key=value`, `key:value` or `key: value`. Conservative by design: it may hide harmless text, never
/// the reverse.
pub fn redact(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while !rest.is_empty() {
        // URL query strings: keep the path, hide everything after '?' up to whitespace or a quote.
        if let Some(stripped) = rest.strip_prefix('?') {
            if out.ends_with(|c: char| c.is_ascii_alphanumeric() || c == '/' || c == '.') {
                out.push_str("?[redacted]");
                let end = stripped
                    .find(|c: char| c.is_whitespace() || c == '"' || c == '\'')
                    .unwrap_or(stripped.len());
                rest = &stripped[end..];
                continue;
            }
        }
        let lower = rest.to_ascii_lowercase();
        let boundary = !matches!(out.chars().last(),
            Some(c) if c.is_ascii_alphanumeric() || c == '_' || c == '-');
        let hit = boundary.then(|| {
            SECRET_KEYS.iter().find_map(|k| {
                let after = lower.strip_prefix(k)?;
                let sep = after.chars().next()?;
                (sep == '=' || sep == ':').then_some(k.len() + 1)
            })
        });
        if let Some(Some(n)) = hit {
            out.push_str(&rest[..n]);
            let mut value = &rest[n..];
            let lead = value.len() - value.trim_start_matches(' ').len();
            out.push_str(&value[..lead]);
            value = &value[lead..];
            // "Authorization: Bearer abc": hide the scheme's token too.
            let end = if let Some(q) = value.strip_prefix('"') {
                // A quoted value: hide everything up to the closing quote.
                1 + q.find('"').map_or(q.len(), |i| i + 1)
            } else if value.to_ascii_lowercase().starts_with("bearer ")
                || value.to_ascii_lowercase().starts_with("basic ")
            {
                let skip = value.find(' ').unwrap_or(0) + 1;
                skip + value[skip..]
                    .find(|c: char| c.is_whitespace() || c == ']' || c == '"')
                    .unwrap_or(value.len() - skip)
            } else {
                value
                    .find(|c: char| c.is_whitespace() || c == ']' || c == '"' || c == '&')
                    .unwrap_or(value.len())
            };
            out.push_str("[redacted]");
            rest = &value[end..];
            continue;
        }
        let c = rest.chars().next().unwrap();
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// The last `n` lines of rclone's log in `dir`, redacted, or None when there is no log yet.
pub fn tail(dir: &Path, n: usize) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("rclone.log")).ok()?;
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    Some(
        lines[start..]
            .iter()
            .map(|l| redact(l))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// The diagnostics section: a heading and the redacted tail, or a plain note when there is no log.
pub fn diagnostics_section() -> String {
    let body = log_dir()
        .and_then(|d| tail(&d, 200))
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| "No rclone log yet".to_string());
    format!("--- rclone log (last 200 lines, secrets removed) ---\n{body}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_release_beta_and_dev_versions() {
        assert_eq!(parse_version("rclone v1.76.0"), Some((1, 76, 0)));
        assert_eq!(parse_version("rclone v1.70.3"), Some((1, 70, 3)));
        assert_eq!(
            parse_version("rclone v1.71.0-beta.1234.abcdef"),
            Some((1, 71, 0))
        );
        assert_eq!(parse_version("rclone v1.72.0-DEV"), Some((1, 72, 0)));
        assert_eq!(parse_version("nonsense"), None);
    }

    #[test]
    fn rotation_flags_only_from_1_71() {
        let d = Path::new("/x");
        let new = log_args(d, Some((1, 71, 0))).join(" ");
        assert!(new.contains("--log-file-max-size 10M"));
        assert!(new.contains("--log-file-max-backups 3"));
        assert!(new.contains("--log-level INFO"));
        let old = log_args(d, Some((1, 70, 3))).join(" ");
        assert!(old.contains("--log-file /x/rclone.log"));
        assert!(!old.contains("max-size"));
        assert!(!log_args(d, None).join(" ").contains("max-size"));
    }

    #[test]
    fn redacts_secrets_in_both_forms() {
        let cases = [
            (
                "rc: with parameters map[name:x pass:hunter2 type:s3]",
                "hunter2",
            ),
            ("client_secret:abc123]", "abc123"),
            ("token=eyJhbGci.payload&x=1", "eyJhbGci"),
            (
                "GET https://h.example/o?sig=SIGVAL&X-Amz-Signature=deadbeef done",
                "SIGVAL",
            ),
            (
                "GET https://h.example/o?X-Amz-Signature=deadbeef done",
                "deadbeef",
            ),
            ("Authorization: Bearer FAKEVALUE x", "FAKEVALUE"),
            ("refresh_token: \"rt-value\"", "rt-value"),
        ];
        for (line, secret) in cases {
            let r = redact(line);
            assert!(!r.contains(secret), "{line} -> {r}");
            assert!(r.contains("[redacted]"), "{line} -> {r}");
        }
        // Ordinary text stays readable.
        let plain = "INFO  : movie.bin: Copied (replaced existing)";
        assert_eq!(redact(plain), plain);
        assert_eq!(redact("monkey:business"), "monkey:business");
    }

    #[test]
    fn prepare_keeps_previous_stderr_and_tail_redacts() {
        let dir = std::env::temp_dir().join(format!("oortery-rlog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = prepare(&dir, Some((1, 76, 0))).unwrap();
        std::fs::write(&first, "panic: boom\n").unwrap();
        let second = prepare(&dir, Some((1, 76, 0))).unwrap();
        assert_eq!(first, second);
        assert_eq!(
            std::fs::read_to_string(dir.join("rclone.stderr.1")).unwrap(),
            "panic: boom\n"
        );
        assert!(tail(&dir, 10).is_none());
        std::fs::write(dir.join("rclone.log"), "a\nb token=xyz\nc\n").unwrap();
        let t = tail(&dir, 2).unwrap();
        assert_eq!(t, "b token=[redacted]\nc");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
