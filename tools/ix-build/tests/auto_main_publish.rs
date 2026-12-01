// SPDX-License-Identifier: MIT
//! Opt-in acceptance against real Git, Cargo and kache's filesystem backend.
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct Case {
    root: tempfile::TempDir,
    cargo: PathBuf,
    kache: PathBuf,
    repo: PathBuf,
    state: PathBuf,
    policy: PathBuf,
    remote: PathBuf,
}

impl Case {
    fn new() -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let cargo = PathBuf::from(
            std::env::var_os("IX_BUILD_REAL_CARGO").ok_or("IX_BUILD_REAL_CARGO required")?,
        );
        let kache = PathBuf::from(
            std::env::var_os("IX_BUILD_REAL_KACHE").ok_or("IX_BUILD_REAL_KACHE required")?,
        );
        let repo = root.path().join("repo");
        let state = root.path().join("state");
        let policy = root.path().join("policy.json");
        let remote = root.path().join("remote");
        std::fs::create_dir_all(repo.join("app/src"))?;
        std::fs::create_dir_all(repo.join("dep/src"))?;
        std::fs::create_dir(&remote)?;
        std::fs::write(
            repo.join("Cargo.toml"),
            "[workspace]\nmembers=['app']\nexclude=['dep']\nresolver='3'\n",
        )?;
        std::fs::write(
            repo.join("rust-toolchain.toml"),
            "[toolchain]\nchannel='1.100.0'\nprofile='minimal'\n",
        )?;
        std::fs::write(
            repo.join("Cargo.lock"),
            "version = 4\n[[package]]\nname = 'auto_main_fixture'\nversion = '0.1.0'\ndependencies = ['cache_dep']\n[[package]]\nname = 'cache_dep'\nversion = '0.1.0'\n",
        )?;
        std::fs::write(
            repo.join("dep/Cargo.toml"),
            "[package]\nname='cache_dep'\nversion='0.1.0'\nedition='2024'\n",
        )?;
        std::fs::write(
            repo.join("dep/src/lib.rs"),
            "pub fn value() -> u64 { 23 }\n",
        )?;
        std::fs::write(
            repo.join("app/Cargo.toml"),
            "[package]\nname='auto_main_fixture'\nversion='0.1.0'\nedition='2024'\n[dependencies]\ncache_dep={path='../dep'}\n",
        )?;
        std::fs::write(
            repo.join("app/src/lib.rs"),
            "pub fn answer() -> u64 { cache_dep::value() }\n",
        )?;
        let config = root.path().join("kache.toml");
        std::fs::write(
            &config,
            format!(
                "[cache]\nlocal_store={}\nlocal_only=false\n[cache.remote]\ntype='filesystem'\npath={}\nprefix='test'\n",
                json!(root.path().join("reader-cache")),
                json!(remote)
            ),
        )?;
        std::fs::write(
            &policy,
            serde_json::to_vec_pretty(&json!({
                "host":"auto-main-test", "disk_path":root.path(), "maximum_load":1000000,
                "capacity_units":4, "maximum_units":4, "hold_ms":30000, "memory_reserve_bytes":0, "disk_reserve_bytes":0,
                "memory_admission":"live_available", "memory_per_unit_bytes":1,
                "target_root":null, "max_bytes":null, "real_cargo":cargo,
                "cache":{"mode":"shared", "executable":kache, "publish":"auto_main", "publish_config":config}
            }))?,
        )?;
        let case = Self {
            root,
            cargo,
            kache,
            repo,
            state,
            policy,
            remote,
        };
        case.git(&["init", "-b", "main"])?;
        case.git(&["config", "user.email", "tests@example.invalid"])?;
        case.git(&["config", "user.name", "Tests"])?;
        case.git(&["add", "."])?;
        case.git(&["commit", "-m", "initial"])?;
        case.git(&["update-ref", "refs/remotes/origin/main", "HEAD"])?;
        Ok(case)
    }

    fn git(&self, args: &[&str]) -> TestResult {
        let output = Command::new("git")
            .current_dir(&self.repo)
            .args(args)
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    fn base_command(&self, executable: &Path) -> Command {
        let mut command = Command::new(executable);
        command.current_dir(&self.repo);
        for key in [
            "IX_BUILD_LEASE",
            "LOCKED_BUILD_LEASE",
            "IX_BUILD_STATE",
            "LOCKED_BUILD_STATE",
            "IX_BUILD_CONFIG",
            "LOCKED_BUILD_CONFIG",
            "KACHE_LOCAL_ONLY",
            "KACHE_REMOTE_READONLY",
            "KACHE_CONFIG",
            "KACHE_CACHE_DIR",
            "KACHE_RUNTIME_DIR",
            "KACHE_SOCKET_PATH",
            "CARGO_TARGET_DIR",
            "CARGO_INCREMENTAL",
            "CARGO_BUILD_JOBS",
            "RUST_TEST_THREADS",
            "RUSTC_WRAPPER",
        ] {
            command.env_remove(key);
        }
        command
    }

    fn command(&self) -> Command {
        let mut command = self.base_command(Path::new(env!("CARGO_BIN_EXE_ix-build")));
        command
            .arg("--state")
            .arg(&self.state)
            .arg("--config")
            .arg(&self.policy);
        command
    }

    fn shim(&self) -> TestResult<Command> {
        let directory = self.root.path().join("shim");
        std::fs::create_dir_all(&directory)?;
        let path = directory.join("cargo");
        if !path.exists() {
            std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_ix-build"), &path)?;
        }
        let mut command = self.base_command(&path);
        command
            .env("IX_BUILD_STATE", &self.state)
            .env("IX_BUILD_CONFIG", &self.policy)
            .env("IX_BUILD_OWNER", "acceptance-shim")
            .env("IX_BUILD_CLASS", "block")
            .env("IX_BUILD_TICKET", "SWM-473");
        Ok(command)
    }

    fn build_command(&self, name: &str) -> Command {
        let mut command = self.command();
        command
            .args([
                "run",
                "--owner",
                "acceptance",
                "--ticket",
                "SWM-473",
                "--class",
                "point",
                "--",
            ])
            .arg(&self.cargo)
            .args(["build", "--locked", "-j", "4", "-vv"])
            .env("CARGO_TARGET_DIR", self.root.path().join(name));
        command
    }

    fn build(&self, name: &str) -> TestResult<Output> {
        Ok(self.build_command(name).output()?)
    }

    fn update_policy(&self, update: impl FnOnce(&mut Value)) -> TestResult {
        let mut policy: Value = serde_json::from_slice(&std::fs::read(&self.policy)?)?;
        update(&mut policy);
        std::fs::write(&self.policy, serde_json::to_vec(&policy)?)?;
        Ok(())
    }

    fn request(&self) -> TestResult<Value> {
        let output = self.command().arg("status").output()?;
        assert!(output.status.success());
        let report: Value = serde_json::from_slice(&output.stdout)?;
        Ok(report["requests"]
            .as_array()
            .and_then(|rs| rs.last())
            .ok_or("request missing")?
            .clone())
    }

    fn diagnostics(&self) -> String {
        self.request()
            .ok()
            .and_then(|r| r["request_id"].as_str().map(str::to_owned))
            .and_then(|id| {
                std::fs::read_to_string(self.state.join(format!("{id}.worker.stderr"))).ok()
            })
            .unwrap_or_default()
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        for group in ["cache-readers", "cache-publish"] {
            let Ok(entries) = std::fs::read_dir(self.state.join(group)) else {
                continue;
            };
            for entry in entries.flatten() {
                let config = entry.path().join("kache.toml");
                if config.is_file() {
                    let Ok(socket) = std::fs::read_to_string(config.with_extension("socket"))
                    else {
                        continue;
                    };
                    let _ = Command::new(&self.kache)
                        .env("KACHE_CONFIG", config)
                        .env_remove("KACHE_CACHE_DIR")
                        .env_remove("KACHE_RUNTIME_DIR")
                        .env("KACHE_SOCKET_PATH", &socket)
                        .env("KACHE_REMOTE_READONLY", "1")
                        .args(["daemon", "stop"])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status();
                    if let Some(directory) = Path::new(&socket).parent() {
                        let _ = std::fs::remove_dir(directory);
                    }
                }
            }
        }
    }
}

