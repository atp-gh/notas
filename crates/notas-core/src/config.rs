//! Configuration, platform directories, and environment overrides.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::fsutil::write_atomic_file;

/// UI language persisted as a locale identifier in the configuration file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Language {
    #[default]
    #[serde(rename = "en-US", alias = "en")]
    English,
    #[serde(rename = "zh-CN")]
    Chinese,
}

impl Language {
    pub const ALL: [Self; 2] = [Self::English, Self::Chinese];

    pub const fn code(self) -> &'static str {
        match self {
            Self::English => "en-US",
            Self::Chinese => "zh-CN",
        }
    }

    pub const fn native_name(self) -> &'static str {
        match self {
            Self::English => "English",
            Self::Chinese => "简体中文",
        }
    }
}

/// Theme preference persisted in the configuration file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePreference {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "system" | "auto" => Some(Self::System),
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            _ => None,
        }
    }
}

/// S3-compatible storage settings. Credentials are stored in plain text in the config file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct S3Config {
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub prefix: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub path_style: bool,
    pub allow_http: bool,
    /// Whether this sync target must use end-to-end encryption.
    #[serde(default)]
    pub encryption_required: bool,
}

impl Default for S3Config {
    fn default() -> Self {
        Self {
            endpoint: String::new(),
            region: "us-east-1".to_string(),
            bucket: String::new(),
            prefix: "notas".to_string(),
            access_key_id: String::new(),
            secret_access_key: String::new(),
            path_style: false,
            allow_http: false,
            encryption_required: false,
        }
    }
}

impl S3Config {
    /// Whether every required field is present for a sync attempt.
    pub fn is_configured(&self) -> bool {
        !self.bucket.trim().is_empty()
            && !self.access_key_id.trim().is_empty()
            && !self.secret_access_key.is_empty()
    }

    /// Region used for signing, defaulting to the conventional S3 region when omitted.
    pub(crate) fn normalized_region(&self) -> &str {
        let region = self.region.trim();
        if region.is_empty() {
            "us-east-1"
        } else {
            region
        }
    }

    /// Prefix without surrounding slashes, or an empty string for the bucket root.
    pub fn normalized_prefix(&self) -> String {
        self.prefix.trim().trim_matches('/').to_string()
    }

    /// Endpoint trimmed, or `None` when empty (AWS default endpoint).
    pub fn normalized_endpoint(&self) -> Option<&str> {
        let endpoint = self.endpoint.trim();
        if endpoint.is_empty() {
            None
        } else {
            Some(endpoint)
        }
    }
}

/// Application configuration stored in the platform's configuration directory:
/// `$XDG_CONFIG_HOME/notas/config.toml` on Linux and `%APPDATA%\notas\config.toml` on Windows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub vault: Option<PathBuf>,
    pub theme: ThemePreference,
    pub language: Language,
    pub s3: S3Config,
    /// Whether configured S3 sync is turned on.
    #[serde(default = "default_true")]
    pub sync_enabled: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            vault: None,
            theme: ThemePreference::default(),
            language: Language::default(),
            s3: S3Config::default(),
            sync_enabled: true,
        }
    }
}

impl Config {
    /// Whether S3 credentials are complete and sync is turned on.
    pub fn sync_active(&self) -> bool {
        self.sync_enabled && self.s3.is_configured()
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("invalid value for {name}: {value:?}")]
    InvalidEnv { name: &'static str, value: String },
}

/// Resolved per-user directories for Notas: XDG directories on Linux and AppData directories on
/// Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
}

impl AppPaths {
    /// Discover standard XDG paths. Relative XDG variables are ignored per the XDG spec.
    #[cfg(not(windows))]
    pub fn discover() -> Result<Self> {
        let config_dir = xdg_app_dir("XDG_CONFIG_HOME", ".config")?;
        let data_dir = xdg_app_dir("XDG_DATA_HOME", ".local/share")?;
        Ok(Self {
            config_dir,
            data_dir,
        })
    }

    /// Discover `%APPDATA%\notas` for configuration and `%LOCALAPPDATA%\notas` for data.
    ///
    /// The search index and sync state are machine-local, so they stay out of the roaming part
    /// of the profile.
    #[cfg(windows)]
    pub fn discover() -> Result<Self> {
        let config_dir = dirs::config_dir()
            .context("the Roaming AppData folder is unavailable")?
            .join("notas");
        let data_dir = dirs::data_local_dir()
            .context("the Local AppData folder is unavailable")?
            .join("notas");
        Ok(Self {
            config_dir,
            data_dir,
        })
    }

