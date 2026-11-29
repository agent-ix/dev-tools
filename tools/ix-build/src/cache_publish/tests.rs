// SPDX-License-Identifier: MIT
use super::*;

fn repository() -> Result<tempfile::TempDir> {
    let root = tempfile::tempdir()?;
    for args in [
        vec!["init", "-b", "main"],
        vec!["config", "user.email", "tests@example.invalid"],
        vec!["config", "user.name", "Tests"],
    ] {
        assert!(
            Command::new("git")
                .current_dir(root.path())
                .args(args)
                .output()?
                .status
                .success()
        );
    }
    std::fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname='example'\nversion='0.1.0'\n",
    )?;
    assert!(
        Command::new("git")
            .current_dir(root.path())
            .args(["add", "."])
            .output()?
            .status
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(root.path())
            .args(["commit", "-m", "initial"])
            .output()?
            .status
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(root.path())
            .args(["update-ref", "refs/remotes/origin/main", "HEAD"])
            .output()?
            .status
            .success()
    );
    Ok(root)
}

fn cargo() -> Vec<String> {
    vec![
        "cargo".into(),
        "+1.100.0".into(),
        "build".into(),
        "--locked".into(),
    ]
}

/// Provenance: SWM-473 AC2; real Git facts, including detached main and dirty inputs.
#[test]
fn main_identity_accepts_detached_main_and_rejects_dirty_or_untracked_inputs() -> Result<()> {
    let repo = repository()?;
    let reference = "refs/remotes/origin/main";
    let clean = source(repo.path(), &cargo(), reference)?;
    assert!(
        Command::new("git")
            .current_dir(repo.path())
            .args(["checkout", "--detach"])
            .output()?
            .status
            .success()
    );
    assert_eq!(source(repo.path(), &cargo(), reference)?, clean);
    std::fs::write(repo.path().join("untracked"), "new")?;
    assert!(source(repo.path(), &cargo(), reference).is_err());
    std::fs::remove_file(repo.path().join("untracked"))?;
    std::fs::write(repo.path().join("Cargo.toml"), "changed")?;
    assert!(source(repo.path(), &cargo(), reference).is_err());
    Ok(())
}

/// Provenance: SWM-473 AC2; a local main label cannot substitute for the configured commit.
#[test]
fn main_identity_rejects_feature_commits_missing_refs_and_external_manifests() -> Result<()> {
    let repo = repository()?;
    let reference = "refs/remotes/origin/main";
    assert!(source(repo.path(), &cargo(), "refs/remotes/missing/main").is_err());
    let outside = repository()?;
    let mut args = cargo();
    args.extend([
        "--manifest-path".into(),
        outside
            .path()
            .join("Cargo.toml")
            .to_string_lossy()
            .into_owned(),
    ]);
    assert!(source(repo.path(), &args, reference).is_err());
    assert!(
        Command::new("git")
            .current_dir(repo.path())
            .args(["commit", "--allow-empty", "-m", "local main is ahead"])
            .output()?
            .status
            .success()
    );
    assert!(source(repo.path(), &cargo(), reference).is_err());
    Ok(())
}

/// Provenance: SWM-473 AC3/4; source edits reverted to identical bytes still invalidate intent.
#[test]
fn original_source_identity_survives_serde_and_detects_reverted_edits() -> Result<()> {
    let repo = repository()?;
    let reference = "refs/remotes/origin/main";
    let first = source(repo.path(), &cargo(), reference)?;
    let bytes = serde_json::to_vec(&first)?;
    assert_eq!(serde_json::from_slice::<Source>(&bytes)?, first);
    let path = repo.path().join("Cargo.toml");
    let original = std::fs::read(&path)?;
    std::fs::write(&path, "intermediate change")?;
    std::fs::write(&path, original)?;
    assert_ne!(source(repo.path(), &cargo(), reference)?, first);
    Ok(())
}

/// Provenance: SWM-473 AC2/3; ambiguous Cargo execution is never promoted to a publisher.
#[test]
fn aliases_shells_and_directory_or_config_overrides_stay_readonly() -> Result<()> {
    let repo = repository()?;
    for args in [
        vec!["sh", "-c", "cargo build"],
        vec!["cargo", "xtask"],
        vec!["cargo", "-C", ".", "build"],
        vec!["cargo", "build", "--config", "build.rustc='different'"],
    ] {
        let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
        assert!(source(repo.path(), &args, "refs/remotes/origin/main").is_err());
    }
    Ok(())
}

/// Provenance: SWM-473 AC1/6; explicit defaults and configuration validation.
#[test]
fn publication_requires_opt_in_and_a_managed_profile() -> Result<()> {
    let policy: CachePolicy = serde_json::from_str("{}")?;
    assert_eq!(policy.publish, CachePublish::Never);
    assert!(!policy.shared_enabled());
    assert_eq!(policy.main_ref, "refs/remotes/origin/main");
    assert!(!Intent::default().captured);
    let mut config = crate::config::Config::measured_default()?;
    config.cache.publish = CachePublish::AutoMain;
    assert!(config.validate().is_err());
    config.cache.publish_config = Some("/managed/kache.toml".into());
    config.validate()?;
    config.cache.push_timeout_secs = 0;
    assert!(config.validate().is_err());
    Ok(())
}

/// Provenance: SWM-473 AC4/5; temporary stores never include caller branch entries or shards.
#[test]
fn isolated_profile_preserves_filesystem_remote_and_removes_other_store_routes() -> Result<()> {
    let root = tempfile::tempdir()?;
    let config = root.path().join("base.toml");
    std::fs::write(
        &config,
        "[cache]\nlocal_store='/old'\nreadonly_store='/branch'\n[cache.volumes]\n'/volume'='/shard'\n[cache.remote]\ntype='filesystem'\npath='/shared/cache'\n",
    )?;
    let plan = Plan {
        command: cargo(),
        cwd: root.path().into(),
        binary: "/usr/bin/false".into(),
        config,
        intent: Intent::default(),
        main_ref: "refs/remotes/origin/main".into(),
        host_allowed: true,
        timeout_secs: 1,
        work: root.path().join("work"),
        report: root.path().join("report.json"),
        lease_deadline_ms: u64::MAX,
        socket: endpoint(&root.path().join("work"))?,
    };
    let isolated = plan.isolated_config()?;
    let doc: toml_edit::DocumentMut = std::fs::read_to_string(isolated)?
        .parse()
        .map_err(|_| unavailable())?;
    assert_eq!(
        doc["cache"]["remote"]["path"].as_str(),
        Some("/shared/cache")
    );
    assert!(doc["cache"].as_table().is_some_and(|c| {
        c.get("volumes")
            .and_then(toml_edit::Item::as_table)
            .is_some_and(|v| v.is_empty())
            && c.get("readonly_store").and_then(toml_edit::Item::as_str) == Some("")
    }));
    assert_eq!(doc["cache"]["remote_readonly"].as_bool(), Some(true));
    assert_eq!(doc["cache"]["adaptive_incremental"].as_bool(), Some(false));
    Ok(())
}

/// Provenance: SWM-473 AC7; a hung probe is killed and reaped inside its bound.
#[test]
fn bounded_probe_timeout_does_not_wait_for_full_command_duration() -> Result<()> {
    let mut command = Command::new("sleep");
    command.arg("10");
    let start = Instant::now();
    assert!(capture_output(&mut command, start + Duration::from_millis(50)).is_err());
    assert!(start.elapsed() < Duration::from_secs(2));
    Ok(())
}
