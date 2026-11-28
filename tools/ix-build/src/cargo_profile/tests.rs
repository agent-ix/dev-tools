// SPDX-License-Identifier: MIT
//! SWM-452 behavior checks; all config writes use temporary homes.
use super::*;

#[test]
fn managed_merge_preserves_comments_tables_and_inline_comment() -> Result<()> {
    let before = "# caller config\n[build]\ntarget-dir = '/build/target' # keep\n\n[profile.dev]\nopt-level = 1\nsplit-debuginfo = 'off' # debugging\n\n[net]\noffline = true\n";
    let after = merge(before, "unpacked")?
        .ok_or_else(|| Error::new(ErrorCode::State, "merge unexpectedly unchanged"))?;
    assert_eq!(
        after,
        "# caller config\n[build]\ntarget-dir = '/build/target' # keep\n\n[profile.dev]\nopt-level = 1\nsplit-debuginfo = \"unpacked\" # debugging\n\n[net]\noffline = true\n"
    );
    assert!(merge(&after, "unpacked")?.is_none());
    Ok(())
}

#[test]
fn second_install_is_noop_and_keeps_original_backup() -> Result<()> {
    let root = tempfile::tempdir()?;
    let directory = root.path().join(".cargo");
    std::fs::create_dir_all(&directory)?;
    let path = directory.join("config.toml");
    let original = "# keep\n[build]\ntarget-dir = '/build/target'\n";
    std::fs::write(&path, original)?;
    assert!(install(root.path(), "linux", None)?);
    let first = std::fs::metadata(&path)?.modified()?;
    assert!(!install(root.path(), "linux", None)?);
    assert_eq!(std::fs::metadata(&path)?.modified()?, first);
    assert_eq!(
        std::fs::read_to_string(directory.join("config.ix-build.bak"))?,
        original
    );
    assert_eq!(
        setting(
            &parse(&std::fs::read_to_string(path)?)?,
            &["profile", "dev", "split-debuginfo"]
        ),
        Some("unpacked".into())
    );
    Ok(())
}

#[test]
fn caller_override_and_non_linux_leave_config_untouched() -> Result<()> {
    let root = tempfile::tempdir()?;
    assert!(!install(root.path(), "linux", Some("off"))?);
    assert!(!install(root.path(), "macos", None)?);
    assert!(!root.path().join(".cargo").exists());
    Ok(())
}