    pub fn new(config_dir: impl Into<PathBuf>, data_dir: impl Into<PathBuf>) -> Self {
        Self {
            config_dir: config_dir.into(),
            data_dir: data_dir.into(),
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    pub fn device_id_file(&self) -> PathBuf {
        self.data_dir.join("device_id")
    }

    /// Per-vault data directory keyed by the canonical vault path.
    pub fn vault_data_dir(&self, vault_root: &Path) -> PathBuf {
        self.data_dir.join("vaults").join(vault_key(vault_root))
    }

    pub fn vault_index_path(&self, vault_root: &Path) -> PathBuf {
        self.vault_data_dir(vault_root).join("index.sqlite")
    }

    pub fn vault_sync_state_path(&self, vault_root: &Path) -> PathBuf {
        self.vault_data_dir(vault_root).join("sync_state.json")
    }

    pub fn vault_keystore_path(&self, vault_root: &Path) -> PathBuf {
        self.vault_data_dir(vault_root).join("keystore.json")
    }

    pub fn vault_ui_state_path(&self, vault_root: &Path) -> PathBuf {
        self.vault_data_dir(vault_root).join("ui_state.json")
    }
}

#[cfg(not(windows))]
fn xdg_app_dir(variable: &str, home_fallback: &str) -> Result<PathBuf> {
    if let Some(value) = env::var_os(variable) {
        let path = PathBuf::from(value);
        if path.is_absolute() {
            return Ok(path.join("notas"));
        }
    }
    let home = env::var_os("HOME")
        .context("HOME is not set and no absolute XDG directory is configured")?;
    Ok(PathBuf::from(home).join(home_fallback).join("notas"))
}

/// Stable key for a vault path, used to name per-vault data directories.
pub fn vault_key(vault_root: &Path) -> String {
    let resolved = fs::canonicalize(vault_root).unwrap_or_else(|_| {
        std::path::absolute(vault_root).unwrap_or_else(|_| vault_root.to_path_buf())
    });
    blake3::hash(resolved.to_string_lossy().as_bytes())
        .to_hex()
        .to_string()
}

/// Load the configuration, returning defaults when the file does not exist yet.
pub fn load_config(paths: &AppPaths) -> Result<Config> {
    let path = paths.config_file();
    match fs::read_to_string(&path) {
        Ok(contents) => {
            let config = toml::from_str(&contents)
                .with_context(|| format!("failed to parse {}", path.display()))?;
            Ok(config)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
    }
}

/// Save the configuration atomically with `0600` permissions on Unix.
pub fn save_config(paths: &AppPaths, config: &Config) -> Result<()> {
    let serialized = toml::to_string_pretty(config).context("failed to serialize configuration")?;
    fs::create_dir_all(&paths.config_dir)
        .with_context(|| format!("failed to create {}", paths.config_dir.display()))?;
    let target = paths.config_file();
    write_atomic_file(&target, serialized.as_bytes(), Some(0o600))
        .with_context(|| format!("failed to write {}", target.display()))?;
    Ok(())
}

/// Load the configuration and apply `NOTAS_*` environment overrides.
pub fn effective_config(paths: &AppPaths) -> Result<Config> {
    let mut config = load_config(paths)?;
    apply_env_overrides(&mut config)?;
    Ok(config)
}

/// Apply `NOTAS_*` environment overrides from the current process environment.
pub fn apply_env_overrides(config: &mut Config) -> Result<()> {
    apply_env_overrides_with(config, |name| env::var(name).ok())
}

/// Apply overrides through an injectable lookup function (used by tests).
pub fn apply_env_overrides_with(
    config: &mut Config,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<()> {
    if let Some(vault) = lookup("NOTAS_VAULT") {
        config.vault = if vault.trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(vault))
        };
    }
    if let Some(value) = lookup("NOTAS_S3_ENDPOINT") {
        config.s3.endpoint = value;
    }
    if let Some(value) = lookup("NOTAS_S3_REGION") {
        config.s3.region = value;
    }
    if let Some(value) = lookup("NOTAS_S3_BUCKET") {
        config.s3.bucket = value;
    }
    if let Some(value) = lookup("NOTAS_S3_PREFIX") {
        config.s3.prefix = value;
    }
    if let Some(value) = lookup("NOTAS_S3_ACCESS_KEY_ID") {
        config.s3.access_key_id = value;
    }
    if let Some(value) = lookup("NOTAS_S3_SECRET_ACCESS_KEY") {
        config.s3.secret_access_key = value;
    }
    if let Some(value) = lookup("NOTAS_S3_PATH_STYLE") {
        config.s3.path_style = parse_bool("NOTAS_S3_PATH_STYLE", &value)?;
    }
    if let Some(value) = lookup("NOTAS_S3_ALLOW_HTTP") {
        config.s3.allow_http = parse_bool("NOTAS_S3_ALLOW_HTTP", &value)?;
    }
    if let Some(value) = lookup("NOTAS_SYNC_ENABLED") {
        config.sync_enabled = parse_bool("NOTAS_SYNC_ENABLED", &value)?;
    }
    Ok(())
}

fn parse_bool(name: &'static str, value: &str) -> Result<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(ConfigError::InvalidEnv {
            name,
            value: value.to_string(),
        }
        .into()),
    }
}

