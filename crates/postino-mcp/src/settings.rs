//! Access to Postino's user settings (`<OS config dir>/postino/settings.toml`).
//!
//! Reads the same file and follows the same defaults, clamping, and field-by-field fallback rules
//! as `postino-app` (`state::settings`) and `postino-cli` (`context`), without depending on
//! `postino-app`.

use std::fs;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use postino_http::{InvalidCertificates, SendOptions};
use postino_script::{DEFAULT_SCRIPT_TIMEOUT_SECS, SCRIPT_TIMEOUT_SECS_RANGE, ScriptRuntime};

/// Folder name inside the OS config directory, matching `postino_cli::IDENTITY.slug`.
const CONFIG_SLUG: &str = "postino";

/// File name inside `<OS config dir>/postino/`.
const SETTINGS_FILE: &str = "settings.toml";

/// Default maximum HTTP response size in MB (1 MB = 1,000,000 bytes, matching `postino-app`).
pub const DEFAULT_MAX_RESPONSE_MB: u32 = 20;

/// Valid range for `max_response_mb`, matching `postino-app`.
pub const MAX_RESPONSE_MB_RANGE: RangeInclusive<u32> = 1..=1000;

/// The subset of Postino's user settings relevant to MCP request execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserSettings {
    /// Configured JavaScript runtime (`quickjs` or `bun`).
    pub script_runtime: ScriptRuntime,
    /// Per-script execution timeout, in seconds, clamped to [`SCRIPT_TIMEOUT_SECS_RANGE`].
    pub script_timeout_secs: u64,
    /// Maximum HTTP response body size in MB (1 MB = 1,000,000 bytes), clamped to
    /// [`MAX_RESPONSE_MB_RANGE`].
    pub max_response_mb: u32,
    /// How invalid TLS certificates are handled (`warn`, `reject`, `accept`).
    pub invalid_certificates: InvalidCertificates,
    /// Whether to trust the OS certificate store instead of bundled Mozilla roots.
    pub system_certificates: bool,
}

impl Default for UserSettings {
    fn default() -> Self {
        Self {
            script_runtime: ScriptRuntime::default(),
            script_timeout_secs: DEFAULT_SCRIPT_TIMEOUT_SECS,
            max_response_mb: DEFAULT_MAX_RESPONSE_MB,
            invalid_certificates: InvalidCertificates::SendWithWarning,
            system_certificates: true,
        }
    }
}

impl UserSettings {
    /// [`Self::max_response_mb`] converted to bytes (matching `postino-app`'s `1_000_000` bytes
    /// per MB convention).
    #[must_use]
    pub fn max_response_bytes(&self) -> u64 {
        u64::from(self.max_response_mb) * 1_000_000
    }

    /// Builds [`SendOptions`] initialized from these user settings.
    #[must_use]
    pub fn send_options(&self) -> SendOptions {
        SendOptions {
            max_response_size: self.max_response_bytes(),
            invalid_certificates: self.invalid_certificates,
            system_certificates: self.system_certificates,
            ..SendOptions::default()
        }
    }
}

/// Returns Postino's OS configuration directory (`<OS config dir>/postino`), matching
/// `telaio_app::paths::config_dir(&postino_cli::IDENTITY)` without pulling in `telaio-app` / GPUI.
fn config_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|base| base.join(CONFIG_SLUG))
}

/// Returns the path to Postino's `settings.toml`, or `None` when the OS config directory is
/// unavailable.
pub fn settings_path() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join(SETTINGS_FILE))
}

/// Loads user settings from `<OS config dir>/postino/settings.toml`, falling back to
/// [`UserSettings::default`] when the file is missing or unreadable.
pub fn load_user_settings() -> UserSettings {
    match config_dir() {
        Some(base) => read_user_settings(&base),
        None => UserSettings::default(),
    }
}

/// Reads and parses `<base>/settings.toml`, falling back field-by-field to defaults.
pub fn read_user_settings(base: &Path) -> UserSettings {
    let Ok(content) = fs::read_to_string(base.join(SETTINGS_FILE)) else {
        return UserSettings::default();
    };
    parse_user_settings(&content)
}