fn packs(path: &Path) -> TestResult<usize> {
    if !path.exists() {
        return Ok(0);
    }
    let mut count = 0;
    for e in std::fs::read_dir(path)? {
        let p = e?.path();
        if p.is_dir() {
            count += packs(&p)?;
        } else if p.to_string_lossy().ends_with(".tar.zst") {
            count += 1;
        }
    }
    Ok(count)
}

/// Provenance: SWM-473 AC2/4/5/6/8; real dependency packs and a branch consumer.
#[test]
#[ignore = "requires IX_BUILD_REAL_KACHE and IX_BUILD_REAL_CARGO; filesystem only"]
fn real_main_push_includes_dependencies_and_feature_builds_stay_readonly() -> TestResult {
    let case = Case::new()?;
    let built = case.build("main-target")?;
    assert!(
        built.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&built.stderr),
        case.diagnostics()
    );
    let main = case.request()?;
    let main_diagnostics = case.diagnostics();
    assert_eq!(
        main["cache_publication"]["status"],
        "published",
        "{}",
        case.diagnostics()
    );
    assert!(
        packs(&case.remote.join("test/v3/packs/cache_dep"))? > 0,
        "{}",
        case.diagnostics()
    );
    let published = packs(&case.remote)?;
    assert!(published >= 2);
    case.git(&["checkout", "-b", "feature"])?;
    std::fs::write(
        case.repo.join("app/src/lib.rs"),
        "pub fn answer() -> u64 { cache_dep::value() + 1 }\n",
    )?;
    case.git(&["add", "."])?;
    case.git(&["commit", "-m", "feature"])?;
    assert!(
        case.build("feature-target")?.status.success(),
        "{}",
        case.diagnostics()
    );
    assert_eq!(case.request()?["cache_publication"]["status"], "skipped");
    assert_eq!(packs(&case.remote)?, published);
    let mut events = String::new();
    for entry in std::fs::read_dir(case.state.join("cache-readers"))? {
        let cache = entry?.path().join("runtime/events.jsonl");
        if cache.is_file() {
            events.push_str(&std::fs::read_to_string(cache)?);
        }
    }
    assert!(
        events
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .any(
                |e| (e["result"] == "remote_hit" || e["result"] == "prefetch_hit")
                    && e["crate_name"] == "cache_dep"
            ),
        "branch did not reuse main dependency: {events}\nMAIN: {main_diagnostics}"
    );
    Ok(())
}

