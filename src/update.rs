//! Update notification system
//!
//! Checks GitHub releases for newer versions and notifies the user in the TUI.

#[cfg(feature = "update-check")]
use std::time::Duration;
#[cfg(feature = "update-check")]
use update_informer::registry::GitHub;

/// Whether update checking was compiled in (the `update-check` feature, on by
/// default). Package builds can drop it while keeping the rest of the default
/// feature set with `--no-default-features --features discovery,tui`.
pub const ENABLED: bool = cfg!(feature = "update-check");

/// How the user installed xfr - used to show the appropriate update command
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallMethod {
    Homebrew,
    Cargo,
    Binary,
}

impl InstallMethod {
    /// Detect installation method based on executable path
    pub fn detect() -> Self {
        let exe_path = std::env::current_exe()
            .ok()
            .and_then(|p| p.canonicalize().ok());

        if let Some(path) = exe_path {
            let path_str = path.to_string_lossy().to_lowercase();
            if path_str.contains("homebrew") || path_str.contains("cellar") {
                return Self::Homebrew;
            }
            if path_str.contains(".cargo/bin") {
                return Self::Cargo;
            }
        }
        Self::Binary
    }

    /// Get the command to update xfr
    pub fn update_command(&self) -> &'static str {
        match self {
            Self::Homebrew => "brew upgrade xfr",
            Self::Cargo => "cargo install xfr",
            Self::Binary => "github.com/lance0/xfr/releases",
        }
    }
}

/// Check GitHub for a newer version of xfr
///
/// Returns Some(version) if a newer version is available, None otherwise.
/// Uses a 1-hour cache to avoid excessive GitHub API calls.
#[cfg(feature = "update-check")]
pub fn check_for_update() -> Option<String> {
    #[cfg(unix)]
    {
        let dir = dirs::cache_dir()?.join("xfr");
        cached_update(&dir, || query_github(Duration::ZERO))
            .ok()
            .flatten()
    }
    #[cfg(not(unix))]
    query_github(Duration::from_secs(3600))
}

/// update-informer's own ureq client can only name ring or the process-default
/// crypto provider, so make the same request with aws-lc-rs passed in.
#[cfg(feature = "update-check")]
struct HttpsClient;

#[cfg(feature = "update-check")]
impl update_informer::http_client::HttpClient for HttpsClient {
    fn get<T: serde::de::DeserializeOwned>(
        url: &str,
        timeout: Duration,
        headers: update_informer::http_client::HeaderMap,
    ) -> update_informer::Result<T> {
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let tls = ureq::tls::TlsConfig::builder()
            .unversioned_rustls_crypto_provider(provider.into())
            .build();
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .tls_config(tls)
            .build()
            .into();
        let mut request = agent.get(url);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        Ok(request.call()?.body_mut().read_json()?)
    }
}

#[cfg(feature = "update-check")]
fn query_github(interval: Duration) -> Option<String> {
    use update_informer::Check;
    update_informer::new(GitHub, "lance0/xfr", env!("CARGO_PKG_VERSION"))
        .http_client(HttpsClient)
        .interval(interval)
        .check_version()
        .ok()
        .flatten()
        .map(|v| v.to_string())
}

