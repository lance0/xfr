//! User preferences persistence.
//!
//! Saves runtime preferences (like the last used theme) as `xfr/prefs.toml`
//! under the platform configuration directory returned by
//! `dirs::config_dir()`. This is separate from `config.toml`, which is for
//! explicit user configuration.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// User preferences (auto-saved state)
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Prefs {
    /// Last used theme name
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,

    /// Last used server host
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_server: Option<String>,

    /// Preferred number of streams
    #[serde(skip_serializing_if = "Option::is_none")]
    pub streams: Option<u8>,

    /// Show help overlay on first run
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_help_on_start: Option<bool>,

    /// User disabled the update check via the TUI settings toggle.
    /// `None` = never toggled (follows the default / config).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disable_update_check: Option<bool>,
}

impl Prefs {
    /// Get the preferences path under the platform configuration directory.
    pub fn path() -> Option<PathBuf> {
        dirs::config_dir().map(|p| p.join("xfr").join("prefs.toml"))
    }

    /// Load preferences from disk (returns default if missing/invalid)
    pub fn load() -> Self {
        Self::path()
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|s| toml::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// Save preferences to disk.
    pub fn save(&self) -> anyhow::Result<()> {
        self.save_to(Self::path().as_deref())
    }

    fn save_to(&self, path: Option<&Path>) -> anyhow::Result<()> {
        let Some(path) = path else {
            return Ok(());
        };
        crate::persistence::create_parent_dir(path)?;
        crate::persistence::atomic_write(path, toml::to_string_pretty(self)?.as_bytes())
    }

    /// Merge CLI/config overrides into prefs
    /// CLI values take precedence, then config, then saved prefs
    pub fn with_overrides(mut self, cli_theme: Option<&str>, config_theme: Option<&str>) -> Self {
        // Theme priority: CLI > config > saved
        if let Some(t) = cli_theme {
            self.theme = Some(t.to_string());
        } else if let Some(t) = config_theme {
            self.theme = Some(t.to_string());
        }
        // If neither CLI nor config specified, keep saved pref
        self
    }

    /// Get effective theme name.
    ///
    /// With no explicit choice anywhere (CLI, config, saved pref), a set
    /// `NO_COLOR` environment variable (<https://no-color.org>) selects the
    /// monochrome theme: crossterm already strips the color escapes under
    /// NO_COLOR, so without this the RGB-palette themes degrade by
    /// accident instead of by design. An explicit theme choice outranks
    /// NO_COLOR — the convention governs *default* output, and an explicit
    /// flag or saved pref is an explicit request. Because `self.theme`
    /// stays `None`, the env-induced choice is never persisted to
    /// prefs.toml.
    pub fn theme_name(&self) -> &str {
        let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
        self.effective_theme_name(no_color)
    }

    fn effective_theme_name(&self, no_color: bool) -> &str {
        match self.theme.as_deref() {
            Some(t) => t,
            None if no_color => "monochrome",
            None => "default",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_prefs_default() {
        let prefs = Prefs::default();
        assert!(prefs.theme.is_none());
        assert!(prefs.last_server.is_none());
        assert!(prefs.streams.is_none());
    }

    #[test]
    fn test_prefs_serialization() {
        let prefs = Prefs {
            theme: Some("dracula".to_string()),
            last_server: Some("192.168.1.1".to_string()),
            streams: Some(4),
            show_help_on_start: Some(false),
            disable_update_check: None,
        };
        let toml_str = toml::to_string_pretty(&prefs).unwrap();
        assert!(toml_str.contains("theme = \"dracula\""));
        assert!(toml_str.contains("last_server"));
        assert!(toml_str.contains("streams = 4"));

        let loaded: Prefs = toml::from_str(&toml_str).unwrap();
        assert_eq!(loaded.theme, Some("dracula".to_string()));
        assert_eq!(loaded.streams, Some(4));
    }

    #[test]
    fn test_prefs_skip_none_fields() {
        let prefs = Prefs {
            theme: Some("default".to_string()),
            last_server: None,
            streams: None,
            show_help_on_start: None,
            disable_update_check: None,
        };
        let toml_str = toml::to_string_pretty(&prefs).unwrap();
        assert!(toml_str.contains("theme"));
        assert!(!toml_str.contains("last_server"));
        assert!(!toml_str.contains("streams"));
    }

    #[test]
    fn theme_change_without_a_config_directory_skips_persistence() {
        Prefs {
            theme: Some("nord".into()),
            ..Default::default()
        }
        .save_to(None)
        .unwrap();
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires root"]
    fn as_root_first_and_subsequent_saves_allow_an_ordinary_user_to_save() {
        use std::os::unix::{
            fs::{MetadataExt, PermissionsExt, chown, symlink},
            process::CommandExt,
        };
        // Use the invoking CI user so the unprivileged child can execute this
        // test binary even when the checkout is inside a private home directory.
        fn invoking_id(name: &str) -> u32 {
            std::env::var(name)
                .ok()
                .and_then(|v| v.parse().ok())
                .filter(|id| *id != 0)
                .unwrap_or(65534)
        }
        assert_eq!(unsafe { libc::geteuid() }, 0, "run this test as root");
        let uid = invoking_id("SUDO_UID");
        let gid = invoking_id("SUDO_GID");
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let home = tmp.path().join("home");
        fs::create_dir(&home).unwrap();
        chown(&home, Some(uid), Some(gid)).unwrap();
        symlink("home", tmp.path().join("dotfiles")).unwrap();
        let path = tmp.path().join("dotfiles/config/xfr/prefs.toml");
        let prefs = Prefs {
            theme: Some("nord".into()),
            ..Default::default()
        };
        prefs.save_to(Some(&path)).unwrap();
        prefs.save_to(Some(&path)).unwrap();
        for created in [home.join("config"), home.join("config/xfr"), path.clone()] {
            let meta = created.metadata().unwrap();
            assert_eq!(
                (meta.uid(), meta.gid()),
                (uid, gid),
                "{}",
                created.display()
            );
        }

        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o711)).unwrap();
        for (name, mode) in [("legacy", 0o644), ("shared", 0o666)] {
            let file = home.join(name);
            fs::write(&file, "old").unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(mode)).unwrap();
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "prefs::tests::save_as_config_owner", "--ignored"])
            .env("XFR_TEST_CONFIG_HOME", &home)
            .uid(uid)
            .gid(gid)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let loaded: Prefs = toml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(loaded.theme.as_deref(), Some("dracula"));
        assert_eq!(home.join("shared").metadata().unwrap().uid(), uid);
        assert_eq!(fs::read_to_string(home.join("legacy")).unwrap(), "old");
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "invoked as the unprivileged child of the ownership test"]
    fn save_as_config_owner() {
        assert_ne!(unsafe { libc::geteuid() }, 0);
        let home = PathBuf::from(std::env::var_os("XFR_TEST_CONFIG_HOME").unwrap());
        let prefs = Prefs {
            theme: Some("dracula".into()),
            ..Default::default()
        };
        prefs
            .save_to(Some(&home.join("config/xfr/prefs.toml")))
            .unwrap();
        prefs.save_to(Some(&home.join("shared"))).unwrap();
        let error = prefs
            .save_to(Some(&home.join("legacy")))
            .unwrap_err()
            .to_string();
        assert!(
            error.ends_with("file is not writable (owned by root)"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn first_save_reports_dangling_directory_link() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("config");
        std::os::unix::fs::symlink("missing", &link).unwrap();
        let error = Prefs::default()
            .save_to(Some(&link.join("xfr/prefs.toml")))
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("is a symlink to a missing directory")
        );
        assert!(link.is_symlink());
        assert!(!dir.path().join("missing").exists());
    }

    #[test]
    fn test_with_overrides_cli_wins() {
        let prefs = Prefs {
            theme: Some("saved".to_string()),
            ..Default::default()
        };
        let result = prefs.with_overrides(Some("cli"), Some("config"));
        assert_eq!(result.theme, Some("cli".to_string()));
    }

    #[test]
    fn explicit_default_theme_overrides_config_saved_and_no_color() {
        for config in [None, Some("nord")] {
            let prefs = Prefs {
                theme: Some("dracula".into()),
                ..Default::default()
            }
            .with_overrides(Some("default"), config);
            assert_eq!(prefs.theme.as_deref(), Some("default"));
            assert_eq!(prefs.effective_theme_name(false), "default");
            assert_eq!(prefs.effective_theme_name(true), "default");
        }
    }

    #[test]
    fn test_with_overrides_config_wins_over_saved() {
        let prefs = Prefs {
            theme: Some("saved".to_string()),
            ..Default::default()
        };
        let result = prefs.with_overrides(None, Some("config"));
        assert_eq!(result.theme, Some("config".to_string()));
    }

    #[test]
    fn test_with_overrides_keeps_saved() {
        let prefs = Prefs {
            theme: Some("saved".to_string()),
            ..Default::default()
        };
        let result = prefs.with_overrides(None, None);
        assert_eq!(result.theme, Some("saved".to_string()));
    }

    #[test]
    fn explicit_theme_name_ignores_environment() {
        let prefs = Prefs {
            theme: Some("dracula".to_string()),
            ..Default::default()
        };
        assert_eq!(prefs.theme_name(), "dracula");
    }

    #[test]
    fn no_color_defaults_to_monochrome_but_never_outranks_a_choice() {
        // (Tested via the injectable inner fn — the env var itself is
        // process-global and would race parallel tests.)
        let prefs = Prefs::default();
        assert_eq!(prefs.effective_theme_name(true), "monochrome");
        assert_eq!(prefs.effective_theme_name(false), "default");

        // An explicit choice (CLI/config/saved pref all land in `theme`)
        // outranks NO_COLOR: the convention governs default output only.
        let prefs = Prefs {
            theme: Some("dracula".to_string()),
            ..Default::default()
        };
        assert_eq!(prefs.effective_theme_name(true), "dracula");
    }
}