#[test]
fn configured_policy_and_provenance_control_the_managed_value() -> Result<()> {
    let root = tempfile::tempdir()?;
    let directory = root.path().join(".ix/ix-build");
    std::fs::create_dir_all(&directory)?;
    let path = directory.join("cargo-profile.json");
    std::fs::write(&path, r#"{"linux":{"dev":{"split-debuginfo":"packed"}}}"#)?;
    let report = policy(root.path())?;
    assert_eq!(report.source, "configured");
    assert_eq!(report.expected("linux"), Some("packed"));
    assert!(install(root.path(), "linux", None)?);
    let text = std::fs::read_to_string(root.path().join(".cargo/config.toml"))?;
    assert_eq!(
        setting(&parse(&text)?, &["profile", "dev", "split-debuginfo"]),
        Some("packed".into())
    );
    std::fs::write(&path, r#"{"linux":{"dev":{"split-debuginfo":null}}}"#)?;
    assert!(!install(root.path(), "linux", None)?);
    std::fs::write(&path, r#"{"linux":{"dev":{"split-debuginfo":"typo"}}}"#)?;
    assert!(policy(root.path()).is_err());
    std::fs::write(
        &path,
        r#"{"linux":{"dev":{"split-debuginfo":"off","typo":true}}}"#,
    )?;
    assert!(policy(root.path()).is_err());
    Ok(())
}

#[test]
fn fixture_drift_report_respects_environment_over_config() -> Result<()> {
    let root = tempfile::tempdir()?;
    let configs = vec![(
        "fixture".into(),
        parse("[profile.dev]\nsplit-debuginfo = 'off'\nopt-level = 2\n")?,
    )];
    let report = profile_report(root.path(), "linux", &configs, &BTreeMap::new())?;
    assert!(report.drift);
    assert_eq!(report.expected_split_debuginfo.as_deref(), Some("unpacked"));
    assert_eq!(report.effective_dev["split-debuginfo"].value, "off");
    assert_eq!(report.effective_dev["opt-level"].value, "2");
    let env = BTreeMap::from([(
        "CARGO_PROFILE_DEV_SPLIT_DEBUGINFO".into(),
        "unpacked".into(),
    )]);
    let report = profile_report(root.path(), "linux", &configs, &env)?;
    assert!(!report.drift);
    assert_eq!(report.effective_dev["split-debuginfo"].value, "unpacked");
    assert_eq!(
        report.effective_dev["split-debuginfo"].source,
        "environment"
    );
    Ok(())
}

#[test]
fn legacy_config_wins_and_malformed_or_symlinked_config_is_preserved() -> Result<()> {
    let root = tempfile::tempdir()?;
    let directory = root.path().join(".cargo");
    std::fs::create_dir_all(&directory)?;
    std::fs::write(directory.join("config"), "[build]\njobs = 4\n")?;
    std::fs::write(directory.join("config.toml"), "# ignored by Cargo\n")?;
    assert!(install(root.path(), "linux", None)?);
    assert_eq!(
        std::fs::read_to_string(directory.join("config.toml"))?,
        "# ignored by Cargo\n"
    );
    assert!(
        std::fs::read_to_string(directory.join("config"))?
            .contains("split-debuginfo = \"unpacked\"")
    );
    for invalid in ["profile = 4", "[profile]\ndev = 'value'", "[invalid"] {
        assert!(merge(invalid, "unpacked").is_err());
    }
    std::fs::remove_file(directory.join("config"))?;
    std::os::unix::fs::symlink(directory.join("config.toml"), directory.join("config"))?;
    assert!(install(root.path(), "linux", None).is_err());
    assert_eq!(
        std::fs::read_to_string(directory.join("config.toml"))?,
        "# ignored by Cargo\n"
    );
    Ok(())
}

#[test]
fn repository_toolchain_pin_is_read_without_changing_it() -> Result<()> {
    let root = tempfile::tempdir()?;
    let child = root.path().join("member");
    std::fs::create_dir_all(&child)?;
    let pin = "[toolchain]\nchannel = '1.98.1'\n";
    std::fs::write(root.path().join("rust-toolchain.toml"), pin)?;
    assert_eq!(repository_pin(&child)?, Some("1.98.1".into()));
    assert_eq!(
        std::fs::read_to_string(root.path().join("rust-toolchain.toml"))?,
        pin
    );
    Ok(())
}

#[test]
fn rustflags_linker_follows_rustc_last_option_and_encoded_paths() {
    assert_eq!(
        rustflags_linker(&["-Clinker=first", "-C", "linker=second"]),
        Some("second".into())
    );
    assert_eq!(
        rustflags_linker(&["-C", "linker=/tools/linker with spaces"]),
        Some("/tools/linker with spaces".into())
    );
    assert_eq!(rustflags_linker(&["-C", "debuginfo=2"]), None);
}

#[test]
fn absent_profile_is_drift_on_linux_and_empty_policy_is_refused() -> Result<()> {
    let root = tempfile::tempdir()?;
    let report = profile_report(root.path(), "linux", &[], &BTreeMap::new())?;
    assert!(report.drift);
    assert_eq!(report.effective_dev["split-debuginfo"].value, "off");
    assert_eq!(
        report.effective_dev["split-debuginfo"].source,
        "Cargo platform default"
    );
    let directory = root.path().join(".ix/ix-build");
    std::fs::create_dir_all(&directory)?;
    std::fs::write(directory.join("cargo-profile.json"), "")?;
    assert!(policy(root.path()).is_err());
    Ok(())
}

#[test]
fn compiler_and_target_cli_config_override_cargo_environment() -> Result<()> {
    let configs = vec![
        (
            "fixture".into(),
            build_config(
                "[build]\nrustc = 'tools/rustc'\ntarget = 'target-a'\n",
                Path::new("/workspace"),
            )?,
        ),
        (
            "--config".into(),
            build_config(
                "[build]\nrustc = 'cli-rustc'\ntarget = 'target-b'\n",
                Path::new("/workspace"),
            )?,
        ),
    ];
    let env = BTreeMap::from([
        ("CARGO_BUILD_RUSTC".into(), "env-rustc".into()),
        ("CARGO_BUILD_TARGET".into(), "target-c".into()),
    ]);
    assert_eq!(
        build_setting(&configs, &env, "rustc", "CARGO_BUILD_RUSTC"),
        Some("cli-rustc".into())
    );
    assert_eq!(
        build_setting(&configs, &env, "target", "CARGO_BUILD_TARGET"),
        Some("target-b".into())
    );
    assert_eq!(
        setting(&configs[0].1, &["build", "rustc"]),
        Some("/workspace/tools/rustc".into())
    );
    Ok(())
}

#[test]
fn diagnostic_config_refuses_includes_and_cfg_selectors_and_resolves_linker_paths() -> Result<()> {
    assert!(build_config("include = ['profile.toml']", Path::new("/workspace")).is_err());
    assert!(
        build_config(
            "[target.'cfg(unix)']\nlinker = 'custom-cc'",
            Path::new("/workspace")
        )
        .is_err()
    );
    let document = build_config(
        "[target.target-a]\nlinker = 'tools/cc'",
        Path::new("/workspace"),
    )?;
    assert_eq!(
        setting(&document, &["target", "target-a", "linker"]),
        Some("/workspace/tools/cc".into())
    );
    Ok(())
}

#[test]
fn config_rustflags_select_the_linker_and_environment_flags_replace_them() -> Result<()> {
    let configs = vec![(
        "fixture".into(),
        parse(
            "[build]\nrustflags = ['-Clinker=build-cc']\n[target.target-a]\nrustflags = ['-C', 'linker=target-cc']",
        )?,
    )];
    assert_eq!(
        config_flags(&configs, "target-a", &BTreeMap::new())?,
        ["-C", "linker=target-cc"]
    );
    assert_eq!(
        config_flags(&configs, "target-b", &BTreeMap::new())?,
        ["-Clinker=build-cc"]
    );
    let env = BTreeMap::from([("RUSTFLAGS".into(), "-Clinker=env-cc".into())]);
    assert_eq!(
        config_flags(&configs, "target-a", &env)?,
        ["-Clinker=env-cc"]
    );
    Ok(())
}

#[test]
fn scalar_rustflags_replace_and_cli_flags_follow_environment() -> Result<()> {
    let mut configs = vec![
        (
            "lower".into(),
            parse("[build]\nrustflags = '-Clinker=old-cc'")?,
        ),
        (
            "higher".into(),
            parse("[build]\nrustflags = '-Cdebuginfo=1'")?,
        ),
    ];
    assert_eq!(
        config_flags(&configs, "target-a", &BTreeMap::new())?,
        ["-Cdebuginfo=1"]
    );
    configs.push((
        "--config".into(),
        parse("[build]\nrustflags = '-Clinker=cli-cc'")?,
    ));
    let env = BTreeMap::from([("CARGO_BUILD_RUSTFLAGS".into(), "-Clinker=env-cc".into())]);
    assert_eq!(
        config_flags(&configs, "target-a", &env)?,
        ["-Clinker=cli-cc"]
    );
    let target_configs = vec![(
        "--config".into(),
        parse("[target.target-a]\nrustflags = '-Clinker=cli-cc'")?,
    )];
    let target_env = BTreeMap::from([(
        "CARGO_TARGET_TARGET_A_RUSTFLAGS".into(),
        "-Clinker=env-cc".into(),
    )]);
    assert_eq!(
        config_flags(&target_configs, "target-a", &target_env)?,
        ["-Clinker=cli-cc"]
    );
    configs.push((
        "--config".into(),
        parse("[build]\nrustflags = ['-Clinker=ambiguous-cc']")?,
    ));
    assert!(config_flags(&configs, "target-a", &env).is_err());
    Ok(())
}