/// Provenance: SWM-473 AC2/4/6; dirty or unsuccessful main builds never publish.
#[test]
#[ignore = "requires IX_BUILD_REAL_KACHE and IX_BUILD_REAL_CARGO; filesystem only"]
fn real_dirty_and_failed_main_requests_do_not_write_the_remote() -> TestResult {
    let case = Case::new()?;
    std::fs::write(
        case.repo.join("app/src/lib.rs"),
        "pub fn answer() -> u64 { 24 }\n",
    )?;
    assert!(
        case.build("dirty-target")?.status.success(),
        "{}",
        case.diagnostics()
    );
    assert_eq!(case.request()?["cache_publication"]["status"], "skipped");
    assert_eq!(packs(&case.remote)?, 0);
    std::fs::write(case.repo.join("app/src/lib.rs"), "this is not Rust\n")?;
    case.git(&["add", "."])?;
    case.git(&["commit", "-m", "broken main"])?;
    case.git(&["update-ref", "refs/remotes/origin/main", "HEAD"])?;
    assert!(!case.build("failed-target")?.status.success());
    let result = case.request()?;
    assert_eq!(
        result["cache_publication"]["reason"],
        "build_failed",
        "{}",
        case.diagnostics()
    );
    assert_eq!(packs(&case.remote)?, 0);
    Ok(())
}

/// Provenance: SWM-473 AC3/6; queue recovery cannot erase restrictive caller intent.
#[test]
#[ignore = "requires IX_BUILD_REAL_KACHE and IX_BUILD_REAL_CARGO; filesystem only"]
fn real_caller_local_readonly_and_incremental_requests_never_publish() -> TestResult {
    let case = Case::new()?;
    for (name, key, value) in [
        ("local", "KACHE_LOCAL_ONLY", "1"),
        ("readonly", "KACHE_REMOTE_READONLY", "true"),
        ("incremental", "CARGO_INCREMENTAL", "1"),
    ] {
        let output = case
            .command()
            .args([
                "run",
                "--owner",
                "acceptance",
                "--ticket",
                "SWM-473",
                "--class",
                "point",
                "--",
            ])
            .arg(&case.cargo)
            .args(["build", "--locked", "-j", "4"])
            .env("CARGO_TARGET_DIR", case.root.path().join(name))
            .env(key, value)
            .output()?;
        assert!(output.status.success(), "{}", case.diagnostics());
        assert_eq!(case.request()?["cache_publication"]["status"], "skipped");
        assert_eq!(packs(&case.remote)?, 0);
    }
    case.update_policy(|policy| {
        policy["cache"]["publisher_hosts"] = json!(["another-host"]);
    })?;
    assert!(
        case.build("unselected-host-target")?.status.success(),
        "{}",
        case.diagnostics()
    );
    assert_eq!(case.request()?["cache_publication"]["status"], "skipped");
    assert_eq!(packs(&case.remote)?, 0);
    Ok(())
}

