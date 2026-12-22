mod common;

#[test]
fn unusable_log_warns_and_diff_still_succeeds() {
    let tmp = tempfile::tempdir().unwrap();
    let saved = tmp.path().join("result.json");
    std::fs::write(
        &saved,
        r#"{"id":"test","bytes_total":1,"duration_ms":1,"throughput_mbps":1.0,"streams":[]}"#,
    )
    .unwrap();
    let output = common::xfr_command()
        .arg("--log-file")
        .arg(saved.join("xfr.log"))
        .arg("diff")
        .arg(&saved)
        .arg(&saved)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("Warning: file logging disabled"));
    assert!(String::from_utf8_lossy(&output.stdout).contains("Verdict: OK"));
}

/// Options typed before `serve` beat the environment, which also fills in
/// `serve`'s own options, and a log path without a directory lands in the
/// current one.
#[test]
fn typed_log_options_beat_the_environment_for_serve() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("config.toml"), "").unwrap();
    // The unknown preset stops the server right after logging is set up.
    let output = common::xfr_command()
        .current_dir(tmp.path())
        .env("XFR_LOG_FILE", "env.log")
        .env("XFR_LOG_LEVEL", "error")
        .args(["--config", "config.toml"])
        .args(["--log-file", "typed.log", "--log-level", "info"])
        .args(["serve", "--preset", "missing"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Unknown server preset"), "{stderr}");
    let logs: Vec<_> = std::fs::read_dir(tmp.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.to_string_lossy().contains(".log."))
        .collect();
    assert_eq!(logs.len(), 1, "{logs:?}");
    let name = logs[0].file_name().unwrap().to_string_lossy();
    assert!(name.starts_with("typed.log."), "{name}");
    let log = std::fs::read_to_string(&logs[0]).unwrap();
    assert!(log.contains("Using config"), "{log}");
}

#[cfg(unix)]
#[test]
#[ignore = "requires root"]
fn as_root_cli_log_remains_appendable_and_a_legacy_log_warns() {
    use std::{
        fs,
        os::unix::{
            fs::{MetadataExt, PermissionsExt, chown},
            process::CommandExt,
        },
        process::Command,
    };
    assert_eq!(unsafe { libc::geteuid() }, 0);
    let id = |name| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|&id| id != 0)
            .unwrap_or(65534)
    };
    let (uid, gid) = (id("SUDO_UID"), id("SUDO_GID"));
    let home = tempfile::tempdir_in("/tmp").unwrap();
    chown(home.path(), Some(uid), Some(gid)).unwrap();
    let config = home.path().join("config.toml");
    let result = home.path().join("result.json");
    let logs = home.path().join("logs");
    fs::write(&config, "").unwrap();
    fs::write(
        &result,
        r#"{"id":"test","bytes_total":1,"duration_ms":1,"throughput_mbps":1.0,"streams":[]}"#,
    )
    .unwrap();
    for path in [&config, &result] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    }
    let run = |as_user| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_xfr"));
        cmd.env_clear()
            .env("HOME", home.path())
            .env("XFR_NO_UPDATE_CHECK", "1")
            .arg("--config")
            .arg(&config)
            .arg("--log-file")
            .arg(logs.join("xfr.log"))
            .arg("diff")
            .arg(&result)
            .arg(&result);
        if as_user {
            cmd.uid(uid).gid(gid);
        }
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("Verdict: OK"));
        String::from_utf8(output.stderr).unwrap()
    };
    assert!(!run(false).contains("file logging disabled"));
    assert!(!run(true).contains("file logging disabled"));
    let mut records = 0;
    for entry in logs.read_dir().unwrap() {
        let path = entry.unwrap().path();
        let m = path.metadata().unwrap();
        assert_eq!((m.uid(), m.gid()), (uid, gid));
        records += fs::read_to_string(&path)
            .unwrap()
            .matches("Using config")
            .count();
        chown(&path, Some(0), Some(0)).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    }
    assert_eq!(records, 2);
    chown(&logs, Some(0), Some(0)).unwrap();
    fs::set_permissions(&logs, fs::Permissions::from_mode(0o755)).unwrap();
    let diagnostic = run(true);
    assert!(
        diagnostic.contains("Warning: file logging disabled") && diagnostic.contains("xfr.log"),
        "{diagnostic}"
    );
}

#[cfg(unix)]
#[test]
#[ignore = "requires root"]
fn as_root_log_dir_fallback_warns_on_stderr() {
    use std::os::unix::fs::{PermissionsExt, chown};
    assert_eq!(unsafe { libc::geteuid() }, 0);
    let tmp = tempfile::tempdir().unwrap();
    let saved = tmp.path().join("result.json");
    std::fs::write(
        &saved,
        r#"{"id":"test","bytes_total":1,"duration_ms":1,"throughput_mbps":1.0,"streams":[]}"#,
    )
    .unwrap();
    // The owner cannot write here, so creating logs/ as the owner fails and
    // root creates it instead.
    let home = tmp.path().join("home");
    std::fs::create_dir(&home).unwrap();
    chown(&home, Some(65534), Some(65534)).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o555)).unwrap();
    let output = common::xfr_command()
        .arg("--log-file")
        .arg(home.join("logs/xfr.log"))
        .arg("diff")
        .arg(&saved)
        .arg(&saved)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("logs as its parent's owner") && stderr.contains("creating it as root"),
        "{stderr}"
    );
}
