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
        "[package]\nname='example'\nversion='0.1.0'\n[lib]\npath='lib.rs'\n",
    )?;
    std::fs::write(root.path().join("lib.rs"), "pub fn example() {}")?;
    std::fs::write(root.path().join(".gitignore"), "target/\n")?;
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
    for profile in [
        "[cache.remote]\npath='/shared/cache'\n",
        "[cache.remote]\ntype='s3'\npath='/shared/cache'\n",
        "[cache.remote]\ntype='filesystem'\npath='relative'\n",
    ] {
        std::fs::write(&plan.config, profile)?;
        assert!(
            plan.profile().is_err(),
            "accepted non-filesystem/ambiguous profile: {profile}"
        );
    }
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

fn git_ok(root: &Path, args: &[&str]) -> Result<()> {
    let output = Command::new("git").current_dir(root).args(args).output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn refresh_main(root: &Path) -> Result<()> {
    git_ok(root, &["add", "."])?;
    git_ok(root, &["commit", "-m", "fixture update"])?;
    git_ok(root, &["update-ref", "refs/remotes/origin/main", "HEAD"])
}

/// Provenance: SWM-473 AC2; revision expressions never substitute for exact named refs.
#[test]
fn main_ref_rejects_revision_operators_and_requires_the_existing_ref() -> Result<()> {
    let repo = repository()?;
    git_ok(repo.path(), &["commit", "--allow-empty", "-m", "new main"])?;
    git_ok(
        repo.path(),
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    )?;
    git_ok(repo.path(), &["checkout", "--detach", "HEAD~1"])?;
    let mut config = crate::config::Config::default();
    for reference in [
        "refs/remotes/origin/main~1",
        "refs/remotes/origin/main^",
        "refs/remotes/origin/main@{1}",
        "refs/remotes/origin/main..old",
        "refs/remotes//main",
        "refs/remotes/.main",
        "refs/remotes/main.lock",
        "refs/remotes/main ",
    ] {
        config.cache.main_ref = reference.into();
        assert!(
            config.validate().is_err(),
            "accepted policy ref: {reference}"
        );
        assert!(
            source(repo.path(), &cargo(), reference).is_err(),
            "accepted source ref: {reference}"
        );
    }
    assert!(source(repo.path(), &cargo(), "refs/remotes/origin/main").is_err());
    assert!(source(repo.path(), &cargo(), "refs/remotes/origin/missing").is_err());
    git_ok(
        repo.path(),
        &["checkout", "--detach", "refs/remotes/origin/main"],
    )?;
    assert!(source(repo.path(), &cargo(), "refs/remotes/origin/main").is_ok());
    Ok(())
}

/// Provenance: SWM-473 AC2; implicit Cargo lookup cannot climb out of a nested Git repository.
#[test]
fn effective_manifest_rejects_ancestor_lookup_and_symlink_escape() -> Result<()> {
    let outer = repository()?;
    let nested = outer.path().join("nested");
    std::fs::create_dir(&nested)?;
    for args in [
        vec!["init", "-b", "main"],
        vec!["config", "user.email", "tests@example.invalid"],
        vec!["config", "user.name", "Tests"],
        vec!["commit", "--allow-empty", "-m", "nested"],
        vec!["update-ref", "refs/remotes/origin/main", "HEAD"],
    ] {
        git_ok(&nested, &args)?;
    }
    assert!(source(&nested, &cargo(), "refs/remotes/origin/main").is_err());
    let mut explicit = cargo();
    explicit.extend(["--manifest-path".into(), "../Cargo.toml".into()]);
    assert!(source(&nested, &explicit, "refs/remotes/origin/main").is_err());
    std::os::unix::fs::symlink(outer.path().join("Cargo.toml"), nested.join("Cargo.toml"))?;
    refresh_main(&nested)?;
    assert!(source(&nested, &cargo(), "refs/remotes/origin/main").is_err());
    Ok(())
}

/// Provenance: SWM-473 AC2/3; package and workspace manifests are canonical persisted source identities.
#[test]
fn workspace_identity_rejects_external_workspace_and_changes_after_capture() -> Result<()> {
    let repo = repository()?;
    std::fs::write(
        repo.path().join("Cargo.toml"),
        "[workspace]\nmembers=['member']\nresolver='3'\n",
    )?;
    let member = repo.path().join("member");
    std::fs::create_dir(&member)?;
    std::fs::write(
        member.join("Cargo.toml"),
        "[package]\nname='member'\nversion='0.1.0'\n[lib]\npath='lib.rs'\n",
    )?;
    std::fs::write(member.join("lib.rs"), "pub fn member() {}")?;
    refresh_main(repo.path())?;
    let expected = source(&member, &cargo(), "refs/remotes/origin/main")?;
    assert_eq!(expected.manifest, Some(member.join("Cargo.toml")));
    assert_eq!(
        expected.workspace_manifest,
        Some(repo.path().join("Cargo.toml"))
    );
    let restored: Source = serde_json::from_slice(&serde_json::to_vec(&expected)?)?;
    assert_eq!(restored, expected);
    let mut missing = serde_json::to_value(&expected)?;
    missing
        .as_object_mut()
        .ok_or_else(unavailable)?
        .remove("manifest");
    let old: Source = serde_json::from_value(missing)?;
    assert!(old.manifest.is_none());
    // Adding a new nearer manifest changes resolution while preserving the root/workspace.
    let sub = member.join("sub");
    std::fs::create_dir(&sub)?;
    assert_eq!(
        source(&sub, &cargo(), "refs/remotes/origin/main")?,
        expected
    );
    std::fs::write(sub.join("Cargo.toml"), "[workspace]\n")?;
    assert!(source(&sub, &cargo(), "refs/remotes/origin/main").is_err());
    let external = tempfile::tempdir()?;
    std::fs::write(
        external.path().join("Cargo.toml"),
        "[workspace]\nmembers=[]\n",
    )?;
    let manifest = format!(
        "[package]\nname='member'\nversion='0.1.0'\nworkspace={}\n[lib]\npath='lib.rs'\n",
        serde_json::to_string(&external.path())?
    );
    std::fs::write(member.join("Cargo.toml"), manifest)?;
    refresh_main(repo.path())?;
    assert!(source(&member, &cargo(), "refs/remotes/origin/main").is_err());
    Ok(())
}

/// Provenance: SWM-473 AC5; dependency sync is denied under any Cargo ancestor.
#[test]
fn dependency_push_requires_manifest_free_ancestor_chain() -> Result<()> {
    let root = tempfile::tempdir()?;
    let nested = root.path().join("one/two");
    std::fs::create_dir_all(&nested)?;
    require_manifest_free(&nested)?;
    std::fs::write(root.path().join("Cargo.toml"), "[workspace]")?;
    assert!(require_manifest_free(&nested).is_err());
    Ok(())
}

/// Provenance: SWM-473 AC6; clock failure and exhausted budgets skip optional work.
#[test]
fn publication_bookkeeping_clock_errors_never_authorize_push() {
    assert!(!publication_budget(u64::MAX, Err(unavailable())));
    assert!(!publication_budget(20_000, Ok(8_000)));
    assert!(!publication_budget(20_000, Ok(30_000)));
    assert!(publication_budget(20_001, Ok(8_000)));
}

/// Provenance: SWM-473 AC7; timeout and output overflow kill and reap the probe child.
#[test]
fn bounded_probe_reaps_children_for_deadline_and_output_overflow() -> Result<()> {
    let root = tempfile::tempdir()?;
    for (name, script, duration) in [
        (
            "timeout",
            "printf '%s' $$ > \"$1\"; exec sleep 10",
            Duration::from_millis(100),
        ),
        (
            "stdout",
            "printf '%s' $$ > \"$1\"; exec head -c 2097152 /dev/zero",
            PROBE_TIMEOUT,
        ),
        (
            "stderr",
            "printf '%s' $$ > \"$1\"; exec head -c 2097152 /dev/zero >&2",
            PROBE_TIMEOUT,
        ),
    ] {
        let pid_file = root.path().join(name);
        let mut command = Command::new("sh");
        command.args(["-c", script, "probe"]).arg(&pid_file);
        assert!(
            capture_output(&mut command, Instant::now() + duration).is_err(),
            "{name}"
        );
        let pid: i32 = std::fs::read_to_string(pid_file)?
            .parse()
            .map_err(|_| unavailable())?;
        assert_eq!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
            Err(nix::errno::Errno::ESRCH),
            "unreaped probe: {name}"
        );
    }
    Ok(())
}

