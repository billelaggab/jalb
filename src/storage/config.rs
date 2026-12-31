use anyhow::{Context, Result};
use directories::{ProjectDirs, UserDirs};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use tracing::warn;

/// Highest accepted value for `max_concurrent`.
pub const MAX_CONCURRENT_LIMIT: u32 = 16;
/// Supported interface languages. English is the default and fallback.
pub const SUPPORTED_LANGUAGES: [&str; 3] = ["en", "ar", "fr"];
/// Supported theme modes.
pub const SUPPORTED_THEMES: [&str; 3] = ["system", "light", "dark"];

/// User settings stored in `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Destination folder. Empty means the system Downloads folder.
    pub download_dir: String,
    /// Maximum number of tasks that may download at the same time.
    pub max_concurrent: u32,
    /// Global speed limit in KiB/s. `0` means unlimited.
    pub speed_limit_kbps: u32,
    /// Theme mode: `system`, `light` or `dark`.
    pub theme: String,
    /// Interface language: `en`, `ar` or `fr`.
    pub language: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            download_dir: String::new(),
            max_concurrent: 3,
            speed_limit_kbps: 0,
            theme: "system".into(),
            language: "en".into(),
        }
    }
}

impl Settings {
    /// Returns settings with every field inside its supported range.
    pub fn normalized(mut self) -> Self {
        self.download_dir = self.download_dir.trim().to_string();
        self.max_concurrent = self.max_concurrent.clamp(1, MAX_CONCURRENT_LIMIT);
        if !SUPPORTED_LANGUAGES.contains(&self.language.as_str()) {
            self.language = "en".into();
        }
        if !SUPPORTED_THEMES.contains(&self.theme.as_str()) {
            self.theme = "system".into();
        }
        self
    }

    /// Loads settings from `path`. A missing file yields defaults; an
    /// unreadable or malformed file is reported and also yields defaults.
    pub fn load(path: &Path) -> Self {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(err) => {
                warn!("could not read settings file: {err}");
                return Self::default();
            }
        };
        match toml::from_str::<Settings>(&text) {
            Ok(settings) => settings.normalized(),
            Err(err) => {
                warn!("could not parse settings file: {err}");
                Self::default()
            }
        }
    }

    /// Writes settings to `path` atomically (temporary file + rename).
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create config directory {}", parent.display()))?;
        }
        let normalized = self.clone().normalized();
        let text = toml::to_string_pretty(&normalized).context("serialize settings")?;
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, text).with_context(|| format!("write {}", tmp.display()))?;
        if let Err(err) = fs::rename(&tmp, path) {
            // Windows can refuse a rename over an existing file in rare cases.
            let _ = fs::remove_file(path);
            fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))?;
            warn!("settings rename needed a fallback: {err}");
        }
        Ok(())
    }

    /// Folder where new downloads are written.
    pub fn resolved_download_dir(&self) -> PathBuf {
        let custom = self.download_dir.trim();
        if !custom.is_empty() {
            return PathBuf::from(custom);
        }
        default_download_dir()
    }
}

/// The system Downloads folder, or the current directory as a last resort.
pub fn default_download_dir() -> PathBuf {
    UserDirs::new()
        .and_then(|dirs| dirs.download_dir().map(Path::to_path_buf))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Application directories, resolved from the operating system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub data_dir: PathBuf,
    pub config_dir: PathBuf,
    pub local_data_dir: PathBuf,
}

impl AppPaths {
    /// Resolves the platform directories for Jalb.
    pub fn resolve() -> Self {
        match ProjectDirs::from("com", "jalb", "Jalb") {
            Some(dirs) => Self {
                data_dir: dirs.data_dir().to_path_buf(),
                config_dir: dirs.config_dir().to_path_buf(),
                local_data_dir: dirs.data_local_dir().to_path_buf(),
            },
            None => {
                let base = std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join(".jalb");
                Self {
                    data_dir: base.join("data"),
                    config_dir: base.join("config"),
                    local_data_dir: base.join("local"),
                }
            }
        }
    }

    /// Creates the application directories if they do not exist yet.
    pub fn ensure(&self) -> Result<()> {
        for dir in [&self.data_dir, &self.config_dir, &self.local_data_dir] {
            fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        Ok(())
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("jalb.db")
    }

    pub fn config_path(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    pub fn log_dir(&self) -> PathBuf {
        self.local_data_dir.join("logs")
    }

    pub fn tools_dir(&self) -> PathBuf {
        self.local_data_dir.join("tools")
    }

    pub fn temp_dir(&self) -> PathBuf {
        self.local_data_dir.join("temp")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn temp_file(name: &str) -> PathBuf {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "jalb-config-test-{}-{}-{n}",
            std::process::id(),
            name
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir.join("config.toml")
    }

    #[test]
    fn defaults_match_database_doc() {
        let settings = Settings::default();
        assert_eq!(settings.download_dir, "");
        assert_eq!(settings.max_concurrent, 3);
        assert_eq!(settings.speed_limit_kbps, 0);
        assert_eq!(settings.theme, "system");
        assert_eq!(settings.language, "en");
    }

    #[test]
    fn normalization_clamps_invalid_values() {
        let raw = Settings {
            download_dir: "  /tmp/out  ".into(),
            max_concurrent: 0,
            speed_limit_kbps: 50,
            theme: "neon".into(),
            language: "de".into(),
        };
        let settings = raw.normalized();
        assert_eq!(settings.download_dir, "/tmp/out");
        assert_eq!(settings.max_concurrent, 1);
        assert_eq!(settings.theme, "system");
        assert_eq!(settings.language, "en");

        let high = Settings {
            max_concurrent: 999,
            ..Default::default()
        }
        .normalized();
        assert_eq!(high.max_concurrent, MAX_CONCURRENT_LIMIT);
    }

    #[test]
    fn save_and_load_roundtrip() {
        let path = temp_file("roundtrip");
        let settings = Settings {
            download_dir: "C:\\Downloads\\Jalb".into(),
            max_concurrent: 5,
            speed_limit_kbps: 250,
            theme: "dark".into(),
            language: "ar".into(),
        };
        settings.save(&path).expect("save settings");
        assert_eq!(Settings::load(&path), settings);

        let text = fs::read_to_string(&path).expect("read settings");
        assert!(text.contains("max_concurrent = 5"));
        let _ = fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn load_missing_or_broken_file_uses_defaults() {
        let path = temp_file("broken");
        assert_eq!(Settings::load(&path), Settings::default());

        fs::write(&path, "max_concurrent = \"three\"").expect("write broken file");
        assert_eq!(Settings::load(&path), Settings::default());

        fs::write(&path, "language = \"ar\"\nmax_concurrent = 0\n").expect("write settings");
        let loaded = Settings::load(&path);
        assert_eq!(loaded.language, "ar");
        assert_eq!(loaded.max_concurrent, 1);
        let _ = fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn custom_download_dir_overrides_system_folder() {
        let settings = Settings {
            download_dir: "C:\\Users\\demo\\Videos".into(),
            ..Default::default()
        };
        assert_eq!(
            settings.resolved_download_dir(),
            PathBuf::from("C:\\Users\\demo\\Videos")
        );
        let fallback = Settings::default().resolved_download_dir();
        assert!(!fallback.as_os_str().is_empty());
    }
}