/// Provenance: SWM-473 AC3; a checkout changed while queued never becomes a publisher.
#[test]
#[ignore = "requires IX_BUILD_REAL_KACHE and IX_BUILD_REAL_CARGO; filesystem only"]
fn real_queued_source_change_is_revalidated_before_build() -> TestResult {
    let case = Case::new()?;
    assert!(
        case.command()
            .args(["queue", "pause"])
            .output()?
            .status
            .success()
    );
    let mut caller = case
        .command()
        .args([
            "run",
            "--owner",
            "acceptance",
            "--ticket",
            "SWM-473",
            "--class",
            "point",
            "--",
        ])
        .arg(&case.cargo)
        .args(["build", "--locked", "-j", "4"])
        .env("CARGO_TARGET_DIR", case.root.path().join("queued-target"))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if case.request().ok().is_some_and(|r| r["state"] == "queued") {
            break;
        }
        if std::time::Instant::now() >= deadline {
            let _ = caller.kill();
            let _ = caller.wait();
            return Err("request did not queue".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    case.git(&["checkout", "-b", "changed-while-queued"])?;
    std::fs::write(
        case.repo.join("app/src/lib.rs"),
        "pub fn answer() -> u64 { 42 }\n",
    )?;
    case.git(&["add", "."])?;
    case.git(&["commit", "-m", "queued edit"])?;
    assert!(
        case.command()
            .args(["queue", "resume"])
            .output()?
            .status
            .success()
    );
    assert!(caller.wait()?.success(), "{}", case.diagnostics());
    assert_eq!(case.request()?["cache_publication"]["status"], "skipped");
    assert_eq!(packs(&case.remote)?, 0);
    Ok(())
}

/// Provenance: SWM-473 AC4; a successful build that edits tracked source is not published.
#[test]
#[ignore = "requires IX_BUILD_REAL_KACHE and IX_BUILD_REAL_CARGO; filesystem only"]
fn real_source_change_during_successful_build_prevents_publication() -> TestResult {
    let case = Case::new()?;
    std::fs::write(
        case.repo.join("app/build.rs"),
        r#"fn main() {
        let root = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        std::fs::write(std::path::Path::new(&root).join("src/lib.rs"), "pub fn answer() -> u64 { 100 }\n").unwrap();
    }"#,
    )?;
    case.git(&["add", "."])?;
    case.git(&["commit", "-m", "source-writing build"])?;
    case.git(&["update-ref", "refs/remotes/origin/main", "HEAD"])?;
    assert!(
        case.build("source-change-target")?.status.success(),
        "{}",
        case.diagnostics()
    );
    assert_eq!(
        case.request()?["cache_publication"]["reason"],
        "source_changed"
    );
    assert_eq!(packs(&case.remote)?, 0);
    Ok(())
}

/// Provenance: SWM-473 AC4/7; cancellation leaves no request cache and no remote packs.
#[test]
#[ignore = "requires IX_BUILD_REAL_KACHE and IX_BUILD_REAL_CARGO; filesystem only"]
fn real_cancelled_build_is_cleaned_without_publication() -> TestResult {
    let case = Case::new()?;
    std::fs::write(
        case.repo.join("app/build.rs"),
        "fn main() { std::thread::sleep(std::time::Duration::from_secs(30)); }\n",
    )?;
    case.git(&["add", "."])?;
    case.git(&["commit", "-m", "slow build"])?;
    case.git(&["update-ref", "refs/remotes/origin/main", "HEAD"])?;
    let mut caller = case
        .command()
        .args([
            "run",
            "--owner",
            "acceptance",
            "--ticket",
            "SWM-473",
            "--class",
            "point",
            "--",
        ])
        .arg(&case.cargo)
        .args(["build", "--locked", "-j", "4"])
        .env(
            "CARGO_TARGET_DIR",
            case.root.path().join("cancelled-target"),
        )
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let id = loop {
        if let Ok(request) = case.request()
            && request["cache_publication"]["status"] == "pending"
        {
            break request["request_id"]
                .as_str()
                .ok_or("request id")?
                .to_owned();
        }
        if std::time::Instant::now() >= deadline {
            let _ = caller.kill();
            let _ = caller.wait();
            return Err("request did not start".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert!(
        case.command()
            .args(["cancel", &id])
            .output()?
            .status
            .success()
    );
    assert!(!caller.wait()?.success());
    assert_eq!(packs(&case.remote)?, 0);
    let work = case.state.join("cache-publish").join(id);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while work.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(!work.exists(), "cancelled request retained its cache");
    Ok(())
}

/// Provenance: SWM-473 AC3/5/8; the real Cargo shim publishes the same clean main dependency packs.
#[test]
#[ignore = "requires IX_BUILD_REAL_KACHE and IX_BUILD_REAL_CARGO; filesystem only"]
fn real_cargo_shim_publishes_main_and_preserves_incremental_restriction() -> TestResult {
    let case = Case::new()?;
    let output = case
        .shim()?
        .args(["build", "--locked", "-j", "4"])
        .env("CARGO_TARGET_DIR", case.root.path().join("shim-target"))
        .output()?;
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stderr),
        case.diagnostics()
    );
    assert_eq!(
        case.request()?["cache_publication"]["status"],
        "published",
        "{}",
        case.diagnostics()
    );
    assert!(packs(&case.remote.join("test/v3/packs/cache_dep"))? > 0);
    let before = packs(&case.remote)?;
    case.update_policy(|policy| {
        policy["cargo_incremental"] = json!(false);
    })?;
    let output = case
        .shim()?
        .args(["build", "--locked", "-j", "4"])
        .env(
            "CARGO_TARGET_DIR",
            case.root.path().join("shim-incremental-target"),
        )
        .env("CARGO_INCREMENTAL", "1")
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(case.request()?["cache_publication"]["status"], "skipped");
    assert_eq!(packs(&case.remote)?, before);
    Ok(())
}

/// Provenance: SWM-473 AC2/3; default lookup above a clean nested repository never gains publication rights.
#[test]
#[ignore = "requires IX_BUILD_REAL_KACHE and IX_BUILD_REAL_CARGO; filesystem only"]
fn real_direct_and_shim_reject_manifest_outside_clean_nested_repository() -> TestResult {
    let case = Case::new()?;
    let nested = case.repo.join("nested");
    std::fs::create_dir(&nested)?;
    for args in [
        vec!["init", "-b", "main"],
        vec!["config", "user.email", "tests@example.invalid"],
        vec!["config", "user.name", "Tests"],
        vec!["commit", "--allow-empty", "-m", "nested"],
        vec!["update-ref", "refs/remotes/origin/main", "HEAD"],
    ] {
        assert!(
            Command::new("git")
                .current_dir(&nested)
                .args(args)
                .output()?
                .status
                .success()
        );
    }
    let direct = case
        .build_command("nested-direct-target")
        .current_dir(&nested)
        .output()?;
    assert!(
        direct.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&direct.stderr),
        case.diagnostics()
    );
    assert_eq!(case.request()?["cache_publication"]["status"], "skipped");
    assert_eq!(packs(&case.remote)?, 0);
    let shim = case
        .shim()?
        .current_dir(&nested)
        .args(["build", "--locked", "-j", "4"])
        .env(
            "CARGO_TARGET_DIR",
            case.root.path().join("nested-shim-target"),
        )
        .output()?;
    assert!(
        shim.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&shim.stderr),
        case.diagnostics()
    );
    assert_eq!(case.request()?["cache_publication"]["status"], "skipped");
    assert_eq!(packs(&case.remote)?, 0);
    Ok(())
}