#[cfg(all(unix, feature = "update-check"))]
fn cached_update(
    dir: &std::path::Path,
    fetch: impl FnOnce() -> Option<String>,
) -> anyhow::Result<Option<String>> {
    use crate::persistence;
    use rustix::fs::{self, AtFlags, FlockOperation, Mode, OFlags};
    use rustix::io::Errno;
    use std::fs::File;
    use std::io::{Read, Seek, Write};

    const NAME: &str = "latest-version";
    let current = env!("CARGO_PKG_VERSION");
    persistence::create_parent_dir(&dir.join(NAME))?;
    let directory = File::from(fs::open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    // Concurrent clients share a single hourly refresh.
    match fs::flock(&directory, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => {}
        Err(Errno::WOULDBLOCK) => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let flags = OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let stale = match fs::openat(&directory, NAME, flags | OFlags::RDONLY, Mode::empty()) {
        Ok(fd) => {
            let file = File::from(fd);
            let meta = file.metadata()?;
            if !meta.is_file() {
                return Ok(None);
            }
            if meta.modified()?.elapsed().unwrap_or_default() < Duration::from_secs(3600) {
                let mut value = String::new();
                file.take(256).read_to_string(&mut value)?;
                if let Ok(available) = semver::Version::parse(value.trim())
                    && meta.len() <= 256
                {
                    let installed =
                        semver::Version::parse(current).expect("Cargo package version is semver");
                    return Ok((available > installed).then(|| format!("v{available}")));
                }
            }
            true
        }
        // Even an unreadable version file can be replaced by the owner of
        // the cache directory after a filesystem refused an earlier chown.
        Err(Errno::ACCESS) => true,
        Err(Errno::NOENT) => false,
        Err(e) => return Err(e.into()),
    };
    if stale {
        // The old inode might also be linked outside the cache. Update only an
        // exclusively created inode under the directory we locked.
        fs::unlinkat(&directory, NAME, AtFlags::empty())?;
    }
    let mut file = persistence::create_owned_at(
        &directory,
        NAME.as_ref(),
        flags | OFlags::WRONLY,
        Mode::RUSR | Mode::WUSR,
    )?;
    file.write_all(current.as_bytes())?;
    // Match update-informer's first-run policy: seed the cache and wait an hour.
    // A failed request also leaves a fresh timestamp, limiting retry traffic.
    if stale && let Some(version) = fetch() {
        file.rewind()?;
        file.set_len(0)?;
        file.write_all(version.trim_start_matches('v').as_bytes())?;
        return Ok(Some(version));
    }
    Ok(None)
}

/// Update checking compiled out (`--no-default-features`): always "no update".
#[cfg(not(feature = "update-check"))]
pub fn check_for_update() -> Option<String> {
    None
}

/// True when the user opted out of the update check via environment:
/// `DO_NOT_TRACK` (the cross-tool standard, <https://consoledonottrack.com>)
/// or `XFR_NO_UPDATE_CHECK`.
pub fn env_opt_out() -> bool {
    ["DO_NOT_TRACK", "XFR_NO_UPDATE_CHECK"]
        .iter()
        .any(|k| std::env::var_os(k).is_some_and(|v| flag_is_truthy(&v.to_string_lossy())))
}

/// An environment flag counts as "set" unless it is empty, `0`, or `false`.
fn flag_is_truthy(v: &str) -> bool {
    !matches!(v.trim(), "" | "0" | "false")
}

/// Resolve whether the background update check should be skipped, honoring
/// precedence (higher layer wins): compiled-out > env opt-out > CLI flag >
/// `config.toml` > saved pref.
///
/// `config` and `pref` are tristate: an explicit `Some(false)` at a higher
/// layer re-enables the check over a lower layer's opt-out (so editing
/// `config.toml` can override a stale TUI toggle in `prefs.toml`).
pub fn check_disabled(
    env_opt_out: bool,
    cli_flag: bool,
    config: Option<bool>,
    pref: Option<bool>,
) -> bool {
    !ENABLED
        || env_opt_out
        || cli_flag
        || match config {
            Some(explicit) => explicit,
            None => pref.unwrap_or(false),
        }
}

/// Why Settings cannot override the effective update-check state.
pub fn check_lock_reason(
    env_opt_out: bool,
    cli_flag: bool,
    config: Option<bool>,
) -> Option<&'static str> {
    if !ENABLED {
        Some("not compiled in")
    } else if env_opt_out {
        Some("locked: environment")
    } else if cli_flag {
        Some("locked: --no-update-check")
    } else if config.is_some() {
        Some("locked: config.toml")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::flag_is_truthy;

    #[cfg(all(unix, feature = "update-check"))]
    #[test]
    fn version_cache_seeds_and_refreshes_after_an_hour() {
        use std::{
            fs,
            time::{Duration, SystemTime},
        };
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("cache/xfr");
        let file = dir.join("latest-version");
        assert_eq!(
            super::cached_update(&dir, || panic!("first run")).unwrap(),
            None
        );
        let old = SystemTime::now() - Duration::from_secs(3601);
        fs::File::open(&file).unwrap().set_modified(old).unwrap();
        let previous = home.path().join("previous");
        fs::hard_link(&file, &previous).unwrap();
        assert_eq!(
            super::cached_update(&dir, || Some("v99.0.0".into()))
                .unwrap()
                .as_deref(),
            Some("v99.0.0")
        );
        assert_eq!(
            super::cached_update(&dir, || panic!("fresh cache"))
                .unwrap()
                .as_deref(),
            Some("v99.0.0")
        );
        assert_eq!(
            fs::read_to_string(previous).unwrap(),
            env!("CARGO_PKG_VERSION")
        );
    }

    #[cfg(all(unix, feature = "update-check"))]
    #[test]
    #[ignore = "requires root"]
    fn as_root_update_cache_inherits_ownership() {
        use std::{
            fs,
            os::unix::fs::{MetadataExt, chown},
        };
        assert!(crate::persistence::is_root());
        let home = tempfile::tempdir().unwrap();
        chown(home.path(), Some(65534), Some(65533)).unwrap();
        let dir = home.path().join("cache/xfr");
        super::cached_update(&dir, || panic!("first run")).unwrap();
        for path in [
            home.path().join("cache"),
            dir.clone(),
            dir.join("latest-version"),
        ] {
            let meta = fs::metadata(path).unwrap();
            assert_eq!((meta.uid(), meta.gid()), (65534, 65533));
        }
    }

    #[test]
    fn env_flag_truthiness() {
        for on in ["1", "true", "yes", "on"] {
            assert!(flag_is_truthy(on), "{on:?} should count as opt-out");
        }
        for off in ["", "  ", "0", "false"] {
            assert!(!flag_is_truthy(off), "{off:?} should not opt out");
        }
    }

    #[test]
    fn check_lock_precedence() {
        use super::{ENABLED, check_lock_reason};
        if !ENABLED {
            assert_eq!(
                check_lock_reason(true, true, Some(true)),
                Some("not compiled in")
            );
            assert_eq!(
                check_lock_reason(false, false, None),
                Some("not compiled in")
            );
            return;
        }
        assert_eq!(
            check_lock_reason(true, true, Some(true)),
            Some("locked: environment")
        );
        assert_eq!(
            check_lock_reason(false, true, Some(false)),
            Some("locked: --no-update-check")
        );
        for config in [Some(true), Some(false)] {
            assert_eq!(
                check_lock_reason(false, false, config),
                Some("locked: config.toml")
            );
        }
        assert_eq!(check_lock_reason(false, false, None), None);
    }

    #[test]
    fn check_disabled_precedence() {
        use super::{ENABLED, check_disabled};
        // These cases exercise the config-vs-pref tristate, which only matters
        // when the check is compiled in.
        if !ENABLED {
            assert!(check_disabled(false, false, Some(false), Some(false)));
            return;
        }
        // config's explicit `false` re-enables over a stale pref opt-out
        assert!(!check_disabled(false, false, Some(false), Some(true)));
        // config's explicit `true` disables even if the pref says on
        assert!(check_disabled(false, false, Some(true), Some(false)));
        // no config -> the saved pref governs
        assert!(check_disabled(false, false, None, Some(true)));
        assert!(!check_disabled(false, false, None, Some(false)));
        // nothing set -> enabled by default
        assert!(!check_disabled(false, false, None, None));
        // env or CLI opt-out wins over an explicit config/pref "on"
        assert!(check_disabled(true, false, Some(false), Some(false)));
        assert!(check_disabled(false, true, Some(false), Some(false)));
    }
}