/// Parses `settings.toml` content into [`UserSettings`], falling back field-by-field on missing,
/// invalid, or out-of-range values.
pub fn parse_user_settings(content: &str) -> UserSettings {
    let defaults = UserSettings::default();
    let Ok(value) = content.parse::<toml::Value>() else {
        return defaults;
    };
    let table = value.as_table();

    let script_runtime = table
        .and_then(|t| t.get("script_runtime"))
        .and_then(toml::Value::as_str)
        .and_then(ScriptRuntime::parse)
        .unwrap_or(defaults.script_runtime);

    let script_timeout_secs = table
        .and_then(|t| t.get("script_timeout_secs"))
        .and_then(toml::Value::as_integer)
        .and_then(|secs| u64::try_from(secs).ok())
        .map(|secs| {
            secs.clamp(
                *SCRIPT_TIMEOUT_SECS_RANGE.start(),
                *SCRIPT_TIMEOUT_SECS_RANGE.end(),
            )
        })
        .unwrap_or(defaults.script_timeout_secs);

    let max_response_mb = table
        .and_then(|t| t.get("max_response_mb"))
        .and_then(toml::Value::as_integer)
        .and_then(|mb| u32::try_from(mb).ok())
        .map(|mb| mb.clamp(*MAX_RESPONSE_MB_RANGE.start(), *MAX_RESPONSE_MB_RANGE.end()))
        .unwrap_or(defaults.max_response_mb);

    let invalid_certificates = table
        .and_then(|t| t.get("invalid_tls_certificates"))
        .and_then(toml::Value::as_str)
        .and_then(parse_invalid_tls)
        .unwrap_or(defaults.invalid_certificates);

    let system_certificates = table
        .and_then(|t| t.get("system_tls_certificates"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(defaults.system_certificates);

    UserSettings {
        script_runtime,
        script_timeout_secs,
        max_response_mb,
        invalid_certificates,
        system_certificates,
    }
}

fn parse_invalid_tls(text: &str) -> Option<InvalidCertificates> {
    match text.to_ascii_lowercase().as_str() {
        "warn" => Some(InvalidCertificates::SendWithWarning),
        "reject" => Some(InvalidCertificates::Reject),
        "accept" => Some(InvalidCertificates::Accept),
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn defaults_match_postino_app() {
        let settings = UserSettings::default();
        assert_eq!(settings.script_runtime, ScriptRuntime::QuickJs);
        assert_eq!(settings.script_timeout_secs, 5);
        assert_eq!(settings.max_response_mb, 20);
        assert_eq!(settings.max_response_bytes(), 20_000_000);
        assert_eq!(
            settings.invalid_certificates,
            InvalidCertificates::SendWithWarning
        );
        assert!(settings.system_certificates);
    }

    #[test]
    fn parses_all_fields_from_toml() {
        let settings = parse_user_settings(
            r#"
            script_runtime = "bun"
            script_timeout_secs = 25
            max_response_mb = 50
            invalid_tls_certificates = "reject"
            system_tls_certificates = false
            "#,
        );
        assert_eq!(settings.script_runtime, ScriptRuntime::Bun);
        assert_eq!(settings.script_timeout_secs, 25);
        assert_eq!(settings.max_response_mb, 50);
        assert_eq!(settings.invalid_certificates, InvalidCertificates::Reject);
        assert!(!settings.system_certificates);

        let options = settings.send_options();
        assert_eq!(options.max_response_size, 50_000_000);
        assert_eq!(options.invalid_certificates, InvalidCertificates::Reject);
        assert!(!options.system_certificates);
    }

    #[test]
    fn clamps_and_falls_back_field_by_field() {
        let settings = parse_user_settings(
            r#"
            script_runtime = "unknown"
            script_timeout_secs = 999
            max_response_mb = 0
            invalid_tls_certificates = "bogus"
            system_tls_certificates = "not-a-bool"
            "#,
        );
        assert_eq!(settings.script_runtime, ScriptRuntime::QuickJs);
        assert_eq!(settings.script_timeout_secs, 120);
        assert_eq!(settings.max_response_mb, 1);
        assert_eq!(
            settings.invalid_certificates,
            InvalidCertificates::SendWithWarning
        );
        assert!(settings.system_certificates);
    }

    #[test]
    fn missing_or_malformed_file_returns_defaults() {
        let dir = tempfile::tempdir().expect("temp dir");
        assert_eq!(read_user_settings(dir.path()), UserSettings::default());

        fs::write(dir.path().join(SETTINGS_FILE), "not = [valid toml").expect("write");
        assert_eq!(read_user_settings(dir.path()), UserSettings::default());
    }
}