/// Provenance: SWM-473 AC6/7; invalid profiles and failed filesystem pushes preserve successful Cargo.
#[test]
#[ignore = "requires IX_BUILD_REAL_KACHE and IX_BUILD_REAL_CARGO; filesystem only"]
fn real_profile_and_push_failures_preserve_successful_build_result() -> TestResult {
    let case = Case::new()?;
    std::fs::write(case.root.path().join("kache.toml"), "not a TOML profile [")?;
    let output = case.build("invalid-profile-target")?;
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stderr),
        case.diagnostics()
    );
    assert_eq!(
        case.request()?["cache_publication"]["reason"],
        "config_unavailable"
    );
    assert_eq!(packs(&case.remote)?, 0);
    // A regular file cannot serve as a filesystem remote directory.
    let blocked = case.root.path().join("blocked-remote");
    std::fs::write(&blocked, "file")?;
    let profile = format!(
        "[cache]\nlocal_store={}\nlocal_only=false\n[cache.remote]\ntype='filesystem'\npath={}\nprefix='test'\n",
        json!(case.root.path().join("reader-cache")),
        json!(blocked)
    );
    std::fs::write(case.root.path().join("kache.toml"), profile)?;
    let output = case.build("failed-push-target")?;
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stderr),
        case.diagnostics()
    );
    assert_eq!(
        case.request()?["cache_publication"]["status"],
        "failed",
        "{}",
        case.diagnostics()
    );
    assert_eq!(
        case.request()?["cache_publication"]["reason"],
        "push_unavailable"
    );
    assert_eq!(packs(&case.remote)?, 0);
    case.update_policy(|policy| {
        policy["cache"]["executable"] = json!(case.root.path().join("missing-kache"));
    })?;
    let output = case.build("missing-wrapper-target")?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        case.request()?["cache_publication"]["reason"],
        "wrapper_unavailable"
    );
    Ok(())
}