/// Load the persistent device identifier, generating a UUIDv7 on first use.
pub fn load_or_create_device_id(paths: &AppPaths) -> Result<String> {
    let path = paths.device_id_file();
    if let Ok(existing) = fs::read_to_string(&path) {
        let trimmed = existing.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    let id = Uuid::now_v7().to_string();
    fs::create_dir_all(&paths.data_dir)
        .with_context(|| format!("failed to create {}", paths.data_dir.display()))?;
    write_atomic_file(&path, id.as_bytes(), Some(0o600))
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(id)
}

/// Short, filename-safe device label derived from a device identifier.
///
/// Hashed rather than truncated: UUIDv7 values created close together share their leading
/// timestamp bits, while conflict copy names need a stable, low-collision suffix.
pub fn device_short_id(device_id: &str) -> String {
    if device_id.trim().is_empty() {
        return "device".to_string();
    }
    blake3::hash(device_id.as_bytes()).to_hex()[..8].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn config_defaults_and_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let paths = AppPaths::new(dir.path().join("config"), dir.path().join("data"));
        let config = load_config(&paths).unwrap();
        assert_eq!(config.theme, ThemePreference::System);
        assert_eq!(config.language, Language::English);
        assert_eq!(config.s3.region, "us-east-1");
        assert_eq!(config.s3.prefix, "notas");
        assert!(!config.s3.encryption_required);
        assert_eq!(config.vault, None);
        assert!(config.sync_enabled);

        let mut updated = config.clone();
        updated.vault = Some(PathBuf::from("/tmp/Notes"));
        updated.theme = ThemePreference::Dark;
        updated.language = Language::Chinese;
        updated.s3.bucket = "notes-bucket".into();
        updated.s3.endpoint = "http://localhost:9000".into();
        updated.s3.path_style = true;
        updated.s3.encryption_required = true;
        updated.sync_enabled = false;
        save_config(&paths, &updated).unwrap();
        assert_eq!(load_config(&paths).unwrap(), updated);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(paths.config_file())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn discovered_paths_are_absolute_application_directories() {
        let paths = AppPaths::discover().unwrap();
        assert!(paths.config_dir.is_absolute());
        assert!(paths.config_dir.ends_with("notas"));
        assert!(paths.data_dir.is_absolute());
        assert!(paths.data_dir.ends_with("notas"));
    }

    #[test]
    fn language_uses_locale_codes_and_reads_legacy_english() {
        let english = toml::to_string(&Config::default()).unwrap();
        assert!(english.contains("language = \"en-US\""));

        let chinese = toml::to_string(&Config {
            language: Language::Chinese,
            ..Default::default()
        })
        .unwrap();
        assert!(chinese.contains("language = \"zh-CN\""));

        let legacy: Config = toml::from_str("language = \"en\"").unwrap();
        assert_eq!(legacy.language, Language::English);
    }

    #[test]
    fn encryption_requirement_is_backward_compatible_and_serialized() {
        let legacy: Config = toml::from_str("[s3]\nbucket = \"notes\"\n").unwrap();
        assert!(!legacy.s3.encryption_required);

        let dir = tempfile::tempdir().unwrap();
        let paths = AppPaths::new(dir.path().join("config"), dir.path().join("data"));
        let mut protected = legacy;
        protected.s3.encryption_required = true;
        save_config(&paths, &protected).unwrap();

        let serialized = fs::read_to_string(paths.config_file()).unwrap();
        assert!(serialized.contains("encryption_required = true"));
        assert!(load_config(&paths).unwrap().s3.encryption_required);
    }

    #[test]
    fn sync_enabled_defaults_on_for_legacy_configs() {
        let legacy: Config = toml::from_str("[s3]\nbucket = \"notes\"\n").unwrap();
        assert!(legacy.sync_enabled);
        assert!(!legacy.sync_active());
        let mut legacy_s3 = legacy.clone();
        legacy_s3.s3.access_key_id = "key".into();
        legacy_s3.s3.secret_access_key = "secret".into();
        assert!(legacy_s3.sync_active());
    }

    #[test]
    fn env_overrides_apply_and_validate_booleans() {
        let mut config = Config::default();
        let env: HashMap<&str, &str> = HashMap::from([
            ("NOTAS_VAULT", "/tmp/Notes"),
            ("NOTAS_S3_BUCKET", "bucket"),
            ("NOTAS_S3_ACCESS_KEY_ID", "key"),
            ("NOTAS_S3_SECRET_ACCESS_KEY", "secret"),
            ("NOTAS_S3_PATH_STYLE", "yes"),
            ("NOTAS_S3_ALLOW_HTTP", "0"),
            ("NOTAS_S3_PREFIX", "/custom/prefix/"),
            ("NOTAS_SYNC_ENABLED", "off"),
        ]);
        apply_env_overrides_with(&mut config, |name| env.get(name).map(|v| v.to_string())).unwrap();
        assert_eq!(config.vault.as_deref(), Some(Path::new("/tmp/Notes")));
        assert_eq!(config.s3.bucket, "bucket");
        assert!(config.s3.path_style);
        assert!(!config.s3.allow_http);
        assert_eq!(config.s3.normalized_prefix(), "custom/prefix");
        assert!(config.s3.is_configured());
        assert!(!config.sync_enabled);
        assert!(!config.sync_active());

        let invalid: HashMap<&str, &str> = HashMap::from([
            ("NOTAS_S3_ALLOW_HTTP", "maybe"),
            ("NOTAS_SYNC_ENABLED", "maybe"),
        ]);
        let error = apply_env_overrides_with(&mut Config::default(), |name| {
            invalid.get(name).map(|v| v.to_string())
        })
        .unwrap_err();
        assert!(error.to_string().contains("NOTAS_S3_ALLOW_HTTP"));

        let invalid_enabled: HashMap<&str, &str> = HashMap::from([("NOTAS_SYNC_ENABLED", "maybe")]);
        let error = apply_env_overrides_with(&mut Config::default(), |name| {
            invalid_enabled.get(name).map(|v| v.to_string())
        })
        .unwrap_err();
        assert!(error.to_string().contains("NOTAS_SYNC_ENABLED"));
    }

    #[test]
    fn s3_requires_credentials_and_bucket_but_not_region() {
        let mut s3 = S3Config::default();
        assert!(!s3.is_configured());
        s3.bucket = "b".into();
        s3.access_key_id = "k".into();
        assert!(!s3.is_configured());
        s3.secret_access_key = "s".into();
        assert!(s3.is_configured());

        s3.region.clear();
        assert!(s3.is_configured());
        assert_eq!(s3.normalized_region(), "us-east-1");
    }

    const DEVICE_A_FOR_TEST: &str = "0198a000-0000-7000-8000-00000000000a";
    const DEVICE_B_FOR_TEST: &str = "0198a000-0000-7000-8000-00000000000b";

    #[test]
    fn device_id_is_persisted_and_short_id_is_stable() {
        let dir = tempfile::tempdir().unwrap();
        let paths = AppPaths::new(dir.path().join("config"), dir.path().join("data"));
        let first = load_or_create_device_id(&paths).unwrap();
        let second = load_or_create_device_id(&paths).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.len(), 36);
        let short = device_short_id(&first);
        assert_eq!(short.len(), 8);
        assert!(short.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_ne!(
            device_short_id(DEVICE_A_FOR_TEST),
            device_short_id(DEVICE_B_FOR_TEST)
        );
        assert_eq!(device_short_id("  "), "device");
    }
}