/// Provenance: SWM-473 AC7; early terminal cleanup removes only an owned empty endpoint.
#[test]
fn early_cleanup_removes_empty_endpoint_without_touching_active_socket_directory() -> Result<()> {
    let root = tempfile::tempdir()?;
    let work = root.path().join("cache-publish/r1");
    let socket = endpoint(&work)?;
    let socket_dir = socket.parent().ok_or_else(unavailable)?;
    remove_empty_endpoint(&work);
    assert!(!socket_dir.exists());
    let socket = endpoint(&work)?;
    let listener = std::os::unix::net::UnixListener::bind(&socket)?;
    remove_empty_endpoint(&work);
    assert!(socket.exists());
    drop(listener);
    std::fs::remove_file(socket)?;
    remove_empty_endpoint(&work);
    assert!(!socket_dir.exists());
    Ok(())
}

/// Provenance: SWM-473 AC1/9; old policy writers omit defaults and relative profile paths use the policy directory.
#[test]
fn publication_defaults_serialize_compatibly_and_profile_paths_follow_policy() -> Result<()> {
    let defaults = serde_json::to_value(CachePolicy::default())?;
    for name in [
        "publish",
        "publish_config",
        "main_ref",
        "publisher_hosts",
        "push_timeout_secs",
    ] {
        assert!(
            defaults.get(name).is_none(),
            "new default field exposed to old policy reader: {name}"
        );
    }
    let root = tempfile::tempdir()?;
    let config = crate::config::Config::from_slice(&root.path().join("policy.json"),
        br#"{"cache":{"mode":"shared","publish":"auto_main","publish_config":"profile.toml","publisher_hosts":["producer"]}}"#)?;
    assert_eq!(
        config.cache.publish_config,
        Some(root.path().join("profile.toml"))
    );
    assert_eq!(config.cache.publisher_hosts, vec!["producer"]);
    assert_eq!(config.cache.push_timeout_secs, 60);
    Ok(())
}