/// Provenance: SWM-473 AC4/7/8; an overlapping read-only request cannot share a publisher store or daemon.
#[test]
#[ignore = "requires IX_BUILD_REAL_KACHE and IX_BUILD_REAL_CARGO; filesystem only"]
fn real_concurrent_publisher_and_reader_keep_separate_runtimes() -> TestResult {
    let case = Case::new()?;
    let ready = case.root.path().join("publisher-ready");
    let release = case.root.path().join("publisher-release");
    let script = r#"fn main() {
        if std::env::var_os("PAUSE_PUBLICATION_TEST").is_some() {
            std::fs::write(std::env::var_os("PUBLICATION_READY").unwrap(), "ready").unwrap();
            let release = std::path::PathBuf::from(std::env::var_os("PUBLICATION_RELEASE").unwrap());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while !release.exists() {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }"#;
    std::fs::write(case.repo.join("app/build.rs"), script)?;
    case.git(&["add", "."])?;
    case.git(&["commit", "-m", "controllable main"])?;
    case.git(&["update-ref", "refs/remotes/origin/main", "HEAD"])?;
    let mut publisher = case
        .build_command("concurrent-publisher")
        .env("PAUSE_PUBLICATION_TEST", "1")
        .env("PUBLICATION_READY", &ready)
        .env("PUBLICATION_RELEASE", &release)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !ready.exists() {
        if std::time::Instant::now() >= deadline {
            let _ = publisher.kill();
            let _ = publisher.wait();
            return Err("publisher did not reach build barrier".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let publishing = case.request()?;
    assert_eq!(publishing["cache_publication"]["status"], "pending");
    let id = publishing["request_id"].as_str().ok_or("publisher id")?;
    let work = case.state.join("cache-publish").join(id);
    let publisher_socket = std::fs::read_to_string(work.join("kache.socket"))?;
    let reader = case
        .build_command("concurrent-reader")
        .env("KACHE_REMOTE_READONLY", "1")
        .output()?;
    // Always release the publisher even when the reader failed.
    std::fs::write(&release, "continue")?;
    assert!(publisher.wait()?.success(), "publisher failed");
    assert!(
        reader.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&reader.stderr),
        case.diagnostics()
    );
    assert_eq!(case.request()?["cache_publication"]["status"], "skipped");
    let publication: Value = serde_json::from_slice(&std::fs::read(
        case.state.join(format!("{id}.cache-publication.json")),
    )?)?;
    assert_eq!(publication["status"], "published");
    assert!(packs(&case.remote.join("test/v3/packs/cache_dep"))? > 0);
    for entry in std::fs::read_dir(case.state.join("cache-readers"))? {
        let config = entry?.path().join("kache.toml");
        let doc: toml_edit::DocumentMut = std::fs::read_to_string(&config)?.parse()?;
        assert_eq!(doc["cache"]["remote_readonly"].as_bool(), Some(true));
        assert_ne!(
            std::fs::read_to_string(config.with_extension("socket"))?,
            publisher_socket
        );
        assert_ne!(
            doc["cache"]["local_store"].as_str(),
            work.join("store").to_str()
        );
    }
    assert!(!work.exists(), "publisher retained its private store");
    Ok(())
}

/// Provenance: SWM-473 AC3/6/8; restrictive intent survives a real queued-worker restart.
#[test]
#[ignore = "requires IX_BUILD_REAL_KACHE and IX_BUILD_REAL_CARGO; filesystem only"]
fn real_recovered_queued_request_preserves_caller_restrictions() -> TestResult {
    let case = Case::new()?;
    // Capacity zero leaves supervisors running; an operator hold suppresses their launch.
    case.update_policy(|policy| {
        policy["capacity_units"] = json!(0);
    })?;
    let mut caller = case
        .build_command("recovered-target")
        .env("KACHE_LOCAL_ONLY", "1")
        .env("KACHE_REMOTE_READONLY", "1")
        .env("CARGO_INCREMENTAL", "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let worker = loop {
        let state = std::fs::read(case.state.join("state.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        if let Some(state) = state.as_ref()
            && let Some(id) = state["requests"][0]["id"].as_str()
            && let Ok(bytes) = std::fs::read(case.state.join(format!("{id}.launch.json")))
            && let Ok(claim) = serde_json::from_slice::<Value>(&bytes)
            && claim["worker"] == state["requests"][0]["worker"]
            && let Some(worker) = claim["worker"]["pid"].as_u64()
        {
            break worker;
        }
        if std::time::Instant::now() >= deadline {
            let _ = caller.kill();
            let _ = caller.wait();
            return Err("queued worker missing".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(i32::try_from(worker)?),
        nix::sys::signal::Signal::SIGKILL,
    )?;
    loop {
        let state: Value = serde_json::from_slice(&std::fs::read(case.state.join("state.json"))?)?;
        if state["requests"][0]["worker"]["pid"]
            .as_u64()
            .is_some_and(|pid| pid != worker)
        {
            break;
        }
        if std::time::Instant::now() >= deadline {
            let _ = caller.kill();
            let _ = caller.wait();
            return Err("queued worker did not recover".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    case.update_policy(|policy| {
        policy["capacity_units"] = json!(4);
    })?;
    assert!(caller.wait()?.success(), "{}", case.diagnostics());
    assert_eq!(case.request()?["cache_publication"]["status"], "skipped");
    assert_eq!(packs(&case.remote)?, 0);
    let request = case.request()?;
    let id = request["request_id"].as_str().ok_or("request id")?;
    let plan: Value = serde_json::from_slice(&std::fs::read(
        case.state.join(format!("{id}.cache-plan.json")),
    )?)?;
    for restriction in ["recorded", "local_only", "read_only", "incremental"] {
        assert_eq!(
            plan["intent"][restriction], true,
            "recovered request lost {restriction}"
        );
    }
    Ok(())
}

fn boundary_fixture(directory: &Path, name: &str) -> TestResult<PathBuf> {
    let source = std::env::var_os("IX_BUILD_KACHE_WRAPPER_FIXTURE")
        .ok_or("IX_BUILD_KACHE_WRAPPER_FIXTURE required")?;
    std::fs::create_dir_all(directory)?;
    let path = directory.join(name);
    std::fs::copy(source, &path)?;
    Ok(path)
}

fn assert_fixture_process_absent(directory: &Path, name: &str) -> TestResult {
    let pid: i32 = std::fs::read_to_string(directory.join(name))?.parse()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        if nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None)
            == Err(nix::errno::Errno::ESRCH)
        {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!("fixture process {name} pid={pid} survived").into());
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Provenance: SWM-473 AC6/7; accepted large argv bypasses the bounded optional helper and executes exactly once.
#[test]
#[ignore = "filesystem acceptance; requires real kache/cargo and IX_BUILD_KACHE_WRAPPER_FIXTURE"]
fn real_oversized_publication_plan_preserves_original_command_and_exit() -> TestResult {
    let case = Case::new()?;
    let program = boundary_fixture(case.root.path(), "probe-command")?;
    for code in [0, 23] {
        let marker = case.root.path().join(format!("large-command-{code}"));
        let mut command = case.command();
        command
            .args(["run", "--class", "block", "--ticket", "SWM-473", "--"])
            .arg(&program)
            .arg(&marker)
            .arg(code.to_string())
            .args(vec!["x".repeat(20_000); 64]);
        let output = command.output()?;
        assert_eq!(
            output.status.code(),
            Some(code),
            "{}\n{}",
            String::from_utf8_lossy(&output.stderr),
            case.diagnostics()
        );
        assert_eq!(std::fs::read_to_string(marker)?, "66");
        let request = case.request()?;
        assert_eq!(request["cache_publication"]["status"], "skipped");
        assert_eq!(request["cache_publication"]["reason"], "plan_too_large");
        let id = request["request_id"].as_str().ok_or("request id")?;
        assert!(!case.state.join(format!("{id}.cache-plan.json")).exists());
    }
    Ok(())
}

/// Provenance: SWM-473 AC7; actual pre-enqueue source probes reap descendants on deadline, error and output overflow.
#[test]
#[ignore = "filesystem acceptance; requires real kache/cargo and IX_BUILD_KACHE_WRAPPER_FIXTURE"]
fn real_source_probe_timeout_error_and_overflow_reap_descendants() -> TestResult {
    for scenario in ["probe-timeout", "probe-error", "probe-overflow"] {
        let case = Case::new()?;
        let directory = case.root.path().join(scenario);
        boundary_fixture(&directory, "git")?;
        let mut paths = vec![directory.clone()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").ok_or("PATH")?,
        ));
        let output = case
            .build_command(scenario)
            .env("PATH", std::env::join_paths(paths)?)
            .output()?;
        assert!(
            output.status.success(),
            "{scenario}: {}\n{}",
            String::from_utf8_lossy(&output.stderr),
            case.diagnostics()
        );
        assert_fixture_process_absent(&directory, "descendant.pid")?;
        assert_fixture_process_absent(&directory, "guardian.pid")?;
        assert_eq!(case.request()?["cache_publication"]["status"], "skipped");
        assert_eq!(packs(&case.remote)?, 0);
    }
    Ok(())
}

/// Provenance: SWM-473 AC7; forced original-lease cancellation also stops/reaps a separated probe and guardian.
#[test]
#[ignore = "filesystem acceptance; requires real kache/cargo and IX_BUILD_KACHE_WRAPPER_FIXTURE"]
fn real_forced_lease_cancellation_cleans_probe_descendants_and_guardian() -> TestResult {
    let case = Case::new()?;
    let directory = case.root.path().join("probe-sync");
    let cargo = boundary_fixture(&directory, "cargo")?;
    let kache = boundary_fixture(&directory, "kache")?;
    case.update_policy(|policy| {
        policy["real_cargo"] = json!(cargo);
        policy["cache"]["executable"] = json!(kache);
        policy["termination_grace_ms"] = json!(100);
    })?;
    let mut command = case.command();
    let mut caller = command
        .args(["run", "--class", "block", "--ticket", "SWM-473", "--"])
        .arg(&cargo)
        .arg("build")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !directory.join("guardian.pid").is_file() {
        if caller.try_wait()?.is_some() {
            return Err(format!("caller exited before push: {}", case.diagnostics()).into());
        }
        if std::time::Instant::now() >= deadline {
            let _ = caller.kill();
            let _ = caller.wait();
            return Err("push probe did not start".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let request = case.request()?;
    assert_eq!(request["cache_publication"]["status"], "pending");
    let id = request["request_id"].as_str().ok_or("request id")?;
    assert!(
        case.command()
            .args(["cancel", id])
            .output()?
            .status
            .success()
    );
    assert!(!caller.wait()?.success());
    assert_fixture_process_absent(&directory, "resistant.pid")?;
    assert_fixture_process_absent(&directory, "descendant.pid")?;
    assert_fixture_process_absent(&directory, "guardian.pid")?;
    assert_eq!(case.request()?["state"], "cancelled");
    assert_eq!(packs(&case.remote)?, 0);
    Ok(())
}
