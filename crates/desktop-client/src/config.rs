//! Persistent user settings and Trust-On-First-Use (TOFU) TLS fingerprint storage.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use shared_protocol::{TargetResolution, normalize_fingerprint};
use thiserror::Error;

/// Errors returned while loading or saving [`AppConfig`].
#[derive(Debug, Error)]
pub enum ConfigError {
    /// Failed reading, creating directories, or writing a config file on disk.
    #[error("Config I/O error at '{}': {source}", path.display())]
    Io {
        /// File or directory path involved in the failed I/O operation.
        path: PathBuf,
        /// Underlying OS I/O error.
        #[source]
        source: std::io::Error,
    },
    /// Failed parsing JSON contents from a config file.
    #[error("Failed parsing config '{}': {source}", path.display())]
    Parse {
        /// Path of the malformed config file.
        path: PathBuf,
        /// Underlying JSON parser error.
        #[source]
        source: serde_json::Error,
    },
    /// Failed serializing [`AppConfig`] to JSON.
    #[error("Failed serializing config: {0}")]
    Serialize(#[from] serde_json::Error),
}

fn default_server_addr() -> String {
    "127.0.0.1:4433".to_string()
}

fn default_nickname() -> String {
    "Player".to_string()
}

fn default_fps() -> u8 {
    60
}

fn default_true() -> bool {
    true
}

/// Persistent user configuration and TOFU certificate pins.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppConfig {
    /// Last connected SFU server address (`host:port`).
    #[serde(default = "default_server_addr")]
    pub server_addr: String,
    /// Preferred participant display name.
    #[serde(default = "default_nickname")]
    pub nickname: String,
    /// Optional shared server access token (`SFU_AUTH_TOKEN`).
    #[serde(default)]
    pub auth_token: Option<String>,
    /// Map of normalized `host:port` keys to trusted uppercase hex SHA-256 fingerprints.
    #[serde(default)]
    pub trusted_fingerprints: HashMap<String, String>,
    /// Preferred broadcast resolution preset.
    #[serde(default)]
    pub resolution: TargetResolution,
    /// Preferred broadcast frame-rate preset (`5`, `15`, `30`, `60`).
    #[serde(default = "default_fps")]
    pub fps: u8,
    /// Whether the dark UI theme is active.
    #[serde(default = "default_true")]
    pub dark_mode: bool,
    /// Explicitly chosen UI locale tag (or `None` to follow OS locale).
    #[serde(default)]
    pub locale: Option<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            server_addr: default_server_addr(),
            nickname: default_nickname(),
            auth_token: None,
            trusted_fingerprints: HashMap::new(),
            resolution: TargetResolution::R1080p,
            fps: default_fps(),
            dark_mode: true,
            locale: None,
        }
    }
}

impl AppConfig {
    /// Returns the OS-appropriate config file path.
    #[must_use]
    pub fn default_path() -> PathBuf {
        if let Some(dirs) = ProjectDirs::from("com", "ScreenShare", "ScreenShare") {
            return dirs.config_dir().join("config.json");
        }
        PathBuf::from(".screen-share.json")
    }

    /// Returns the previous pre-rebrand config path for transparent settings migration.
    #[must_use]
    pub fn legacy_path() -> PathBuf {
        if let Some(dirs) = ProjectDirs::from("com", "ScreenSharing", "desktop-client") {
            return dirs.config_dir().join("config.json");
        }
        PathBuf::from(".screenshare-client.json")
    }

    /// Loads config from `primary`, migrating from `legacy` if `primary` does not yet exist.
    #[must_use]
    pub fn load_with_migration(primary: &Path, legacy: &Path) -> Self {
        if primary.exists()
            && let Ok(cfg) = Self::load_from(primary)
        {
            return cfg;
        }
        if legacy.exists()
            && let Ok(cfg) = Self::load_from(legacy)
        {
            let _ = cfg.save_to(primary);
            return cfg;
        }
        Self::default()
    }

    /// Loads config from the default OS path (migrating legacy config if present).
    #[must_use]
    pub fn load() -> Self {
        Self::load_with_migration(&Self::default_path(), &Self::legacy_path())
    }

    /// Loads config from an explicit file path.
    ///
    /// # Errors
    /// Returns [`ConfigError::Io`] if reading fails or [`ConfigError::Parse`] if the file is not
    /// valid JSON.
    pub fn load_from(path: &Path) -> Result<Self, ConfigError> {
        let raw = fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let mut cfg: Self = serde_json::from_str(&raw).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        if ![5, 15, 30, 60].contains(&cfg.fps) {
            cfg.fps = 60;
        }
        Ok(cfg)
    }

    /// Saves config to the default OS path.
    ///
    /// # Errors
    /// Returns [`ConfigError`] if directory creation, JSON serialization, or file write fails.
    pub fn save(&self) -> Result<(), ConfigError> {
        self.save_to(&Self::default_path())
    }

    /// Persists config JSON to an explicit file path.
    ///
    /// # Errors
    /// Returns [`ConfigError`] if directory creation, JSON serialization, or file write fails.
    pub fn save_to(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let json = serde_json::to_string_pretty(self)?;
        fs::write(path, json).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Ok(())
    }

    /// Looks up a previously pinned SHA-256 certificate fingerprint for `server_addr`.
    #[must_use]
    pub fn pinned_fingerprint(&self, server_addr: &str) -> Option<&str> {
        self.trusted_fingerprints
            .get(&server_key(server_addr))
            .map(String::as_str)
    }

    /// Records a normalized SHA-256 certificate fingerprint for `server_addr`.
    pub fn trust_fingerprint(&mut self, server_addr: &str, fingerprint: &str) {
        self.trusted_fingerprints
            .insert(server_key(server_addr), normalize_fingerprint(fingerprint));
    }
}

fn server_key(server_addr: &str) -> String {
    server_addr.trim().to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_roundtrip_and_tofu_pins() {
        let dir = std::env::temp_dir().join(format!("ss_cfg_{}", uuid::Uuid::new_v4()));
        let path = dir.join("nested").join("config.json");

        let mut cfg = AppConfig {
            server_addr: "play.example.com:4433".to_string(),
            nickname: "Tester".to_string(),
            resolution: TargetResolution::R1440p,
            fps: 5,
            locale: Some("es".to_string()),
            ..Default::default()
        };
        cfg.trust_fingerprint("PLAY.Example.com:4433", "aa:bb:cc:dd");
        cfg.save_to(&path).expect("save config");

        let loaded = AppConfig::load_from(&path).expect("load config");
        assert_eq!(loaded, cfg);
        assert_eq!(loaded.locale.as_deref(), Some("es"));
        assert_eq!(
            loaded.pinned_fingerprint("play.example.com:4433"),
            Some("AABBCCDD")
        );

        // Legacy JSON containing obsolete `bitrate` key and no `locale` loads cleanly
        let legacy_json = r#"{"server_addr":"play.example.com:4433","nickname":"Tester","resolution":"R1080p","fps":5,"bitrate":"Mbps20","dark_mode":true}"#;
        fs::write(&path, legacy_json).expect("write legacy json");
        let legacy_loaded = AppConfig::load_from(&path).expect("load legacy json");
        assert_eq!(legacy_loaded.fps, 5);
        assert_eq!(legacy_loaded.resolution, TargetResolution::R1080p);
        assert_eq!(legacy_loaded.locale, None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_config_legacy_migration() {
        let dir = std::env::temp_dir().join(format!("ss_mig_{}", uuid::Uuid::new_v4()));
        let legacy = dir.join("old").join("config.json");
        let primary = dir.join("new").join("config.json");

        let mut cfg = AppConfig {
            server_addr: "sfu.example.com:4433".to_string(),
            nickname: "MigratedUser".to_string(),
            ..Default::default()
        };
        cfg.trust_fingerprint("sfu.example.com:4433", "11:22:33:44");
        cfg.save_to(&legacy).expect("save legacy");

        let migrated = AppConfig::load_with_migration(&primary, &legacy);
        assert_eq!(migrated, cfg);
        assert!(
            primary.exists(),
            "migrated config should be persisted to new path"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
