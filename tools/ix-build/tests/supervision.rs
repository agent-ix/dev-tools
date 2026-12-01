// SPDX-License-Identifier: MIT
//! Real subprocess evidence for exit propagation, leases and safe recovery.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
#[cfg(target_os = "linux")]
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn smoke_binary() -> PathBuf {
    std::env::var_os("IX_BUILD_SMOKE_BINARY")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_ix-build")))
}

/// Trace: FR-005-AC-4, FR-011-AC-7. Provenance: SWM-581.
#[cfg(target_os = "linux")]
#[test]
fn successful_command_survives_unlinked_supervisor_executable() -> TestResult {
    let harness = Harness::new(1, 30_000)?;
    let mut policy: Value = serde_json::from_slice(&fs::read(&harness.config)?)?;
    policy["tmpdir"] = json!(harness.root.path().join("tmp"));
    fs::write(&harness.config, serde_json::to_vec(&policy)?)?;
    let binary = harness.root.path().join("ix-build");
    fs::copy(smoke_binary(), &binary)?;
    let marker = harness.root.path().join("started");
    let release = harness.root.path().join("release");
    let mut child = Command::new(&binary)
        .arg("--state")
        .arg(&harness.state)
        .arg("--config")
        .arg(&harness.config)
        .args(["run", "--owner", "fixture", "--ticket", "SWM-581", "--"])
        .arg(std::env::current_exe()?)
        .args(["--exact", "subprocess_fixture", "--ignored", "--nocapture"])
        .env("IX_BUILD_FIXTURE_MODE", "block")
        .env("IX_BUILD_FIXTURE_MARKER", &marker)
        .env("IX_BUILD_FIXTURE_RELEASE", &release)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()?;
    observed(|| {
        assert!(
            child.try_wait().is_ok_and(|status| status.is_none()),
            "fixture runner exited before workload started"
        );
        marker.exists()
    });
    fs::remove_file(&binary)?;
    fs::write(release, "release")?;
    assert!(complete(&mut child)?.success());
    let report = harness.report()?;
    let request = &report["requests"][0];
    assert_eq!(request["state"], "succeeded");
    assert_eq!(request["exit_code"], 0);
    assert!(request["code"].is_null(), "{request}");
    assert!(request["killed"].is_null(), "{request}");
    assert!(request["supervision_warning"].is_null(), "{request}");
    assert_eq!(report["used_units"], 0);
    Ok(())
}

/// Provenance: SWM-435. Trace: FR-005-AC-4, FR-011-AC-7
#[cfg(target_os = "linux")]
#[test]
#[ignore = "native Linux user-systemd-bus cargo shim and enforced MemoryMax proof"]
fn cargo_shim_check_succeeds_under_enforced_scope_memory_limit() -> TestResult {
    let harness = Harness::new(4, 120000)?;
    let real_cargo = std::env::var_os("IX_BUILD_SMOKE_REAL_CARGO")
        .map(PathBuf::from)
        .ok_or("set IX_BUILD_SMOKE_REAL_CARGO to real cargo")?;
    let mut policy: Value = serde_json::from_slice(&fs::read(&harness.config)?)?;
    policy["memory_admission"] = json!("lease_accounted");
    // A larger configured budget must still leave the requested host reserve.
    let total = sysinfo::System::new_with_specifics(
        sysinfo::RefreshKind::nothing()
            .with_memory(sysinfo::MemoryRefreshKind::nothing().with_ram()),
    )
    .total_memory();
    assert!(total > 4_294_967_296);
    policy["memory_budget_bytes"] = json!(8_589_934_592_u64);
    policy["memory_reserve_bytes"] = json!(total - 4_294_967_296);
    policy["memory_reserve_per_job_bytes"] = json!(250_000_000);
    policy["memory_limit_per_job_bytes"] = json!(536_870_912);
    policy["cargo_build_jobs"] = json!(4);
    policy["rust_test_threads"] = json!(4);
    policy["real_cargo"] = json!(real_cargo);
    policy["on_missing_cgroup"] = json!("refuse");
    fs::write(&harness.config, serde_json::to_vec(&policy)?)?;
    let project = harness.root.path().join("cargo-smoke");
    fs::create_dir_all(project.join("src"))?;
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"scope-smoke\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
    )?;
    fs::write(project.join("src/lib.rs"), "pub fn smoke() {}\n")?;
    // This runs inside the real compiler command's scope, so a recorded backend
    // alone cannot make the check pass without the kernel's enforced limits.
    fs::write(
        project.join("build.rs"),
        r#"
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let membership = std::fs::read_to_string("/proc/self/cgroup")?;
    let relative = membership.lines().find_map(|line| line.strip_prefix("0::")).ok_or("no cgroup v2")?;
    let group = std::path::Path::new("/sys/fs/cgroup").join(relative.trim_start_matches('/'));
    let maximum = std::fs::read_to_string(group.join("memory.max"))?;
    let swap = std::fs::read_to_string(group.join("memory.swap.max"))?;
    assert_eq!(maximum.trim(), "2147483648");
    assert_eq!(swap.trim(), "0");
    let parent = group.parent().ok_or("scope parent missing")?;
    assert!(parent.file_name().ok_or("slice name missing")?.to_string_lossy().starts_with("ixbuild"));
    assert_eq!(std::fs::read_to_string(parent.join("memory.max"))?.trim(), "4294967296");
    std::fs::write(std::env::var_os("SCOPE_SMOKE_EVIDENCE").ok_or("evidence path missing")?, format!("MemoryMax={} MemorySwapMax={} cgroup={}\n", maximum.trim(), swap.trim(), relative))?;
    Ok(())
}
"#,
    )?;
    let shim = harness.root.path().join("shim");
    fs::create_dir(&shim)?;
    std::os::unix::fs::symlink(smoke_binary(), shim.join("cargo"))?;
    let evidence = harness.root.path().join("enforcement.txt");
    let output = Command::new(shim.join("cargo"))
        .args(["check", "--offline", "-j", "4"])
        .current_dir(project)
        .env_remove("IX_BUILD_LEASE")
        .env_remove("LOCKED_BUILD_LEASE")
        .env_remove("CARGO_BUILD_JOBS")
        .env_remove("RUST_TEST_THREADS")
        .env("IX_BUILD_STATE", &harness.state)
        .env("IX_BUILD_CONFIG", &harness.config)
        .env("IX_BUILD_OWNER", "swm-435-native-smoke")
        .env("IX_BUILD_TICKET", "SWM-435")
        .env("CARGO_TARGET_DIR", harness.root.path().join("target"))
        .env("SCOPE_SMOKE_EVIDENCE", &evidence)
        .output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        let persisted = harness.persisted()?;
        for row in persisted["requests"].as_array().into_iter().flatten() {
            let id = row["id"].as_str().ok_or("missing request id")?;
            eprintln!(
                "{row}\nWORKER: {}",
                fs::read_to_string(harness.state.join(format!("{id}.worker.stderr")))?
            );
        }
    }
    assert!(output.status.success(), "{stderr}");
    assert!(!stderr.contains("SUPERVISION_LOST"), "{stderr}");
    let row = harness.request(0)?;
    assert_eq!(row["state"], "succeeded", "{row}");
    assert_eq!(row["exit_code"], 0, "{row}");
    assert!(row["code"].is_null(), "{row}");
    assert_eq!(
        row["lease_record"]["memory_enforcement"], "systemd_scope",
        "{row}"
    );
    assert_eq!(row["memory_cap_bytes"], 2_147_483_648_u64);
    let report = harness.report()?;
    assert_eq!(report["memory_budget_bytes"], 8_589_934_592_u64);
    assert_eq!(report["memory_slice_limit_bytes"], 4_294_967_296_u64);
    // This store's unique slice contains only the completed fixture command.
    let slice = row["lease_record"]["memory_slice"]
        .as_str()
        .ok_or("missing fixture slice")?;
    let cleanup = Command::new("systemctl")
        .args(["--user", "stop", slice])
        .output()?;
    assert!(
        cleanup.status.success(),
        "fixture slice cleanup: {}",
        String::from_utf8_lossy(&cleanup.stderr)
    );
    eprintln!(
        "SWM-435 real cargo check: exit=0 supervision_required=true {}",
        fs::read_to_string(evidence)?.trim()
    );
    Ok(())
}

/// Provenance: SWM-435. Trace: FR-005-AC-4, FR-011-AC-7
#[test]
fn target_start_failure_has_its_own_diagnostic_and_never_starts_the_command() -> TestResult {
    let harness = Harness::new(4, 120000)?;
    let target = harness.root.path().join("target-is-a-file");
    fs::write(&target, "not a directory")?;
    let marker = harness.root.path().join("must-not-start");
    let output = harness
        .cli()
        .args([
            "run",
            "--owner",
            "target-failure",
            "--ticket",
            "SWM-435",
            "--",
        ])
        .args(["touch"])
        .arg(&marker)
        .env("CARGO_TARGET_DIR", &target)
        .output()?;
    assert!(!output.status.success());
    assert!(!marker.exists());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("IB_TARGET_UNAVAILABLE"), "{stderr}");
    assert!(!stderr.contains("IB_SUPERVISION_LOST"), "{stderr}");
    let request = harness.request(0)?;
    assert_eq!(request["code"], "IB_TARGET_UNAVAILABLE");
    assert_eq!(request["reason"], "target_unavailable");
    assert!(request["running_at_ms"].is_null());
    Ok(())
}

/// Provenance: SWM-435. Trace: FR-005-AC-4, FR-011-AC-7
#[cfg(target_os = "linux")]
#[test]
fn read_only_target_is_not_reported_as_supervision_loss() -> TestResult {
    let harness = Harness::new(4, 120000)?;
    let output = harness
        .cli()
        .args([
            "run",
            "--owner",
            "readonly-target",
            "--ticket",
            "SWM-435",
            "--",
            "/usr/bin/true",
        ])
        .env("CARGO_TARGET_DIR", "/sys")
        .output()?;
    assert!(!output.status.success());
    let request = harness.request(0)?;
    assert_eq!(request["code"], "IB_TARGET_UNAVAILABLE");
    assert_eq!(request["reason"], "target_unavailable");
    let detail = request["measured_what"]
        .as_str()
        .ok_or("missing failure detail")?;
    // Some kernels check sysfs directory permissions before the read-only
    // superblock. Either start failure must keep the same target diagnosis.
    assert!(
        detail.contains("ReadOnlyFilesystem") || detail.contains("PermissionDenied"),
        "{detail}"
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("IB_SUPERVISION_LOST"));
    Ok(())
}

/// Provenance: SWM-429. Trace: FR-011-AC-7, FR-005-AC-4
#[test]
fn install_drain_handoff_preserves_foreground_waiters_across_binary_replacement() -> TestResult {
    let harness = Harness::new(0, 120000)?;
    let installed = harness.root.path().join("installed-ix-build");
    fs::copy(env!("CARGO_BIN_EXE_ix-build"), &installed)?;
    let mut callers = Vec::new();
    for label in ["first", "second"] {
        let marker = harness.root.path().join(label);
        callers.push(
            Command::new(&installed)
                .arg("--state")
                .arg(&harness.state)
                .arg("--config")
                .arg(&harness.config)
                .args(["run", "--owner", label, "--ticket", "SWM-429", "--"])
                .arg(std::env::current_exe()?)
                .args([
                    "--exact",
                    "subprocess_fixture",
                    "--ignored",
                    "--nocapture",
                    "--skip",
                ])
                .arg(&marker)
                .env("IX_BUILD_FIXTURE_MODE", "block")
                .env("IX_DRAIN_CONTEXT", format!("caller-{label}"))
                .env("IX_BUILD_FIXTURE_MARKER", &marker)
                .env(
                    "IX_BUILD_FIXTURE_RELEASE",
                    harness.root.path().join("release"),
                )
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?,
        );
    }
    observed(|| {
        harness.persisted().is_ok_and(|report| {
            report["requests"].as_array().is_some_and(|rows| {
                rows.len() == 2 && rows.iter().all(|row| row["worker"]["pid"].is_u64())
            })
        })
    });
    let before = harness.persisted()?;
    let admission = OpenOptions::new()
        .read(true)
        .write(true)
        .open(harness.state.join("admission.lock"))?;
    admission.lock()?;
    let election = OpenOptions::new()
        .read(true)
        .write(true)
        .open(harness.state.join("scheduler.lock"))?;
    observed(|| election.try_lock().is_ok());
    for request in before["requests"].as_array().ok_or("requests missing")? {
        let claim = harness.state.join(format!(
            "{}.launch.json",
            request["id"].as_str().ok_or("id missing")?
        ));
        observed(|| {
            fs::read(&claim)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .is_some_and(|claim| claim["worker"].is_null())
        });
    }
    let mut policy: Value = serde_json::from_slice(&fs::read(&harness.config)?)?;
    policy["capacity_units"] = json!(2);
    fs::write(&harness.config, serde_json::to_vec(&policy)?)?;
    let next = harness.root.path().join("replacement");
    fs::copy(env!("CARGO_BIN_EXE_ix-build"), &next)?;
    fs::rename(next, &installed)?;
    fs::write(
        harness.state.join("service-binary.json"),
        serde_json::to_vec(&installed)?,
    )?;
    drop(admission);
    let mut successor = Command::new(&installed)
        .arg("--state")
        .arg(&harness.state)
        .arg("--config")
        .arg(&harness.config)
        .arg("scheduler")
        .stdin(Stdio::from(election))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    observed(|| {
        harness.root.path().join("first").exists() && harness.root.path().join("second").exists()
    });
    assert_eq!(
        fs::read_to_string(harness.root.path().join("first.context"))?,
        "caller-first"
    );
    assert_eq!(
        fs::read_to_string(harness.root.path().join("second.context"))?,
        "caller-second"
    );
    fs::write(harness.root.path().join("release"), b"finish")?;
    for caller in &mut callers {
        assert!(
            complete(caller)?.success(),
            "foreground waiter failed after replacement"
        );
    }
    assert!(complete(&mut successor)?.success());
    let after = harness.persisted()?;
    for (old, new) in before["requests"]
        .as_array()
        .ok_or("requests missing")?
        .iter()
        .zip(after["requests"].as_array().ok_or("requests missing")?)
    {
        for field in ["id", "sequence", "enqueued_at_ms", "enqueued_clock_ms"] {
            assert_eq!(
                old[field], new[field],
                "queued {field} changed during upgrade"
            );
        }
        assert_eq!(new["phase"], "succeeded");
        assert!(new["stop"].is_null());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "native Linux unshare proof for queued context-preserving install handoff"]
fn unshare_install_drain_handoff_preserves_namespace_and_environment() -> TestResult {
    let mut child = NamespaceChild(
        Command::new("unshare")
            .args([
                "--user",
                "--map-root-user",
                "--pid",
                "--fork",
                "--mount-proc",
                "--kill-child=KILL",
            ])
            .arg(std::env::current_exe()?)
            .args([
                "--exact",
                "install_drain_handoff_preserves_foreground_waiters_across_binary_replacement",
                "--nocapture",
                "--test-threads=4",
            ])
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                "unix:path=/nonexistent-ix-build-test-bus",
            )
            .env("XDG_RUNTIME_DIR", "/nonexistent-ix-build-test-runtime")
            .spawn()?,
    );
    assert!(complete_before(&mut child.0, Duration::from_secs(120))?.success());
    Ok(())
}

#[cfg(target_os = "linux")]
struct NamespaceChild(Child);

#[cfg(target_os = "linux")]
impl Drop for NamespaceChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Provenance: SWM-421, SWM-400. Trace: FR-005-AC-4
#[cfg(target_os = "linux")]
#[test]
#[ignore = "native Linux unprivileged namespace recovery and operator release"]
fn unshare_recovery_drains_only_the_extinct_namespace() -> TestResult {
    let harness = Harness::new(3, 120000)?;
    fs::create_dir_all(&harness.state)?;
    fs::set_permissions(&harness.state, fs::Permissions::from_mode(0o700))?;
    fs::write(
        harness.state.join("host-namespace.json"),
        serde_json::to_vec(&json!({
            "boot_id": fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim(),
            "pid_namespace": fs::read_link("/proc/self/ns/pid")?.to_string_lossy(),
        }))?,
    )?;
    let spawn = |label: &str| -> Result<NamespaceChild, Box<dyn std::error::Error>> {
        Ok(NamespaceChild(
            Command::new("unshare")
                .args([
                    "--user",
                    "--map-root-user",
                    "--pid",
                    "--fork",
                    "--mount-proc",
                    "--kill-child=KILL",
                ])
                .arg(std::env::current_exe()?)
                .args([
                    "--exact",
                    "namespace_recovery_fixture",
                    "--ignored",
                    "--test-threads=4",
                ])
                .env("IX_BUILD_RECOVERY_STATE", &harness.state)
                .env("IX_BUILD_RECOVERY_CONFIG", &harness.config)
                .env("IX_BUILD_FIXTURE_MARKER", harness.root.path().join(label))
                .env(
                    "IX_BUILD_FIXTURE_RELEASE",
                    harness.root.path().join(format!("release-{label}")),
                )
                .env(
                    "DBUS_SESSION_BUS_ADDRESS",
                    "unix:path=/nonexistent-ix-build-test-bus",
                )
                .stdout(Stdio::from(fs::File::create(
                    harness.root.path().join(format!("{label}.stdout")),
                )?))
                .stderr(Stdio::from(fs::File::create(
                    harness.root.path().join(format!("{label}.stderr")),
                )?))
                .spawn()?,
        ))
    };
    let mut children = Vec::new();
    for label in ["dead", "live", "operator"] {
        let mut child = spawn(label)?;
        observed(|| {
            harness.root.path().join(label).exists()
                || child.0.try_wait().is_ok_and(|status| status.is_some())
        });
        assert!(
            harness.root.path().join(label).exists(),
            "{}\n{}",
            fs::read_to_string(harness.root.path().join(format!("{label}.stderr")))?,
            fs::read_to_string(harness.root.path().join(format!("{label}.stdout")))?
        );
        children.push(child);
    }
    let before = harness.report()?;
    assert_eq!(before["used_units"], 3);
    let live_id = before["requests"][1]["request_id"]
        .as_str()
        .ok_or("live id missing")?;
    let refused = harness
        .cli()
        .args([
            "recover",
            "--dry-run",
            "--release",
            live_id,
            "--reason",
            "fixture attempted live release",
        ])
        .output()?;
    assert_eq!(refused.status.code(), Some(2));
    let refused: Value = serde_json::from_slice(&refused.stdout)?;
    assert_eq!(refused["decisions"][0]["action"], "refused");
    assert!(
        !refused["decisions"][0]["live_evidence"]
            .as_array()
            .ok_or("evidence missing")?
            .is_empty()
    );
    for index in [0, 2] {
        children[index].0.kill()?;
        children[index].0.wait()?;
    }
    let dry = harness.cli().args(["recover", "--dry-run"]).output()?;
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry: Value = serde_json::from_slice(&dry.stdout)?;
    assert_eq!(dry["decisions"][0]["action"], "would_drain");
    assert_eq!(dry["decisions"][1]["action"], "retain");
    assert_eq!(dry["decisions"][2]["action"], "would_drain");
    let operator_id = before["requests"][2]["request_id"]
        .as_str()
        .ok_or("operator id missing")?;
    let released = harness
        .cli()
        .args([
            "recover",
            "--release",
            operator_id,
            "--reason",
            "fixture owner confirmed ended sandbox",
        ])
        .output()?;
    assert!(
        released.status.success(),
        "{}",
        String::from_utf8_lossy(&released.stderr)
    );
    let released: Value = serde_json::from_slice(&released.stdout)?;
    assert_eq!(released["decisions"][0]["action"], "released");
    assert!(harness.output("recover")?.status.success());
    let after = harness.report()?;
    assert_eq!(after["used_units"], 1);
    assert_eq!(after["requests"][0]["state"], "failed");
    assert_eq!(after["requests"][0]["code"], "IB_SUPERVISION_LOST");
    assert_eq!(after["requests"][1]["state"], "running");
    assert!(children[1].0.try_wait()?.is_none());
    assert!(
        after["events"]
            .as_array()
            .ok_or("events missing")?
            .iter()
            .any(|event| event["request_id"] == operator_id
                && event["kind"] == "operator_release"
                && event["code"] == "IB_SUPERVISION_LOST"
                && event["killed"] == "not-signalled/operator-release"
                && event["message"].as_str().is_some_and(|text| text
                    .contains("reason=fixture owner confirmed ended sandbox")
                    && text.contains(&format!("uid={}", nix::unistd::geteuid()))
                    && text.contains("prior_stop=None")))
    );
    let missing = harness.root.path().join("missing-state");
    let rejected = Command::new(env!("CARGO_BIN_EXE_ix-build"))
        .arg("--state")
        .arg(&missing)
        .arg("--config")
        .arg(&harness.config)
        .args(["recover", "--dry-run"])
        .output()?;
    assert_eq!(rejected.status.code(), Some(2));
    assert!(!missing.exists(), "dry-run error created a state directory");
    let invalid = Command::new(env!("CARGO_BIN_EXE_ix-build"))
        .env("IX_BUILD_STATE", &missing)
        .args(["recover", "--dry-run=true"])
        .output()?;
    assert_eq!(invalid.status.code(), Some(2));
    assert!(
        !missing.exists(),
        "invalid dry-run flag created a state directory"
    );
    eprintln!(
        "namespace recovery: extinct drained; live retained; operator release audited; dry-run errors wrote no state"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "namespace recovery subprocess"]
fn namespace_recovery_fixture() -> TestResult {
    let marker = std::env::var_os("IX_BUILD_FIXTURE_MARKER").ok_or("marker missing")?;
    let invalid = PathBuf::from(&marker).with_extension("invalid-policy.json");
    fs::write(&invalid, "{")?;
    let refused = Command::new(env!("CARGO_BIN_EXE_ix-build"))
        .arg("--state")
        .arg(std::env::var_os("IX_BUILD_RECOVERY_STATE").ok_or("state missing")?)
        .arg("--config")
        .arg(invalid)
        .arg("status")
        .output()?;
    assert_eq!(refused.status.code(), Some(2));
    let diagnostic = String::from_utf8_lossy(&refused.stderr);
    assert!(diagnostic.contains("IB_STATE_UNAVAILABLE"), "{diagnostic}");
    assert!(
        diagnostic.contains("(Configuration: EOF while parsing an object at line 1 column 1)"),
        "{diagnostic}"
    );
    let output = Command::new(env!("CARGO_BIN_EXE_ix-build"))
        .arg("--state")
        .arg(std::env::var_os("IX_BUILD_RECOVERY_STATE").ok_or("state missing")?)
        .arg("--config")
        .arg(std::env::var_os("IX_BUILD_RECOVERY_CONFIG").ok_or("config missing")?)
        .args([
            "run",
            "--owner",
            "test:namespace:worker",
            "--ticket",
            "SWM-421",
            "--",
        ])
        .arg(std::env::current_exe()?)
        .args(["--exact", "subprocess_fixture", "--ignored", "--skip"])
        .arg(marker)
        .env("IX_BUILD_FIXTURE_MODE", "block")
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// Provenance: SWM-394. Trace: FR-005-AC-4
#[cfg(target_os = "linux")]
#[test]
#[ignore = "explicit native Linux unshare --pid/no-user-bus regression"]
fn unshare_pid_namespace_keeps_supervision_through_child_exit() -> TestResult {
    let root = tempfile::tempdir()?;
    let stdout = root.path().join("namespace.stdout");
    let stderr = root.path().join("namespace.stderr");
    let mut namespace = NamespaceChild(
        Command::new("unshare")
            .args([
                "--user",
                "--map-root-user",
                "--pid",
                "--fork",
                "--mount-proc",
                "--kill-child=KILL",
            ])
            .arg(std::env::current_exe()?)
            .args([
                "--exact",
                "namespace_local_watchdog_survives_mutation_style_child_churn",
                "--ignored",
                "--nocapture",
                "--test-threads=4",
            ])
            .env("IX_BUILD_PID_NAMESPACE_FIXTURE", "1")
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                "unix:path=/nonexistent-ix-build-test-bus",
            )
            .env("XDG_RUNTIME_DIR", "/nonexistent-ix-build-test-runtime")
            .env("TMPDIR", root.path())
            .stdout(Stdio::from(fs::File::create(&stdout)?))
            .stderr(Stdio::from(fs::File::create(&stderr)?))
            .spawn()?,
    );
    let child = &mut namespace.0;
    let deadline = Instant::now() + Duration::from_secs(90);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let mut failed = false;
        for entry in fs::read_dir(root.path())? {
            let state = entry?.path().join("state/state.json");
            if state.is_file() {
                let bytes = match fs::read(state) {
                    Ok(bytes) => bytes,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error.into()),
                };
                let state: Value = serde_json::from_slice(&bytes)?;
                for request in state["requests"].as_array().into_iter().flatten() {
                    if request["supervision_detail"].is_string() {
                        eprintln!(
                            "namespace supervision failure: worker={} watchdog={} command={} phase={} detail={}",
                            request["worker"],
                            request["watchdog"],
                            request["lease_record"]["command"],
                            request["phase"],
                            request["supervision_detail"]
                        );
                        failed = true;
                    }
                }
            }
        }
        if failed || Instant::now() >= deadline {
            // unshare owns the namespace init; killing its owned Child handle
            // with --kill-child also reaps all namespace-local process groups.
            child.kill()?;
            let status = child.wait()?;
            for entry in fs::read_dir(root.path())? {
                let state = entry?.path().join("state/state.json");
                if state.is_file() {
                    let state: Value = serde_json::from_slice(&fs::read(state)?)?;
                    for request in state["requests"].as_array().into_iter().flatten() {
                        eprintln!(
                            "namespace timeout: request={} worker={} watchdog={} phase={} detail={}",
                            request["id"],
                            request["worker"],
                            request["watchdog"],
                            request["phase"],
                            request["supervision_detail"]
                        );
                    }
                }
            }
            break status;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(
        status.success(),
        "unshare PID fixture failed (not skipped):\n{}\n{}",
        fs::read_to_string(stdout)?,
        fs::read_to_string(stderr)?
    );
    eprintln!("{}", fs::read_to_string(stderr)?);
    Ok(())
}

/// Provenance: SWM-400, lead diagnostic proof. Trace: FR-005-AC-4
#[cfg(target_os = "linux")]
#[test]
#[ignore = "deliberate 64 MiB cgroup OOM on one native Linux lane"]
fn deliberate_scope_oom_reports_limit_and_measured_memory() -> TestResult {
    let harness = Harness::new(1, 120000)?;
    let mut policy: Value = serde_json::from_slice(&fs::read(&harness.config)?)?;
    policy["memory_admission"] = json!("lease_accounted");
    policy["memory_budget_bytes"] = json!(1_000_000_000_u64);
    policy["memory_reserve_per_job_bytes"] = json!(1_000_000);
    policy["memory_limit_per_job_bytes"] = json!(67_108_864);
    policy["on_missing_cgroup"] = json!("refuse");
    fs::write(&harness.config, serde_json::to_vec(&policy)?)?;
    let stderr = harness.root.path().join("caller.stderr");
    let child = harness.command_with_stderr(
        "oom",
        &harness.root.path().join("oom"),
        &harness.root.path().join("unused"),
        1,
        Stdio::from(fs::File::create(&stderr)?),
    )?;
    let deadline = Instant::now() + Duration::from_secs(60);
    let outcome = loop {
        if let Some(outcome) = child.try_wait()? {
            break outcome;
        }
        if Instant::now() >= deadline {
            let row = harness.request(0)?;
            let worker_log = harness.state.join(format!(
                "{}.stderr",
                row["request_id"].as_str().ok_or("id missing")?
            ));
            eprintln!(
                "OOM_TIMEOUT: {row}\nWORKER: {}",
                fs::read_to_string(worker_log)?
            );
            return Err("controlled OOM did not finish".into());
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(!outcome.success());
    let row = harness.request(0)?;
    let line = row["message"].as_str().ok_or("missing message")?;
    eprintln!("CONTROLLED_OOM: {line}");
    if row["code"] == "IB_REFUSED_CAP_UNAVAILABLE" {
        assert_eq!(row["lease_record"]["memory_enforcement"], "refused");
        assert!(row["lease_record"]["command"].is_null());
        assert!(row["running_at_ms"].is_null());
        assert_eq!(harness.report()?["used_units"], 0);
        eprintln!("exact scope options unavailable: refusal prevented command launch");
        return Ok(());
    }
    if row["code"] != "IB_OOM_KILLED" {
        let worker_log = harness.state.join(format!(
            "{}.stderr",
            row["request_id"].as_str().ok_or("id missing")?
        ));
        eprintln!(
            "OOM_STATE: {row}\nWORKER: {}",
            fs::read_to_string(worker_log)?
        );
    }
    assert_eq!(row["code"], "IB_OOM_KILLED");
    assert_eq!(row["lease_record"]["memory_enforcement"], "systemd_scope");
    assert!(line.contains("limit=policy.memory_limit_per_job_bytes*parallelism=67108864"));
    assert!(line.contains("rss_bytes; cgroup_oom_kill="), "{line}");
    assert!(
        row["measured_value"]
            .as_u64()
            .is_some_and(|bytes| bytes > 0)
    );
    assert!(
        fs::read_to_string(stderr)?
            .lines()
            .any(|actual| actual == line)
    );
    assert_eq!(harness.report()?["used_units"], 0);
    Ok(())
}

/// Provenance: SWM-590. Trace: FR-005-AC-4
#[cfg(target_os = "linux")]
#[test]
#[ignore = "native Linux user bus; deliberate nested-scope 64 MiB OOM"]
fn nested_scope_oom_is_attributed_to_the_request() -> TestResult {
    for lease_scope in [true, false] {
        let harness = Harness::new(1, 120_000)?;
        let mut policy: Value = serde_json::from_slice(&fs::read(&harness.config)?)?;
        if lease_scope {
            policy["memory_admission"] = json!("lease_accounted");
            policy["memory_budget_bytes"] = json!(1_000_000_000_u64);
            policy["memory_reserve_per_job_bytes"] = json!(1_000_000);
            policy["memory_limit_per_job_bytes"] = json!(268_435_456);
            policy["on_missing_cgroup"] = json!("refuse");
        }
        fs::write(&harness.config, serde_json::to_vec(&policy)?)?;
        let unit = format!(
            "ix-build-nested-{}-{}.scope",
            std::process::id(),
            lease_scope
        );
        let marker = harness.root.path().join("membership");
        let stderr = harness.root.path().join("caller.stderr");
        let mut invocation = harness.cli();
        if !lease_scope {
            let empty = harness.root.path().join("empty-path");
            fs::create_dir(&empty)?;
            invocation.env("PATH", empty);
        }
        let mut child = invocation
            .args([
                "run",
                "--owner",
                "nested-fixture",
                "--ticket",
                "SWM-590",
                "--",
            ])
            .args([
                if lease_scope {
                    "systemd-run"
                } else {
                    "/usr/bin/systemd-run"
                },
                "--user",
                "--scope",
                "--quiet",
                "--unit",
                &unit,
                "-p",
                "MemoryMax=67108864",
                "-p",
                "MemorySwapMax=0",
                "--",
            ])
            .arg(std::env::current_exe()?)
            .args([
                "--exact",
                "subprocess_fixture",
                "--ignored",
                "--nocapture",
                "--test-threads=4",
            ])
            .env("IX_BUILD_FIXTURE_MODE", "oom-fast")
            .env("IX_BUILD_FIXTURE_MARKER", &marker)
            .stdout(Stdio::null())
            .stderr(Stdio::from(fs::File::create(&stderr)?))
            .spawn()?;
        let outcome = complete_before(&mut child, Duration::from_secs(60))?;
        let row = harness.request(0)?;
        if row["code"] != "IB_OOM_KILLED" {
            let unit_state = Command::new("systemctl")
                .args([
                    "--user",
                    "show",
                    &unit,
                    "-p",
                    "Result",
                    "-p",
                    "Leader",
                    "-p",
                    "InvocationID",
                    "-p",
                    "MemoryMax",
                ])
                .output()?;
            eprintln!(
                "NESTED_DIAGNOSTIC: {}\nCALLER: {}",
                String::from_utf8_lossy(&unit_state.stdout),
                fs::read_to_string(&stderr)?
            );
        }
        // Release only this fixture's retained failed unit, never host state.
        let _ = Command::new("systemctl")
            .args(["--user", "reset-failed", &unit])
            .output()?;
        assert!(!outcome.success());
        assert_eq!(row["code"], "IB_OOM_KILLED", "{row}");
        assert_eq!(row["limit_key"], "cgroup.memory.max", "{row}");
        assert_eq!(row["limit_value"], 67_108_864, "{row}");
        assert!(
            row["killed"]
                .as_str()
                .is_some_and(|text| text.contains(&unit)),
            "{row}"
        );
        assert_eq!(row["reason"], "rss_cap", "{row}");
        assert!(
            row["lease_record"]["oom_kill_count"]
                .as_u64()
                .is_some_and(|n| n > 0)
                || row["lease_record"]["scope_oom_killed"] == true,
            "{row}"
        );
        let membership = fs::read_to_string(marker)?;
        assert!(membership.contains(&unit), "{membership}");
        if lease_scope {
            assert_eq!(row["lease_record"]["memory_enforcement"], "systemd_scope");
            let owned = row["lease_record"]["memory_scope"]
                .as_str()
                .ok_or("no lease scope")?;
            assert!(
                !membership.contains(owned),
                "fixture failed to escape lease scope"
            );
        }
        let output = fs::read_to_string(stderr)?;
        assert!(output.contains("warning: systemd-run --scope"), "{output}");
        assert!(output.contains("ix-build run --memory"), "{output}");
        assert!(output.contains("IB_OOM_KILLED"), "{output}");
        assert!(!output.contains("IB_EXTERNAL_SIGNAL"), "{output}");
        assert_eq!(harness.report()?["used_units"], 0);
        eprintln!("NESTED_OOM lease_scope={lease_scope}: {}", row["message"]);
    }
    Ok(())
}

/// Provenance: SWM-590. Trace: FR-005-AC-4, FR-005-AC-7
#[cfg(target_os = "linux")]
#[test]
#[ignore = "native Linux user bus; nested success and manual-signal controls"]
fn nested_scope_success_and_signal_do_not_invent_an_oom() -> TestResult {
    for (payload, expected_code, expected_signal) in [
        ("exit 0", None, None),
        ("kill -TERM $$", Some("IB_EXTERNAL_SIGNAL"), Some(15)),
    ] {
        let harness = Harness::new(1, 30_000)?;
        let unit = format!(
            "ix-build-nested-control-{}-{}.scope",
            std::process::id(),
            expected_signal.unwrap_or(0)
        );
        let output = harness
            .cli()
            .args([
                "run",
                "--owner",
                "control",
                "--ticket",
                "SWM-590",
                "--",
                "sh",
                "-c",
                "exec systemd-run --user --scope --quiet --unit=\"$1\" -- /bin/sh -c \"$2\"",
                "--",
                &unit,
                payload,
            ])
            .output()?;
        let row = harness.request(0)?;
        let _ = Command::new("systemctl")
            .args(["--user", "reset-failed", &unit])
            .output()?;
        assert_eq!(row["code"].as_str(), expected_code, "{row}");
        assert_eq!(row["signal"].as_i64(), expected_signal, "{row}");
        assert_eq!(output.status.success(), expected_code.is_none(), "{row}");
        assert_eq!(row["lease_record"]["oom_kill_count"], 0);
        assert_eq!(row["lease_record"]["scope_oom_killed"], false);
        assert_eq!(harness.report()?["used_units"], 0);
    }
    Ok(())
}

/// Provenance: SWM-590. Trace: FR-005-AC-4, FR-005-AC-7
#[cfg(target_os = "linux")]
#[test]
#[ignore = "native Linux user bus; sequential scope and absolute-launch controls"]
fn nested_scope_success_keeps_the_parent_and_absolute_launcher_working() -> TestResult {
    let harness = Harness::new(1, 30_000)?;
    let output = harness
        .cli()
        .args([
            "run",
            "--owner",
            "sequential",
            "--ticket",
            "SWM-590",
            "--",
            "/bin/sh",
            "-c",
            "systemd-run --user --scope --quiet /bin/sleep 1 && /bin/sleep 1",
        ])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(harness.request(0)?["state"], "succeeded");
    let isolated = Harness::new(1, 30_000)?;
    let empty_path = isolated.root.path().join("empty-path");
    fs::create_dir(&empty_path)?;
    let output = isolated
        .cli()
        .env("PATH", &empty_path)
        .args([
            "run",
            "--owner",
            "absolute",
            "--ticket",
            "SWM-590",
            "--",
            "/usr/bin/systemd-run",
            "--user",
            "--scope",
            "--quiet",
            "--",
            "/bin/true",
        ])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(isolated.request(0)?["state"], "succeeded");
    Ok(())
}

/// Provenance: SWM-421. Trace: FR-005-AC-4
#[cfg(target_os = "linux")]
#[test]
#[ignore = "native Linux exact scope probe and RSS fallback enforcement"]
fn scope_probe_failure_uses_rss_fallback_and_enforces_the_cap() -> TestResult {
    let mut harness = Harness::new(1, 120000)?;
    harness.bus_address = Some(
        format!(
            "unix:path={}/unavailable-bus",
            harness.root.path().display()
        )
        .into(),
    );
    let mut policy: Value = serde_json::from_slice(&fs::read(&harness.config)?)?;
    policy["memory_admission"] = json!("lease_accounted");
    policy["memory_budget_bytes"] = json!(1_000_000_000_u64);
    policy["memory_reserve_per_job_bytes"] = json!(1_000_000);
    policy["memory_limit_per_job_bytes"] = json!(67_108_864);
    fs::write(&harness.config, serde_json::to_vec(&policy)?)?;
    let mut child = harness.command(
        "oom",
        &harness.root.path().join("oom"),
        &harness.root.path().join("unused"),
        1,
    )?;
    assert!(!complete_before(&mut child, Duration::from_secs(60))?.success());
    let row = harness.request(0)?;
    assert_eq!(
        row["lease_record"]["memory_enforcement"], "rss_watchdog",
        "{row}"
    );
    assert_eq!(row["code"], "IB_RSS_CAP", "{row}");
    assert!(
        row["measured_value"]
            .as_u64()
            .is_some_and(|bytes| bytes > 67_108_864)
    );
    assert!(row["lease_record"]["memory_slice"].is_null());
    assert!(
        row["lease_record"]["memory_fallback_reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("aggregate slice limit is not enforced"))
    );
    assert_eq!(harness.report()?["used_units"], 0);
    eprintln!("scope/RSS cap: {}", row["message"]);
    Ok(())
}

/// Provenance: SWM-394. Trace: FR-005-AC-4
#[cfg(target_os = "linux")]
#[test]
#[ignore = "native Linux PID namespace/no-user-bus churn lane"]
fn namespace_local_watchdog_survives_mutation_style_child_churn() -> TestResult {
    let harness = Harness::new(1, 120000)?;
    let mut policy: Value = serde_json::from_slice(&fs::read(&harness.config)?)?;
    policy["memory_admission"] = json!("lease_accounted");
    policy["memory_budget_bytes"] = json!(16_000_000_000_u64);
    policy["memory_limit_per_job_bytes"] = json!(8_000_000_000_u64);
    fs::write(&harness.config, serde_json::to_vec(&policy)?)?;
    let binary = std::env::var_os("IX_BUILD_TEST_INSTALLED_BINARY")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_ix-build").into());
    let marker = harness.root.path().join("churn");
    let output = Command::new(binary)
        .arg("--state")
        .arg(&harness.state)
        .arg("--config")
        .arg(&harness.config)
        .args([
            "run",
            "--owner",
            "namespace-churn",
            "--ticket",
            "SWM-394",
            "--",
        ])
        .arg(std::env::current_exe()?)
        .args([
            "--exact",
            "subprocess_fixture",
            "--ignored",
            "--nocapture",
            "--skip",
        ])
        .arg(&marker)
        .env("IX_BUILD_FIXTURE_MODE", "churn")
        .env("IX_BUILD_FIXTURE_MARKER", &marker)
        .env(
            "IX_BUILD_FIXTURE_RELEASE",
            harness.root.path().join("unused"),
        )
        .env_remove("CARGO_BUILD_JOBS")
        .env_remove("RUST_TEST_THREADS")
        .stdout(Stdio::null())
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let request = harness.request(0)?;
    assert_eq!(request["state"], "succeeded");
    assert_eq!(request["exit_code"], 0);
    assert!(request["code"].is_null());
    assert_eq!(
        request["lease_record"]["memory_enforcement"],
        "rss_watchdog"
    );
    assert_eq!(
        request["pid_namespace"],
        fs::read_link("/proc/self/ns/pid")?
            .to_string_lossy()
            .as_ref()
    );
    if std::env::var_os("IX_BUILD_PID_NAMESPACE_FIXTURE").is_some() {
        let state: Value = serde_json::from_slice(&fs::read(harness.state.join("state.json"))?)?;
        let request = &state["requests"][0];
        for role in ["worker", "watchdog"] {
            assert!(
                request[role]["pid"]
                    .as_u64()
                    .is_some_and(|pid| (2..128).contains(&pid)),
                "expected namespace-local {role} PID: {request}"
            );
            assert!(
                request[role]["started_seconds"]
                    .as_u64()
                    .is_some_and(|start| start > 0)
            );
        }
        assert!(
            request["lease_record"]["command"]["pid"]
                .as_u64()
                .is_some_and(|pid| (2..128).contains(&pid))
        );
        eprintln!(
            "namespace-local lease survived: worker={} watchdog={} command={} namespace={}",
            request["worker"]["pid"],
            request["watchdog"]["pid"],
            request["lease_record"]["command"]["pid"],
            request["pid_namespace"]
        );
    }
    Ok(())
}

/// Provenance: SWM-391. Trace: FR-005-AC-4
#[test]
fn scheduler_restarts_while_queued_workers_live_and_status_ignores_a_stuck_writer() -> TestResult {
    let harness = Harness::new(0, 15000)?;
    let marker = harness.root.path().join("outer");
    let release = harness.root.path().join("release");
    let mut child = harness.command("block", &marker, &release, 1)?;
    let owner = || -> Option<u32> {
        let bytes = fs::read(harness.state.join("scheduler.lock")).ok()?;
        Some(u32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?))
    };
    observed(|| owner().is_some());
    let original = owner().ok_or("scheduler owner absent")?;
    kill(Pid::from_raw(i32::try_from(original)?), Signal::SIGKILL)?;
    observed(|| owner().is_some_and(|pid| pid != original));
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(harness.state.join("lock"))?;
    lock.lock()?;
    let started = Instant::now();
    let output = harness.cli().arg("status").output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    drop(lock);
    let mut policy: Value = serde_json::from_slice(&fs::read(&harness.config)?)?;
    policy["capacity_units"] = json!(1);
    fs::write(&harness.config, serde_json::to_vec(&policy)?)?;
    let started = Instant::now();
    observed(|| marker.exists());
    assert!(started.elapsed() < Duration::from_secs(3));
    fs::write(release, "release")?;
    assert!(complete(&mut child)?.success());
    assert_eq!(fs::read_to_string(marker)?, "invoked\n");
    Ok(())
}

/// Provenance: SWM-392. Trace: FR-011-AC-7, FR-005-AC-4
#[test]
fn nested_shim_failure_never_signals_or_readmits_the_outer_lease() -> TestResult {
    let harness = Harness::new(1, 15000)?;
    let shim = harness.root.path().join("shim");
    fs::create_dir(&shim)?;
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_ix-build"), shim.join("cargo"))?;
    let mut policy: Value = serde_json::from_slice(&fs::read(&harness.config)?)?;
    policy["real_cargo"] = json!("/usr/bin/false");
    policy["memory_admission"] = json!("lease_accounted");
    policy["memory_budget_bytes"] = json!(8_000_000_000_u64);
    fs::write(&harness.config, serde_json::to_vec(&policy)?)?;
    let marker = harness.root.path().join("outer");
    let release = harness.root.path().join("survived");
    let mut child = harness
        .cli()
        .arg("run")
        .args(["--owner", "nested-fixture", "--ticket", "SWM-392", "--"])
        .arg(std::env::current_exe()?)
        .args(["--exact", "subprocess_fixture", "--ignored", "--nocapture"])
        .env("IX_BUILD_FIXTURE_MODE", "nested-failure")
        .env("IX_BUILD_FIXTURE_MARKER", &marker)
        .env("IX_BUILD_FIXTURE_RELEASE", &release)
        .env(
            "PATH",
            std::env::join_paths([shim, PathBuf::from("/usr/bin"), PathBuf::from("/bin")])?,
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    assert!(complete(&mut child)?.success());
    assert_eq!(
        fs::read_to_string(&release)?,
        "inner failed but outer survived"
    );
    let state = harness.persisted()?;
    assert_eq!(state["requests"].as_array().map(Vec::len), Some(1));
    assert_eq!(state["requests"][0]["phase"], "succeeded");
    assert!(!harness.state.join("failures.jsonl").exists());
    Ok(())
}

struct Harness {
    bus_address: Option<std::ffi::OsString>,
    root: TempDir,
    state: PathBuf,
    config: PathBuf,
    sample: PathBuf,
    sample_stop: Arc<AtomicBool>,
    sample_lock: Arc<Mutex<()>>,
    sample_refresher: Option<std::thread::JoinHandle<()>>,
}

impl Harness {
    fn new(capacity: u32, hold_ms: u64) -> Result<Self, Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let state = root.path().join("state");
        // Status observes an existing fixture; it no longer initializes stores.
        fs::DirBuilder::new().mode(0o700).create(&state)?;
        let config = root.path().join("policy.json");
        let sample = root.path().join("sample.json");
        let now = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
        fs::write(
            &sample,
            serde_json::to_vec(&json!({
                "host": "fixture-host", "observed_at_ms": now,
                "memory_available_bytes": 1000000000000_u64, "disk_available_bytes": 1000000, "load_one": 0.0,
                "memory_pressure": {"full_avg60":0.0,"some_avg10":0.0,"swap_used_fraction":0.0},
            }))?,
        )?;
        fs::write(
            &config,
            serde_json::to_vec(&json!({
                "host": "fixture-host", "capacity_units": capacity, "maximum_units": 4,
                "memory_per_unit_bytes": 100, "memory_reserve_bytes": 100, "disk_reserve_bytes": 100,
                "memory_available_floor_bytes": 0,
                "max_queued_per_owner": 1000,
                "disk_path": root.path(), "maximum_load": 100.0,
                "aging_ms": 1000, "hold_ms": hold_ms, "termination_grace_ms": 200,
                "sample_file": sample,
                "memory_admission": "live_available", "memory_budget_bytes": null,
                "memory_reserve_per_job_bytes": 2500000000_u64, "memory_limit_per_job_bytes": 2500000000_u64, "memory_per_job_by_class": {}, "memory_cap_by_class": {},
                "on_missing_cgroup": "rss_watchdog",
            }))?,
        )?;
        let sample_stop = Arc::new(AtomicBool::new(false));
        let sample_lock = Arc::new(Mutex::new(()));
        let refresher_stop = sample_stop.clone();
        let refresher_lock = sample_lock.clone();
        let refresher_path = sample.clone();
        let sample_refresher = Some(std::thread::spawn(move || {
            while !refresher_stop.load(Ordering::Relaxed) {
                if let Ok(_guard) = refresher_lock.lock() {
                    let _ = write_sample(&refresher_path);
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        }));
        Ok(Self {
            bus_address: None,
            root,
            state,
            config,
            sample,
            sample_stop,
            sample_lock,
            sample_refresher,
        })
    }

    fn refresh_sample(&self) -> Result<(), Box<dyn std::error::Error>> {
        let _guard = self
            .sample_lock
            .lock()
            .map_err(|_| std::io::Error::other("sample refresh lock poisoned"))?;
        write_sample(&self.sample)
    }

    fn cli(&self) -> Command {
        let mut command = Command::new(smoke_binary());
        command
            .arg("--state")
            .arg(&self.state)
            .arg("--config")
            .arg(&self.config);
        if let Some(bus) = &self.bus_address {
            command.env("DBUS_SESSION_BUS_ADDRESS", bus);
            // Some systemd versions use the private manager socket before DBus.
            command.env(
                "XDG_RUNTIME_DIR",
                self.root.path().join("unavailable-runtime"),
            );
        }
        command
    }

    fn command(
        &self,
        mode: &str,
        marker: &Path,
        release: &Path,
        units: u32,
    ) -> Result<Child, Box<dyn std::error::Error>> {
        self.command_with_stderr(mode, marker, release, units, Stdio::null())
    }

    fn command_with_stderr(
        &self,
        mode: &str,
        marker: &Path,
        release: &Path,
        units: u32,
        stderr: Stdio,
    ) -> Result<Child, Box<dyn std::error::Error>> {
        self.refresh_sample()?;
        Ok(self
            .cli()
            .arg("run")
            .arg("--owner")
            .arg("test:team:lead")
            .arg("--ticket")
            .arg("TEST-1")
            .arg("--units")
            .arg(units.to_string())
            .arg("--")
            .arg(std::env::current_exe()?)
            .arg("--exact")
            .arg("subprocess_fixture")
            .arg("--ignored")
            .arg(if mode == "ignore-term" {
                "--quiet"
            } else {
                "--nocapture"
            })
            .arg("--skip")
            .arg(marker)
            .env("IX_BUILD_FIXTURE_MODE", mode)
            .env("IX_BUILD_FIXTURE_MARKER", marker)
            .env("IX_BUILD_FIXTURE_RELEASE", release)
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()?)
    }

    fn output(&self, action: &str) -> Result<Output, Box<dyn std::error::Error>> {
        self.refresh_sample()?;
        Ok(self.cli().arg(action).output()?)
    }

    fn report(&self) -> Result<Value, Box<dyn std::error::Error>> {
        self.refresh_sample()?;
        let output = self.output("status")?;
        assert!(
            output.status.success(),
            "status failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    fn request(&self, index: usize) -> Result<Value, Box<dyn std::error::Error>> {
        self.report()?
            .get("requests")
            .and_then(|requests| requests.get(index))
            .cloned()
            .ok_or_else(|| "request not observed".into())
    }

    fn persisted(&self) -> Result<Value, Box<dyn std::error::Error>> {
        self.refresh_sample()?;
        Ok(serde_json::from_slice(&fs::read(
            self.state.join("state.json"),
        )?)?)
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.sample_stop.store(true, Ordering::Relaxed);
        if let Some(refresher) = self.sample_refresher.take() {
            let _ = refresher.join();
        }
        let mut pids = std::collections::BTreeSet::new();
        if let Ok(bytes) = fs::read(self.state.join("state.json"))
            && let Ok(state) = serde_json::from_slice::<Value>(&bytes)
        {
            for request in state["requests"].as_array().into_iter().flatten() {
                if let Some(pid) = request["lease_record"]["command"]["pid"]
                    .as_u64()
                    .and_then(|pid| u32::try_from(pid).ok())
                {
                    pids.insert(pid);
                }
                for role in ["worker", "watchdog"] {
                    if let Some(pid) = request[role]["pid"]
                        .as_u64()
                        .and_then(|pid| u32::try_from(pid).ok())
                    {
                        pids.insert(pid);
                    }
                }
            }
        }
        if let Ok(files) = fs::read_dir(self.root.path()) {
            for file in files.flatten() {
                if file
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "pid")
                    && let Ok(value) = fs::read_to_string(file.path())
                    && let Ok(pid) = value.parse::<u32>()
                {
                    pids.insert(pid);
                }
            }
        }
        let system = sysinfo::System::new_all();
        for pid in pids {
            if let Some(process) = system.process(sysinfo::Pid::from_u32(pid))
                && process
                    .cmd()
                    .iter()
                    .any(|argument| Path::new(argument).starts_with(self.root.path()))
                && let Ok(pid) = i32::try_from(pid)
            {
                let pid = Pid::from_raw(pid);
                if nix::unistd::getpgid(Some(pid)) == Ok(pid) {
                    let _ = nix::sys::signal::killpg(pid, Signal::SIGKILL);
                } else {
                    let _ = kill(pid, Signal::SIGKILL);
                }
            }
        }
    }
}

fn write_sample(sample: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let now = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
    let next = sample.with_extension("json.next");
    fs::write(
        &next,
        serde_json::to_vec(&json!({
            "host": "fixture-host", "observed_at_ms": now,
            "memory_available_bytes": 1000000000000_u64, "disk_available_bytes": 1000000, "load_one": 0.0,
                "memory_pressure": {"full_avg60":0.0,"some_avg10":0.0,"swap_used_fraction":0.0},
        }))?,
    )?;
    fs::rename(next, sample)?;
    Ok(())
}

fn observed(mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !check() {
        assert!(
            Instant::now() < deadline,
            "observable condition did not occur"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn complete(child: &mut Child) -> Result<std::process::ExitStatus, Box<dyn std::error::Error>> {
    complete_before(child, Duration::from_secs(30))
}

fn complete_before(
    child: &mut Child,
    limit: Duration,
) -> Result<std::process::ExitStatus, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            return Err(std::io::Error::other(
                "command survived the cancellation/hold cleanup deadline",
            )
            .into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn fixture_alive(marker: &Path) -> Result<bool, Box<dyn std::error::Error>> {
    let pid: u32 = fs::read_to_string(pid_file(marker))?.parse()?;
    Ok(process_alive(pid))
}

fn pid_file(marker: &Path) -> PathBuf {
    let mut path = marker.as_os_str().to_os_string();
    path.push(".pid");
    PathBuf::from(path)
}

fn process_alive(pid: u32) -> bool {
    let system = sysinfo::System::new_all();
    system
        .process(sysinfo::Pid::from_u32(pid))
        .is_some_and(|process| process.status() != sysinfo::ProcessStatus::Zombie)
}

/// Trace: FR-005-AC-7, FR-005-AC-5
#[test]
fn exit_75_is_executed_once_and_telemetry_excludes_command_arguments() -> TestResult {
    let harness = Harness::new(1, 120000)?;
    let marker = harness.root.path().join("invocations");
    let release = harness.root.path().join("release");
    let mut child = harness.command("exit75", &marker, &release, 1)?;
    assert_eq!(complete(&mut child)?.code(), Some(75));
    assert_eq!(fs::read_to_string(&marker)?, "invoked\n");
    let report = harness.report()?;
    assert_eq!(report["requests"][0]["state"], "failed");
    assert_eq!(report["requests"][0]["exit_code"], 75);
    assert_eq!(report["events"].as_array().map(Vec::len), Some(4));
    assert_eq!(report["events"][2]["kind"], "command_started");
    assert_eq!(report["used_units"], 0);
    assert!(!serde_json::to_string(&report)?.contains("subprocess_fixture"));
    Ok(())
}

/// Trace: FR-005-AC-4, FR-005-AC-7
#[test]
fn exit_75_survives_forced_descendant_cleanup_and_reaps_its_watchdog() -> TestResult {
    let harness = Harness::new(1, 120000)?;
    let marker = harness.root.path().join("invocations");
    let descendant = marker.with_extension("descendant");
    let mut child = harness.command(
        "exit75-descendant",
        &marker,
        &harness.root.path().join("never-release"),
        1,
    )?;
    assert_eq!(
        complete_before(&mut child, Duration::from_secs(30))?.code(),
        Some(75)
    );
    assert_eq!(fs::read_to_string(&marker)?, "invoked\n");
    assert_eq!(harness.report()?["used_units"], 0);
    assert!(!fixture_alive(&descendant)?);
    Ok(())
}

fn submit_harness() -> Result<Harness, Box<dyn std::error::Error>> {
    let harness = Harness::new(1, 30_000)?;
    #[cfg(target_os = "linux")]
    fs::write(
        harness.state.join("host-namespace.json"),
        serde_json::to_vec(&json!({
            "boot_id": fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim(),
            "pid_namespace": fs::read_link("/proc/self/ns/pid")?.to_string_lossy(),
        }))?,
    )?;
    Ok(harness)
}

/// Trace: FR-005-AC-7
#[test]
fn a_signaled_command_returns_non_success() -> TestResult {
    let harness = Harness::new(1, 120000)?;
    let mut child = harness.command(
        "signal",
        &harness.root.path().join("signal"),
        &harness.root.path().join("release"),
        1,
    )?;
    assert_eq!(complete(&mut child)?.code(), Some(143));
    assert_eq!(harness.request(0)?["signal"], 15);
    assert_eq!(harness.report()?["used_units"], 0);
    Ok(())
}

/// Trace: FR-005-AC-1, FR-005-AC-2, FR-005-AC-5
#[test]
fn concurrent_clients_never_duplicate_a_lease_and_run_in_fifo_order() -> TestResult {
    let harness = Harness::new(1, 120000)?;
    let first_marker = harness.root.path().join("first");
    let second_marker = harness.root.path().join("second");
    let first_release = harness.root.path().join("release-first");
    let second_release = harness.root.path().join("release-second");
    let mut first = harness.command("block", &first_marker, &first_release, 1)?;
    observed(|| first_marker.exists());
    let mut second = harness.command("block", &second_marker, &second_release, 1)?;
    observed(|| {
        harness
            .request(1)
            .is_ok_and(|request| request["state"] == "queued")
    });
    assert_eq!(harness.report()?["used_units"], 1);
    assert!(!second_marker.exists());
    fs::write(&first_release, "release")?;
    assert!(complete(&mut first)?.success());
    observed(|| second_marker.exists());
    assert_eq!(harness.report()?["used_units"], 1);
    fs::write(&second_release, "release")?;
    assert!(complete(&mut second)?.success());
    let report = harness.report()?;
    let starts: Vec<_> = report["events"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|event| event["state"] == "running" && event["kind"] == "transition")
        .map(|event| event["request_id"].clone())
        .collect();
    assert_eq!(
        starts,
        vec![
            report["requests"][0]["request_id"].clone(),
            report["requests"][1]["request_id"].clone()
        ]
    );
    Ok(())
}

/// Trace: FR-005-AC-7
#[test]
fn submitted_command_survives_caller_exit_waits_with_real_code_and_notifies_once() -> TestResult {
    let harness = submit_harness()?;
    let notification = harness.root.path().join("notification");
    let notify_command = r#"printf '%s %s %s\n' "$1" "$2" "$3" >> "$IX_BUILD_NOTIFICATION_MARKER""#;
    let output = harness
        .cli()
        .args(["submit", "--owner", "fixture", "--ticket", "SWM-621"])
        .args(["--", "sh", "-c", "printf submitted-output; exit 75"])
        .env("IX_BUILD_NOTIFY_COMMAND", notify_command)
        .env("IX_BUILD_NOTIFICATION_MARKER", &notification)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let id = String::from_utf8(output.stdout)?
        .trim()
        .strip_prefix("request=")
        .ok_or("submit did not return the request id")?
        .to_owned();
    let waited = harness.cli().args(["wait", &id]).output()?;
    assert_eq!(waited.status.code(), Some(75));
    assert_eq!(waited.stdout, b"submitted-output");
    observed(|| {
        fs::read_to_string(&notification).is_ok_and(|text| {
            text.lines().count() == 1 && text.contains(&format!("{id} failed 75"))
        })
    });
    assert_eq!(harness.cli().args(["wait", &id]).status()?.code(), Some(75));
    assert_eq!(fs::read_to_string(&notification)?.lines().count(), 1);
    Ok(())
}

/// Trace: FR-005-AC-7. Provenance: SWM-621.
#[cfg(target_os = "linux")]
#[test]
fn submitted_unverified_namespace_is_refused_before_enqueue() -> TestResult {
    let harness = submit_harness()?;
    for marker in [None, Some("pid:[different]")] {
        if let Some(namespace) = marker {
            fs::write(
                harness.state.join("host-namespace.json"),
                serde_json::to_vec(&json!({
                    "boot_id": fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim(),
                    "pid_namespace": namespace,
                }))?,
            )?;
        } else {
            fs::remove_file(harness.state.join("host-namespace.json"))?;
        }
        let output = harness.cli().args(["submit", "--", "true"]).output()?;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("use ix-build run"));
        assert_eq!(
            harness.report()?["requests"].as_array().map(Vec::len),
            Some(0)
        );
    }
    Ok(())
}

/// Trace: FR-005-AC-4
#[test]
fn submitted_cancel_runs_one_notification_and_notification_failure_is_harmless() -> TestResult {
    let harness = submit_harness()?;
    let notification = harness.root.path().join("notification");
    let notify_command = r#"printf '%s %s %s\n' "$1" "$2" "$3" >> "$IX_BUILD_NOTIFICATION_MARKER""#;
    let output = harness
        .cli()
        .args(["submit", "--owner", "fixture", "--ticket", "SWM-621"])
        .arg("--notify-command")
        .arg(notify_command)
        .args(["--", "sleep", "60"])
        .env("IX_BUILD_NOTIFICATION_MARKER", &notification)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let id = String::from_utf8(output.stdout)?
        .trim()
        .strip_prefix("request=")
        .ok_or("submit did not return the request id")?
        .to_owned();
    observed(|| {
        harness
            .request(0)
            .is_ok_and(|request| request["state"] == "running")
    });
    observed(|| {
        harness
            .persisted()
            .is_ok_and(|state| state["requests"][0]["lease_record"]["command"]["pid"].is_u64())
    });
    let command_pid = i32::try_from(
        harness.persisted()?["requests"][0]["lease_record"]["command"]["pid"]
            .as_u64()
            .ok_or("command PID missing")?,
    )?;
    let cancelled = harness.cli().args(["cancel", &id]).output()?;
    assert!(cancelled.status.success());
    assert!(String::from_utf8_lossy(&cancelled.stdout).contains("cancelled: group gone"));
    assert_eq!(
        kill(Pid::from_raw(command_pid), None),
        Err(nix::errno::Errno::ESRCH)
    );
    assert_eq!(
        harness.cli().args(["wait", &id]).status()?.code(),
        Some(130)
    );
    assert_eq!(harness.request(0)?["state"], "cancelled");
    assert_eq!(harness.report()?["used_units"], 0);
    observed(|| {
        fs::read_to_string(&notification).is_ok_and(|text| {
            text.lines().count() == 1 && text.contains(&format!("{id} cancelled 130"))
        })
    });
    assert_eq!(fs::read_to_string(&notification)?.lines().count(), 1);

    let failed = harness
        .cli()
        .args(["submit", "--owner", "fixture", "--ticket", "SWM-621"])
        .args(["--notify-command", "exit 9", "--", "sh", "-c", "exit 75"])
        .output()?;
    assert!(
        failed.status.success(),
        "{}",
        String::from_utf8_lossy(&failed.stderr)
    );
    let failed_id = String::from_utf8(failed.stdout)?
        .trim()
        .strip_prefix("request=")
        .ok_or("submit did not return the request id")?
        .to_owned();
    assert_eq!(
        harness.cli().args(["wait", &failed_id]).status()?.code(),
        Some(75)
    );
    let request = harness.request(1)?;
    assert_eq!(request["request_id"], failed_id);
    assert_eq!(request["state"], "failed");
    assert_eq!(request["exit_code"], 75);
    Ok(())
}

/// Trace: FR-005-AC-4
#[test]
fn submitted_watchdog_failure_still_notifies_once() -> TestResult {
    let harness = submit_harness()?;
    let marker = harness.root.path().join("started");
    let release = harness.root.path().join("release");
    let notification = harness.root.path().join("notification");
    let notify_command = r#"printf '%s %s %s\n' "$1" "$2" "$3" >> "$IX_BUILD_NOTIFICATION_MARKER""#;
    let output = harness
        .cli()
        .args(["submit", "--owner", "fixture", "--ticket", "SWM-621"])
        .arg("--notify-command")
        .arg(notify_command)
        .arg("--")
        .arg(std::env::current_exe()?)
        .args(["--exact", "subprocess_fixture", "--ignored", "--nocapture"])
        .arg("--skip")
        .arg(&marker)
        .env("IX_BUILD_FIXTURE_MODE", "block")
        .env("IX_BUILD_FIXTURE_MARKER", &marker)
        .env("IX_BUILD_FIXTURE_RELEASE", &release)
        .env("IX_BUILD_NOTIFICATION_MARKER", &notification)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let id = String::from_utf8(output.stdout)?
        .trim()
        .strip_prefix("request=")
        .ok_or("submit did not return the request id")?
        .to_owned();
    observed(|| marker.exists());
    observed(|| {
        harness
            .persisted()
            .is_ok_and(|state| state["requests"][0]["lease_record"]["command"]["pid"].is_u64())
    });
    let command_pid = i32::try_from(
        harness.persisted()?["requests"][0]["lease_record"]["command"]["pid"]
            .as_u64()
            .ok_or("command PID missing")?,
    )?;
    let watchdog = harness.persisted()?["requests"][0]["watchdog"]["pid"]
        .as_u64()
        .ok_or("watchdog PID missing")?;
    kill(Pid::from_raw(i32::try_from(watchdog)?), Signal::SIGKILL)?;
    observed(|| {
        harness.persisted().is_ok_and(|state| {
            state["requests"][0]["supervision_detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("watchdog exited"))
        })
    });
    fs::write(&release, "finish after watchdog loss")?;
    assert_eq!(harness.cli().args(["wait", &id]).status()?.code(), Some(0));
    let request = harness.request(0)?;
    assert_eq!(request["state"], "succeeded");
    assert_eq!(harness.report()?["used_units"], 0);
    assert_eq!(
        kill(Pid::from_raw(command_pid), None),
        Err(nix::errno::Errno::ESRCH)
    );
    assert_eq!(
        request["supervision_warning"],
        "watchdog exited or its birth identity could not be verified; worker continued supervision"
    );
    observed(|| {
        fs::read_to_string(&notification).is_ok_and(|text| {
            text.lines().count() == 1 && text.contains(&format!("{id} succeeded 0"))
        })
    });
    assert_eq!(fs::read_to_string(&notification)?.lines().count(), 1);
    Ok(())
}

#[test]
fn queued_cancel_never_runs_the_command() -> TestResult {
    let harness = Harness::new(0, 120000)?;
    let marker = harness.root.path().join("must-not-run");
    let mut child = harness.command("block", &marker, &harness.root.path().join("release"), 1)?;
    observed(|| {
        harness
            .request(0)
            .is_ok_and(|request| request["state"] == "queued")
    });
    let request = harness.request(0)?;
    let id = request["request_id"].as_str().ok_or("ID missing")?;
    assert!(harness.cli().arg("cancel").arg(id).status()?.success());
    assert_eq!(complete(&mut child)?.code(), Some(130));
    assert!(!marker.exists());
    assert_eq!(harness.report()?["used_units"], 0);
    Ok(())
}

/// Trace: FR-005-AC-4
#[test]
fn hold_timeout_kills_the_group_before_releasing_capacity() -> TestResult {
    let harness = Harness::new(1, 3000)?;
    let marker = harness.root.path().join("started");
    let child = harness.command_with_stderr(
        "ignore-term",
        &marker,
        &harness.root.path().join("never-release"),
        1,
        Stdio::piped(),
    )?;
    observed(|| marker.exists());
    let descendant = marker.with_extension("descendant");
    observed(|| descendant.exists());
    assert_eq!(harness.report()?["used_units"], 1);
    let output = child.wait_with_output()?;
    assert_eq!(output.status.code(), Some(124));
    let run_output = String::from_utf8(output.stderr)?;
    let diagnostics = run_output
        .lines()
        .filter(|line| line.starts_with("ix-build: IB_HOLD_TIMEOUT "))
        .collect::<Vec<_>>();
    assert_eq!(diagnostics.len(), 1, "{run_output}");
    assert!(
        diagnostics[0].starts_with("ix-build: IB_HOLD_TIMEOUT request="),
        "{run_output}"
    );
    assert!(
        diagnostics[0].contains(" limit=policy.hold_ms=3000 measured="),
        "{run_output}"
    );
    assert!(
        diagnostics[0].contains(" (output_or_cpu_inactivity_ms) killed=pgid:"),
        "{run_output}"
    );
    assert_eq!(harness.request(0)?["state"], "timed_out");
    let request = harness.request(0)?;
    // The Rust test harness emits a startup line; it earns one interval, then stalls.
    assert_eq!(request["hold_extensions"], 1, "{request}");
    assert_eq!(request["code"], "IB_HOLD_TIMEOUT");
    assert_eq!(request["message"], diagnostics[0]);
    let reason = request["reason"]
        .as_str()
        .ok_or("reason missing")?
        .to_owned();
    assert!(reason.contains("hold_ms=3000 ms"), "{reason}");
    assert!(
        reason.contains("change the inactivity limit in policy hold_ms"),
        "{reason}"
    );
    assert_eq!(harness.report()?["used_units"], 0);
    assert!(!fixture_alive(&marker)?);
    assert!(!fixture_alive(&descendant)?);
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-650.
#[test]
fn hold_deadline_extends_on_output_progress_and_retains_partial_results() -> TestResult {
    let harness = Harness::new(1, 1000)?;
    let marker = harness.root.path().join("progress-started");
    let child = harness.command_with_stderr(
        "progress",
        &marker,
        &harness.root.path().join("unused-release"),
        1,
        Stdio::piped(),
    )?;
    observed(|| marker.exists());
    let output = child.wait_with_output()?;
    assert!(
        output.status.success(),
        "{}\nrequest={}",
        String::from_utf8_lossy(&output.stderr),
        harness.request(0)?
    );
    let warning = String::from_utf8(output.stderr)?;
    assert!(
        warning.contains("inactivity interval extended"),
        "{warning}"
    );

    let request = harness.request(0)?;
    assert_eq!(request["state"], "succeeded", "{request}");
    let id = request["request_id"].as_str().ok_or("request ID missing")?;
    let stdout = fs::read_to_string(harness.state.join(format!("{id}.stdout")))?;
    assert!(stdout.contains("partial-progress-"), "{stdout}");
    assert!(
        request["hold_extensions"]
            .as_u64()
            .ok_or("hold extension count missing")?
            >= 1,
        "{request}"
    );
    assert!(
        request["hold_output_bytes"]
            .as_u64()
            .ok_or("hold output byte count missing")?
            > 0,
        "{request}"
    );
    let persisted = harness.persisted()?;
    assert_eq!(
        persisted["requests"][0]["hold_extensions"], request["hold_extensions"],
        "{persisted}"
    );
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-650.
#[test]
fn hold_deadline_extends_on_silent_cpu_progress() -> TestResult {
    let harness = Harness::new(1, 300)?;
    let marker = harness.root.path().join("cpu-progress-started");
    let child = harness.command_with_stderr(
        "cpu-progress",
        &marker,
        &harness.root.path().join("unused-release"),
        1,
        Stdio::piped(),
    )?;
    observed(|| marker.exists());
    let output = child.wait_with_output()?;
    let request = harness.request(0)?;
    let id = request["request_id"].as_str().ok_or("request ID missing")?;
    let worker = fs::read_to_string(harness.state.join(format!("{id}.worker.stderr")))?;
    assert!(
        output.status.success(),
        "{}\nrequest={}\nworker={}",
        String::from_utf8_lossy(&output.stderr),
        request,
        worker
    );
    let warning = String::from_utf8(output.stderr)?;
    assert!(warning.contains("process CPU progressed"), "{warning}");

    assert_eq!(request["state"], "succeeded", "{request}");
    assert!(
        request["hold_extensions"].as_u64().unwrap_or(0) >= 2,
        "{request}"
    );
    assert!(
        request["hold_cpu_time_ms"].as_u64().unwrap_or(0) > 0,
        "{request}"
    );
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-650.
#[test]
fn inactivity_timeout_keeps_output_written_before_termination() -> TestResult {
    let harness = Harness::new(1, 1000)?;
    let marker = harness.root.path().join("partial-started");
    let child = harness.command_with_stderr(
        "progress-then-hang",
        &marker,
        &harness.root.path().join("unused-release"),
        1,
        Stdio::piped(),
    )?;
    observed(|| marker.exists());
    let output = child.wait_with_output()?;
    assert_eq!(output.status.code(), Some(124));
    let warning = String::from_utf8(output.stderr)?;
    assert!(
        warning.contains("inactivity interval extended"),
        "{warning}"
    );

    let request = harness.request(0)?;
    assert_eq!(request["state"], "timed_out", "{request}");
    assert_eq!(request["hold_extensions"], 1, "{request}");
    let id = request["request_id"].as_str().ok_or("request ID missing")?;
    let stdout = fs::read_to_string(harness.state.join(format!("{id}.stdout")))?;
    assert!(stdout.contains("partial-result-before-timeout"), "{stdout}");
    assert_eq!(harness.report()?["used_units"], 0);
    Ok(())
}

/// Trace: FR-005-AC-4
#[test]
fn supervisor_crash_keeps_lease_until_its_child_group_is_verified_stopped() -> TestResult {
    let harness = Harness::new(1, 120000)?;
    let marker = harness.root.path().join("started");
    let release = harness.root.path().join("release");
    let mut child = harness.command("block", &marker, &release, 1)?;
    observed(|| marker.exists());
    let state = harness.persisted()?;
    let pid = state["requests"][0]["worker"]["pid"]
        .as_u64()
        .ok_or("PID missing")?;
    #[cfg(target_os = "linux")]
    {
        let watchdog = state["requests"][0]["watchdog"]["pid"]
            .as_u64()
            .ok_or("watchdog missing")?;
        assert_eq!(
            fs::read_link(format!("/proc/{watchdog}/fd/0"))?,
            PathBuf::from("/dev/null")
        );
    }
    kill(Pid::from_raw(i32::try_from(pid)?), Signal::SIGKILL)?;
    observed(|| {
        harness
            .request(0)
            .is_ok_and(|request| request["suspect"] == true)
    });
    assert_eq!(harness.report()?["used_units"], 1);
    fs::write(&release, "release")?;
    assert_eq!(complete(&mut child)?.code(), Some(1));
    assert_eq!(harness.report()?["used_units"], 0);
    assert_eq!(fs::read_to_string(&marker)?, "invoked\n");
    Ok(())
}

/// Trace: FR-005-AC-3
#[test]
fn invalid_policy_and_oversized_request_are_rejected_without_execution() -> TestResult {
    let harness = Harness::new(1, 120000)?;
    let marker = harness.root.path().join("must-not-run");
    let mut child = harness.command("exit75", &marker, &harness.root.path().join("release"), 5)?;
    assert_eq!(complete(&mut child)?.code(), Some(2));
    assert!(!marker.exists());
    let mut policy: Value = serde_json::from_slice(&fs::read(&harness.config)?)?;
    // Additive policy fields are supported for rolling upgrades; an invalid
    // known field must still be rejected before execution.
    policy["hold_ms"] = json!("not a duration");
    fs::write(&harness.config, serde_json::to_vec(&policy)?)?;
    assert!(!harness.output("status")?.status.success());
    Ok(())
}

/// Trace: FR-005-AC-2, FR-005-AC-3
#[test]
fn live_capacity_shrink_reports_overcommit_and_preserves_running_command() -> TestResult {
    let harness = Harness::new(2, 120000)?;
    let marker = harness.root.path().join("started");
    let release = harness.root.path().join("release");
    let mut child = harness.command("block", &marker, &release, 2)?;
    observed(|| marker.exists());
    let mut policy: Value = serde_json::from_slice(&fs::read(&harness.config)?)?;
    policy["capacity_units"] = json!(1);
    let replacement = harness.root.path().join("policy.next");
    fs::write(&replacement, serde_json::to_vec(&policy)?)?;
    fs::rename(replacement, &harness.config)?;
    let report = harness.report()?;
    assert_eq!(report["used_units"], 2);
    assert_eq!(report["free_units"], 0);
    assert_eq!(report["overcommit_units"], 1);
    assert!(child.try_wait()?.is_none());
    fs::write(release, "release")?;
    assert!(complete(&mut child)?.success());
    assert_eq!(harness.report()?["used_units"], 0);
    Ok(())
}

/// Trace: FR-005-AC-4
#[test]
fn dead_queued_supervisor_is_restarted_without_duplicate_command_execution() -> TestResult {
    let harness = Harness::new(0, 120000)?;
    let marker = harness.root.path().join("started");
    let release = harness.root.path().join("release");
    let mut child = harness.command("block", &marker, &release, 1)?;
    observed(|| {
        harness.persisted().is_ok_and(|state| {
            let request = &state["requests"][0];
            let Some(id) = request["id"].as_str() else {
                return false;
            };
            fs::read(harness.state.join(format!("{id}.launch.json")))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .is_some_and(|claim| {
                    claim["worker"]["pid"].is_u64() && claim["worker"] == request["worker"]
                })
        })
    });
    let original = harness.persisted()?["requests"][0]["worker"]["pid"]
        .as_u64()
        .ok_or("PID missing")?;
    kill(Pid::from_raw(i32::try_from(original)?), Signal::SIGKILL)?;
    observed(|| {
        harness.persisted().is_ok_and(|state| {
            state["requests"][0]["worker"]["pid"]
                .as_u64()
                .is_some_and(|pid| pid != original)
        })
    });
    assert!(!marker.exists());
    let mut policy: Value = serde_json::from_slice(&fs::read(&harness.config)?)?;
    policy["capacity_units"] = json!(1);
    let replacement = harness.root.path().join("policy.next");
    fs::write(&replacement, serde_json::to_vec(&policy)?)?;
    fs::rename(replacement, &harness.config)?;
    observed(|| marker.exists());
    fs::write(release, "release")?;
    assert!(complete(&mut child)?.success());
    assert_eq!(fs::read_to_string(marker)?, "invoked\n");
    Ok(())
}

/// Trace: FR-005-AC-4
#[test]
fn policy_read_failure_stops_owned_work_and_retains_lease_until_recovery() -> TestResult {
    let harness = Harness::new(1, 120000)?;
    let marker = harness.root.path().join("started");
    let mut child = harness.command("block", &marker, &harness.root.path().join("release"), 1)?;
    observed(|| marker.exists());
    let worker = u32::try_from(
        harness.persisted()?["requests"][0]["worker"]["pid"]
            .as_u64()
            .ok_or("PID missing")?,
    )?;
    let original = fs::read(&harness.config)?;
    let replacement = harness.root.path().join("policy.next");
    fs::write(&replacement, "invalid json")?;
    fs::rename(&replacement, &harness.config)?;
    assert_eq!(complete(&mut child)?.code(), Some(2));
    observed(|| fixture_alive(&marker).is_ok_and(|alive| !alive) && !process_alive(worker));
    fs::write(&replacement, original)?;
    fs::rename(&replacement, &harness.config)?;
    observed(|| {
        harness
            .output("recover")
            .is_ok_and(|output| output.status.success())
            && harness
                .report()
                .is_ok_and(|report| report["used_units"] == 0)
    });
    assert_eq!(harness.request(0)?["state"], "failed");
    Ok(())
}

/// Trace: FR-005-AC-3, FR-005-AC-5
#[test]
fn relative_host_sample_paths_work_from_another_directory_and_prune_removes_logs() -> TestResult {
    let harness = Harness::new(1, 120000)?;
    let mut policy: Value = serde_json::from_slice(&fs::read(&harness.config)?)?;
    policy["sample_file"] = json!("sample.json");
    policy["disk_path"] = json!(".");
    fs::write(&harness.config, serde_json::to_vec(&policy)?)?;
    let marker = harness.root.path().join("invoked");
    let mut child = harness.command("exit75", &marker, &harness.root.path().join("release"), 1)?;
    assert_eq!(complete(&mut child)?.code(), Some(75));
    let request = harness.request(0)?;
    let id = request["request_id"].as_str().ok_or("ID missing")?;
    let log = harness.state.join(format!("{id}.stdout"));
    let worker_log = harness.state.join(format!("{id}.worker.stderr"));
    assert!(log.exists());
    assert!(worker_log.exists());
    assert!(harness.output("prune")?.status.success());
    assert!(!log.exists());
    assert!(!worker_log.exists());
    assert_eq!(harness.report()?["requests"], json!([]));
    assert_eq!(harness.report()?["pruned_events"], 4);
    Ok(())
}

/// Trace: FR-005-AC-4
#[test]
fn running_cancel_returns_cancelled_after_group_cleanup() -> TestResult {
    let harness = Harness::new(1, 120000)?;
    let marker = harness.root.path().join("started");
    let mut child = harness.command("block", &marker, &harness.root.path().join("release"), 1)?;
    observed(|| marker.exists());
    let request = harness.request(0)?;
    let id = request["request_id"].as_str().ok_or("ID missing")?;
    assert!(harness.cli().arg("cancel").arg(id).status()?.success());
    assert_eq!(complete(&mut child)?.code(), Some(130));
    assert_eq!(harness.request(0)?["state"], "cancelled");
    assert_eq!(harness.request(0)?["reason"], "cancelled");
    assert_eq!(harness.report()?["used_units"], 0);
    assert!(!fixture_alive(&marker)?);
    Ok(())
}

/// Provenance: SWM-394. Trace: FR-005-AC-4
#[test]
fn cancel_after_watchdog_loss_unlocks_a_moved_build_group_and_retains_its_record() -> TestResult {
    cancel_build_lock_scenario(false)
}

/// Provenance: SWM-394. Trace: FR-005-AC-4
#[cfg(target_os = "linux")]
#[test]
#[ignore = "native Linux user-systemd-bus nested-scope cancellation lane"]
fn cancel_cleans_a_nested_systemd_scope_and_retains_its_record() -> TestResult {
    cancel_build_lock_scenario(true)
}

fn cancel_build_lock_scenario(nested_scope: bool) -> TestResult {
    let harness = Harness::new(1, 120000)?;
    if nested_scope {
        let mut policy: Value = serde_json::from_slice(&fs::read(&harness.config)?)?;
        policy["memory_admission"] = json!("lease_accounted");
        policy["memory_budget_bytes"] = json!(16_000_000_000_u64);
        fs::write(&harness.config, serde_json::to_vec(&policy)?)?;
    }
    let marker = harness.root.path().join("moved-cargo");
    let build_lock = harness.root.path().join("target/debug/.cargo-lock");
    fs::create_dir_all(build_lock.parent().ok_or("lock parent missing")?)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&build_lock)?;
    let stderr = harness.root.path().join("moved-caller.stderr");
    let mut run = harness.cli();
    run.args(["run", "--owner", "cancel-lock", "--ticket", "SWM-394", "--"]);
    if nested_scope {
        run.args([
            "systemd-run",
            "--user",
            "--scope",
            "--quiet",
            "-p",
            "MemoryMax=16G",
            "-p",
            "MemorySwapMax=0",
            "--",
            "timeout",
            "60s",
        ]);
    }
    let mut child = run
        .arg(std::env::current_exe()?)
        .args([
            "--exact",
            "subprocess_fixture",
            "--ignored",
            "--nocapture",
            "--skip",
        ])
        .arg(&marker)
        .env(
            "IX_BUILD_FIXTURE_MODE",
            if nested_scope {
                "cancel-compiler"
            } else {
                "moved-cancel-compiler"
            },
        )
        .env("IX_BUILD_FIXTURE_MARKER", &marker)
        .env(
            "IX_BUILD_FIXTURE_RELEASE",
            harness.root.path().join("never-release"),
        )
        .env("IX_BUILD_FIXTURE_BUILD_LOCK", &build_lock)
        .stdout(Stdio::null())
        .stderr(fs::File::create(&stderr)?)
        .spawn()?;
    let descendant = marker.with_extension("descendant");
    observed(|| marker.exists() && descendant.exists());
    assert!(matches!(
        lock.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    // The child can publish its marker before the launch transaction commits.
    // Status intentionally serves the previous snapshot while that writer runs.
    observed(|| {
        harness
            .request(0)
            .is_ok_and(|row| row["lease_record"].is_object())
    });
    let request = harness.request(0)?;
    if nested_scope {
        assert!(
            matches!(
                request["lease_record"]["memory_enforcement"].as_str(),
                Some("systemd_scope" | "rss_watchdog")
            ),
            "outer lease must retain memory enforcement: {request}"
        );
    }
    let id = request["request_id"]
        .as_str()
        .ok_or("request ID missing")?
        .to_owned();
    let command_pid: i32 = fs::read_to_string(pid_file(&marker))?.parse()?;
    let compiler_pid: i32 = fs::read_to_string(pid_file(&descendant))?.parse()?;
    let launch_pid = i32::try_from(
        request["lease_record"]["command"]["pid"]
            .as_u64()
            .ok_or_else(|| format!("launch PID missing from committed lease: {request}"))?,
    )?;
    let group = nix::unistd::getpgid(Some(Pid::from_raw(command_pid)))?;
    if !nested_scope {
        assert_eq!(group.as_raw(), command_pid);
    }
    eprintln!(
        "nested_scope={nested_scope} command={command_pid} compiler={compiler_pid} group={group} lease={}",
        request["lease_record"]
    );
    assert_ne!(
        request["lease_record"]["command"]["pid"],
        harness.persisted()?["requests"][0]["watchdog"]["pid"]
    );
    let watchdog = harness.persisted()?["requests"][0]["watchdog"]["pid"]
        .as_u64()
        .ok_or("watchdog PID missing")?;
    if nested_scope {
        assert_eq!(
            group.as_raw(),
            launch_pid,
            "timeout must create the moved command group in the fixture"
        );
        assert_ne!(u64::try_from(group.as_raw())?, watchdog);
    }
    kill(Pid::from_raw(i32::try_from(watchdog)?), Signal::SIGKILL)?;
    assert!(matches!(
        lock.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    assert!(
        harness
            .cli()
            .args(["cancel", &id])
            .output()?
            .status
            .success()
    );
    assert_eq!(
        complete_before(&mut child, Duration::from_secs(8))?.code(),
        Some(130)
    );
    assert_eq!(
        nix::sys::signal::killpg(group, None),
        Err(nix::errno::Errno::ESRCH)
    );
    for pid in [launch_pid, command_pid, compiler_pid] {
        assert_eq!(
            kill(Pid::from_raw(pid), None),
            Err(nix::errno::Errno::ESRCH)
        );
    }
    lock.try_lock()
        .map_err(|error| format!("cancelled compiler still holds build lock: {error}"))?;
    lock.unlock()?;
    assert!(harness.output("recover")?.status.success());
    assert_eq!(
        harness.cli().args(["wait", &id]).output()?.status.code(),
        Some(130)
    );
    assert!(
        harness
            .cli()
            .args(["cancel", &id])
            .output()?
            .status
            .success()
    );
    let retained = harness.request(0)?;
    assert_eq!(retained["request_id"], id);
    assert_eq!(retained["state"], "cancelled");
    assert_eq!(retained["code"], "IB_CANCELLED");
    assert_eq!(harness.report()?["used_units"], 0);
    assert!(
        fs::read_to_string(stderr)?.contains(
            retained["message"]
                .as_str()
                .ok_or("cancel diagnostic missing")?
        )
    );
    Ok(())
}

/// Provenance: SWM-394.
/// Trace: FR-005-AC-4, FR-005-AC-7
#[test]
fn cancelling_a_compiling_cargo_lease_terms_then_kills_and_reaps_the_group() -> TestResult {
    let harness = Harness::new(1, 120000)?;
    let mut policy: Value = serde_json::from_slice(&fs::read(&harness.config)?)?;
    policy["termination_grace_ms"] = json!(1500);
    policy["memory_admission"] = json!("lease_accounted");
    policy["memory_budget_bytes"] = json!(16_000_000_000_u64);
    fs::write(&harness.config, serde_json::to_vec(&policy)?)?;
    let project = harness.root.path().join("compiling");
    fs::create_dir_all(project.join("src"))?;
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"cancel-compile-fixture\"\nversion = \"0.0.0\"\nedition = \"2024\"\n[workspace]\n",
    )?;
    fs::write(project.join("src/lib.rs"), "pub fn compiled() {}\n")?;
    fs::write(
        project.join("build.rs"),
        include_str!("fixtures/cancel-build.rs"),
    )?;
    let marker = harness.root.path().join("compiler");
    let descendant = marker.with_extension("descendant");
    let stderr = harness.root.path().join("caller.stderr");
    let mut child = harness
        .cli()
        .arg("run")
        .args(["--owner", "cancel-compilation", "--ticket", "SWM-394", "--"])
        .arg(env!("CARGO"))
        .args(["test", "--offline", "-j", "1", "--manifest-path"])
        .arg(project.join("Cargo.toml"))
        .args(["--", "--test-threads=4"])
        .env("CARGO_TARGET_DIR", project.join("target"))
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env("IX_BUILD_CANCEL_FIXTURE", std::env::current_exe()?)
        .env("IX_BUILD_FIXTURE_MARKER", &marker)
        .env(
            "IX_BUILD_FIXTURE_RELEASE",
            harness.root.path().join("never-release"),
        )
        .stdout(Stdio::null())
        .stderr(fs::File::create(&stderr)?)
        .spawn()?;
    observed(|| {
        match child.try_wait() {
            Ok(None) => {}
            Ok(Some(status)) => panic!(
                "compiling lease exited before cancellation: {status}: {}",
                fs::read_to_string(&stderr).unwrap_or_default()
            ),
            Err(error) => panic!("fixture runner wait failed: {error}"),
        }
        marker.exists() && descendant.exists()
    });
    let cargo_build_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(project.join("target/debug/.cargo-lock"))?;
    assert!(matches!(
        cargo_build_lock.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    let request = harness.request(0)?;
    assert_eq!(request["state"], "running");
    let id = request["request_id"].as_str().ok_or("request ID missing")?;
    let cargo_pid = i32::try_from(
        request["lease_record"]["command"]["pid"]
            .as_u64()
            .ok_or("Cargo PID missing")?,
    )?;
    let compiler_pid: i32 = fs::read_to_string(pid_file(&marker))?.parse()?;
    let descendant_pid: i32 = fs::read_to_string(pid_file(&descendant))?.parse()?;
    let group = nix::unistd::getpgid(Some(Pid::from_raw(compiler_pid)))?;
    let cancelled_at = Instant::now();
    // cancel now reports only after cleanup. Observe TERM grace while that
    // caller is still waiting, then assert its final terminal confirmation.
    let cancellation = harness
        .cli()
        .args(["cancel", id])
        .stdout(Stdio::piped())
        .spawn()?;
    observed(|| {
        pid_file(&marker).with_extension("term").exists()
            && pid_file(&descendant).with_extension("term").exists()
    });
    // Both TERM-resistant members must remain alive during the grace period.
    let grace_observation = Instant::now();
    while grace_observation.elapsed() < Duration::from_millis(750) {
        assert_eq!(kill(Pid::from_raw(compiler_pid), None), Ok(()));
        assert_eq!(kill(Pid::from_raw(descendant_pid), None), Ok(()));
        std::thread::sleep(Duration::from_millis(10));
    }
    let cancelled = cancellation.wait_with_output()?;
    assert!(cancelled.status.success());
    assert!(String::from_utf8_lossy(&cancelled.stdout).contains("cancelled: group gone"));
    assert_eq!(complete(&mut child)?.code(), Some(130));
    assert!(
        cancelled_at.elapsed() >= Duration::from_millis(1500),
        "KILL cleanup finished before the configured TERM grace"
    );
    assert_eq!(
        nix::sys::signal::killpg(group, None),
        Err(nix::errno::Errno::ESRCH)
    );
    for pid in [cargo_pid, compiler_pid, descendant_pid] {
        assert_eq!(
            kill(Pid::from_raw(pid), None),
            Err(nix::errno::Errno::ESRCH),
            "PID {pid} was not reaped"
        );
    }
    cargo_build_lock
        .try_lock()
        .map_err(|error| format!("Cargo build directory remained locked after cancel: {error}"))?;
    cargo_build_lock.unlock()?;
    let report = harness.report()?;
    let request = &report["requests"][0];
    assert_eq!(request["state"], "cancelled");
    assert_eq!(request["code"], "IB_CANCELLED");
    assert_eq!(report["used_units"], 0);
    let caller = fs::read_to_string(stderr)?;
    assert_eq!(
        caller
            .lines()
            .filter(|line| line.starts_with("ix-build: "))
            .collect::<Vec<_>>(),
        vec![request["message"].as_str().ok_or("diagnostic missing")?]
    );
    assert!(
        !caller.contains("watchdog supervision unavailable"),
        "{caller}"
    );
    let worker_output = fs::read_to_string(harness.state.join(format!("{id}.worker.stderr")))?;
    assert!(
        !worker_output.contains("watchdog supervision unavailable"),
        "{worker_output}"
    );
    assert!(
        report["events"]
            .as_array()
            .ok_or("events missing")?
            .iter()
            .any(|event| event["request_id"] == id
                && event["code"] == "IB_CANCELLED"
                && event["message"] == request["message"])
    );
    // A later request must compile in the same target instead of waiting on
    // the cancelled Cargo/rustc build-directory lock (fixture regression).
    let mut next = harness
        .cli()
        .args([
            "run",
            "--owner",
            "cancel-retry",
            "--ticket",
            "SWM-394",
            "--",
        ])
        .arg(env!("CARGO"))
        .args(["test", "--offline", "-j", "1", "--manifest-path"])
        .arg(project.join("Cargo.toml"))
        .args(["--", "--test-threads=4"])
        .env("CARGO_TARGET_DIR", project.join("target"))
        .env_remove("IX_BUILD_CANCEL_FIXTURE")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    assert!(complete(&mut next)?.success());
    assert_eq!(
        harness.report()?["requests"].as_array().map(Vec::len),
        Some(2)
    );
    assert!(harness.output("recover")?.status.success());
    assert_eq!(
        harness.cli().args(["wait", id]).output()?.status.code(),
        Some(130)
    );
    assert!(
        harness
            .cli()
            .args(["cancel", id])
            .output()?
            .status
            .success()
    );
    assert_eq!(harness.request(0)?["request_id"], id);
    assert_eq!(harness.request(0)?["code"], "IB_CANCELLED");
    Ok(())
}

/// Trace: FR-005-AC-4
#[test]
fn cancellation_after_supervisor_loss_stops_owned_descendants_and_preserves_unrelated_work()
-> TestResult {
    let harness = Harness::new(1, 120000)?;
    let marker = harness.root.path().join("owned");
    let descendant = marker.with_extension("descendant");
    let mut child = harness.command(
        "ignore-term",
        &marker,
        &harness.root.path().join("never-release"),
        1,
    )?;
    observed(|| marker.exists() && descendant.exists());
    let unrelated = harness.root.path().join("unrelated");
    let unrelated_release = harness.root.path().join("unrelated-release");
    let mut other = Command::new(std::env::current_exe()?)
        .arg("--exact")
        .arg("subprocess_fixture")
        .arg("--ignored")
        .arg("--nocapture")
        .arg("--skip")
        .arg(&unrelated)
        .env("IX_BUILD_FIXTURE_MODE", "block")
        .env("IX_BUILD_FIXTURE_MARKER", &unrelated)
        .env("IX_BUILD_FIXTURE_RELEASE", &unrelated_release)
        .process_group(0)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    observed(|| unrelated.exists());
    let request = harness.request(0)?;
    let id = request["request_id"].as_str().ok_or("ID missing")?;
    let pid = harness.persisted()?["requests"][0]["worker"]["pid"]
        .as_u64()
        .ok_or("PID missing")?;
    kill(Pid::from_raw(i32::try_from(pid)?), Signal::SIGKILL)?;
    assert!(harness.cli().arg("cancel").arg(id).status()?.success());
    assert_eq!(
        complete_before(&mut child, Duration::from_secs(30))?.code(),
        Some(130)
    );
    assert_eq!(harness.report()?["used_units"], 0);
    assert!(!fixture_alive(&marker)?);
    assert!(!fixture_alive(&descendant)?);
    assert!(fixture_alive(&unrelated)?);
    assert!(
        other.try_wait()?.is_none(),
        "watchdog cleanup affected an unrelated process group"
    );
    fs::write(unrelated_release, "release")?;
    assert!(complete(&mut other)?.success());
    Ok(())
}

/// Trace: FR-005-AC-4
#[test]
fn hold_deadline_survives_supervisor_loss_and_stops_term_resistant_descendants() -> TestResult {
    let harness = Harness::new(1, 4000)?;
    let marker = harness.root.path().join("owned");
    let descendant = marker.with_extension("descendant");
    let mut child = harness.command(
        "ignore-term",
        &marker,
        &harness.root.path().join("never-release"),
        1,
    )?;
    observed(|| marker.exists() && descendant.exists());
    let pid = harness.persisted()?["requests"][0]["worker"]["pid"]
        .as_u64()
        .ok_or("PID missing")?;
    kill(Pid::from_raw(i32::try_from(pid)?), Signal::SIGKILL)?;
    let status = complete_before(&mut child, Duration::from_secs(10)).map_err(|error| {
        std::io::Error::other(format!(
            "{error}; request={}",
            harness.request(0).unwrap_or_default()
        ))
    })?;
    assert_eq!(status.code(), Some(124));
    assert_eq!(harness.request(0)?["state"], "timed_out");
    let request = harness.request(0)?;
    let reason = request["reason"]
        .as_str()
        .ok_or("reason missing")?
        .to_owned();
    assert!(reason.contains("hold_timeout"), "{reason}");
    assert!(reason.contains("hold_ms=4000 ms"), "{reason}");
    assert!(
        reason.contains("change the inactivity limit in policy hold_ms"),
        "{reason}"
    );
    assert!(!fixture_alive(&marker)?);
    assert!(!fixture_alive(&descendant)?);
    assert_eq!(harness.report()?["used_units"], 0);
    Ok(())
}

#[test]
#[ignore = "subprocess workload, invoked by supervision tests"]
fn subprocess_fixture() -> TestResult {
    use std::os::fd::AsFd;
    use std::os::unix::fs::FileTypeExt;
    let stdin: fs::File = std::io::stdin().as_fd().try_clone_to_owned()?.into();
    assert!(
        stdin.metadata()?.file_type().is_char_device(),
        "workload inherited a coordination lock as stdin"
    );
    let mode = std::env::var("IX_BUILD_FIXTURE_MODE")?;
    if mode == "oom" || mode == "oom-fast" {
        #[cfg(target_os = "linux")]
        if let Some(marker) = std::env::var_os("IX_BUILD_FIXTURE_MARKER") {
            fs::write(marker, fs::read_to_string("/proc/self/cgroup")?)?;
        }
        let mut allocations = Vec::new();
        for index in 0..32 {
            allocations.push(vec![42_u8; 4 * 1024 * 1024]);
            std::hint::black_box(&allocations);
            if mode == "oom" && index == 3 {
                std::thread::sleep(Duration::from_secs(12));
            }
            if mode == "oom" {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        return Err("cgroup did not enforce the 64 MiB cap".into());
    }
    let marker =
        PathBuf::from(std::env::var_os("IX_BUILD_FIXTURE_MARKER").ok_or("marker missing")?);
    let release =
        PathBuf::from(std::env::var_os("IX_BUILD_FIXTURE_RELEASE").ok_or("release missing")?);
    let terminated = Arc::new(AtomicBool::new(false));
    if mode == "moved-cancel-compiler" {
        nix::unistd::setpgid(Pid::this(), Pid::this())?;
    }
    let _compiler_lock = if mode == "cancel-child" {
        if let Some(path) = std::env::var_os("IX_BUILD_FIXTURE_BUILD_LOCK") {
            let file = OpenOptions::new().read(true).write(true).open(path)?;
            file.lock()?;
            Some(file)
        } else {
            None
        }
    } else {
        None
    };
    if matches!(
        mode.as_str(),
        "ignore-term"
            | "leaf-ignore-term"
            | "cancel-compiler"
            | "moved-cancel-compiler"
            | "cancel-child"
    ) {
        signal_hook::flag::register(signal_hook::consts::SIGTERM, terminated.clone())?;
    }
    if matches!(
        mode.as_str(),
        "ignore-term" | "exit75-descendant" | "cancel-compiler" | "moved-cancel-compiler"
    ) {
        let descendant = marker.with_extension("descendant");
        Command::new(std::env::current_exe()?)
            .arg("--exact")
            .arg("subprocess_fixture")
            .arg("--ignored")
            .arg(if mode == "ignore-term" {
                "--quiet"
            } else {
                "--nocapture"
            })
            .arg("--skip")
            .arg(&descendant)
            .env(
                "IX_BUILD_FIXTURE_MODE",
                if matches!(mode.as_str(), "cancel-compiler" | "moved-cancel-compiler") {
                    "cancel-child"
                } else {
                    "leaf-ignore-term"
                },
            )
            .env("IX_BUILD_FIXTURE_MARKER", &descendant)
            .spawn()?;
        observed(|| descendant.exists());
    }
    fs::write(pid_file(&marker), std::process::id().to_string())?;
    if let Some(context) = std::env::var_os("IX_DRAIN_CONTEXT") {
        fs::write(marker.with_extension("context"), context.as_encoded_bytes())?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(&marker)?;
    writeln!(file, "invoked")?;
    file.sync_all()?;
    match mode.as_str() {
        "nested-gate" => {
            let metadata = Command::new("cargo")
                .args(["metadata", "--no-deps", "--format-version", "1"])
                .output()?;
            assert!(
                metadata.status.success(),
                "{}",
                String::from_utf8_lossy(&metadata.stderr)
            );
            let metadata: Value = serde_json::from_slice(&metadata.stdout)?;
            assert_eq!(metadata["packages"][0]["name"], "nested-smoke");
            let binary = std::env::var_os("IX_NESTED_BINARY").ok_or("nested binary missing")?;
            let literal = Command::new(&binary)
                .args(["run", "--", "/usr/bin/printf", "%s\n", "-j", "99"])
                .output()?;
            assert!(
                literal.status.success(),
                "{}",
                String::from_utf8_lossy(&literal.stderr)
            );
            assert_eq!(literal.stdout, b"-j\n99\n");
            for _ in 0..2 {
                let output = Command::new(&binary)
                    .args([
                        "run",
                        "--owner",
                        "nested-fixture",
                        "--",
                        "cargo",
                        "check",
                        "--offline",
                        "-j",
                        "3",
                    ])
                    .output()?;
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(!String::from_utf8_lossy(&output.stderr).contains("request="));
            }
            fs::write(
                "build.rs",
                r#"fn main() {
                assert_eq!(std::env::var("CARGO_BUILD_JOBS").as_deref(), Ok("1"));
                assert_eq!(std::env::var("RUST_TEST_THREADS").as_deref(), Ok("1"));
            }"#,
            )?;
            let real_cargo = std::env::var_os("IX_BUILD_REAL_CARGO").ok_or("real cargo missing")?;
            let limited = Command::new(&binary)
                .args([
                    "run",
                    "--",
                    "env",
                    "CARGO_BUILD_JOBS=1",
                    "RUST_TEST_THREADS=1",
                ])
                .arg(real_cargo)
                .args(["check", "--offline"])
                .output()?;
            assert!(
                limited.status.success(),
                "{}",
                String::from_utf8_lossy(&limited.stderr)
            );
            println!("nested gate stdout reached caller");
            eprintln!("nested gate stderr reached caller");
        }
        "churn" => {
            for _ in 0..12_000 {
                assert!(Command::new("/usr/bin/true").status()?.success());
            }
        }
        "nested-failure" => {
            use std::os::unix::process::ExitStatusExt;
            let output = Command::new("cargo").arg("inner-failure").output()?;
            assert_eq!(output.status.code(), Some(1));
            assert_eq!(output.status.signal(), None);
            assert!(output.stderr.is_empty());
            fs::write(&release, "inner failed but outer survived")?;
        }
        "exit75" | "exit75-descendant" => std::process::exit(75),
        "signal" => {
            kill(Pid::this(), Signal::SIGTERM)?;
        }
        "progress" => {
            for index in 0..14 {
                println!("partial-progress-{index}");
                std::io::stdout().flush()?;
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        "progress-then-hang" => {
            println!("partial-result-before-timeout");
            std::io::stdout().flush()?;
            loop {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        "cpu-progress" => {
            let deadline = std::time::Instant::now() + Duration::from_millis(1_200);
            let mut value = 1_u64;
            while std::time::Instant::now() < deadline {
                value = std::hint::black_box(value.wrapping_mul(31).wrapping_add(7));
            }
            std::hint::black_box(value);
        }
        "block"
        | "ignore-term"
        | "leaf-ignore-term"
        | "cancel-compiler"
        | "moved-cancel-compiler"
        | "cancel-child" => {
            while !release.exists() {
                if terminated.swap(false, Ordering::Relaxed) {
                    fs::write(pid_file(&marker).with_extension("term"), "TERM observed")?;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        _ => return Err("unknown fixture mode".into()),
    }
    Ok(())
}

/// Trace: FR-005-AC-4, FR-015-AC-8. Provenance: SWM-564.
#[test]
fn jobsfit_usual_lane_command_reaches_real_cargo_and_test_child() -> TestResult {
    let real_cargo = match std::env::var_os("IX_BUILD_SMOKE_REAL_CARGO") {
        Some(path) => PathBuf::from(path),
        None => {
            let output = Command::new("rustup").args(["which", "cargo"]).output()?;
            assert!(output.status.success(), "rustup which cargo failed");
            PathBuf::from(String::from_utf8(output.stdout)?.trim())
        }
    };
    for (ceiling, per_job, granted) in [
        (26_000_000_000_u64, 10_000_000_000_u64, 2),
        (25_769_000_000, 8_000_000_000, 3),
    ] {
        for prefix in [
            vec![],
            vec!["env", "TMPDIR=/var/tmp"],
            vec![
                "env",
                "-u",
                "CARGO_BUILD_JOBS",
                "--unset=RUST_TEST_THREADS",
                "CARGO_BUILD_JOBS=4",
                "RUST_TEST_THREADS=4",
                "TMPDIR=/var/tmp",
            ],
        ] {
            let harness = Harness::new(4, 120_000)?;
            let mut policy: Value = serde_json::from_slice(&fs::read(&harness.config)?)?;
            policy["memory_admission"] = json!("lease_accounted");
            policy["memory_budget_bytes"] = json!(52_000_000_000_u64);
            policy["max_request_memory"] = json!(ceiling);
            policy["memory_limit_per_job_bytes"] = json!(per_job);
            policy["memory_reserve_per_job_bytes"] = json!(750_000_000);
            policy["cargo_build_jobs"] = json!(4);
            policy["rust_test_threads"] = json!(4);
            policy["real_cargo"] = json!(real_cargo);
            fs::write(&harness.config, serde_json::to_vec(&policy)?)?;
            let project = harness.root.path().join("project");
            fs::create_dir_all(project.join("src"))?;
            fs::write(
                project.join("Cargo.toml"),
                "[package]\nname=\"jobsfit-smoke\"\nversion=\"0.0.0\"\nedition=\"2024\"\n[workspace]\n",
            )?;
            fs::write(
                project.join("build.rs"),
                r#"fn main() { assert_eq!(std::env::var("NUM_JOBS").unwrap(), std::env::var("EXPECTED_JOBS").unwrap()); }"#,
            )?;
            fs::write(
                project.join("src/lib.rs"),
                r#"#[test] fn child_jobs() { assert_eq!(std::env::var("CARGO_BUILD_JOBS").unwrap(), std::env::var("EXPECTED_JOBS").unwrap()); assert_eq!(std::env::var("RUST_TEST_THREADS").unwrap(), std::env::var("EXPECTED_JOBS").unwrap()); }"#,
            )?;
            // The real command shape used by lanes, including CLI overrides of env.
            let mut command = harness.cli();
            command
                .args(["run", "--class", "point", "--ticket", "SWM-564", "--"])
                .args(prefix);
            let output = command
                .args([
                    "cargo",
                    "test",
                    "--offline",
                    "-j",
                    "4",
                    "--",
                    "--test-threads=4",
                ])
                .current_dir(&project)
                .env_remove("IX_BUILD_LEASE")
                .env_remove("LOCKED_BUILD_LEASE")
                .env("CARGO_BUILD_JOBS", "4")
                .env("RUST_TEST_THREADS", "4")
                .env("EXPECTED_JOBS", granted.to_string())
                .env("CARGO_TARGET_DIR", harness.root.path().join("target"))
                .env("CARGO_INCREMENTAL", "0")
                .output()?;
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains(&format!("jobs requested=4 granted={granted}")),
                "{stderr}"
            );
            assert!(
                stderr.contains(&format!("per_job_limit_bytes={per_job}")),
                "{stderr}"
            );
            assert!(
                stderr.contains(&format!("request_memory_ceiling={ceiling}")),
                "{stderr}"
            );
            let status = harness.report()?;
            assert_eq!(status["requests"][0]["requested_jobs"], 4);
            assert_eq!(status["requests"][0]["granted_jobs"], granted);
            assert_eq!(
                status["requests"][0]["granted_memory_bytes"],
                u64::try_from(granted)? * per_job
            );
        }
    }
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-571.
#[test]
fn shim_metadata_stdout_round_trips_without_admission() -> TestResult {
    let root = tempfile::tempdir()?;
    let shim = root.path().join("cargo");
    std::os::unix::fs::symlink(smoke_binary(), &shim)?;
    let real = Command::new("rustup").args(["which", "cargo"]).output()?;
    assert!(real.status.success());
    let project = root.path().join("project");
    fs::create_dir_all(project.join("src"))?;
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"metadata-smoke\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
    )?;
    fs::write(project.join("src/lib.rs"), "")?;
    let forbidden = root.path().join("must-not-create");
    let output = Command::new(shim)
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(project)
        .env(
            "IX_BUILD_REAL_CARGO",
            String::from_utf8(real.stdout)?.trim(),
        )
        .env("IX_BUILD_STATE", &forbidden)
        .env("IX_BUILD_CONFIG", forbidden.join("policy.json"))
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(metadata["packages"][0]["name"], "metadata-smoke");
    assert!(!forbidden.exists());
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-571.
#[test]
fn nested_gate_reuses_one_lease_and_streams_both_outputs() -> TestResult {
    let harness = Harness::new(3, 30_000)?;
    let real = Command::new("rustup").args(["which", "cargo"]).output()?;
    assert!(real.status.success());
    let real = String::from_utf8(real.stdout)?;
    let mut policy: Value = serde_json::from_slice(&fs::read(&harness.config)?)?;
    policy["real_cargo"] = json!(real.trim());
    policy["owner_running_share"] = json!(1);
    policy["cargo_build_jobs"] = json!(3);
    policy["rust_test_threads"] = json!(4);
    fs::write(&harness.config, serde_json::to_vec(&policy)?)?;
    let project = harness.root.path().join("project");
    fs::create_dir_all(project.join("src"))?;
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"nested-smoke\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
    )?;
    fs::write(project.join("src/lib.rs"), "pub fn smoke() {}\n")?;
    let shim = harness.root.path().join("shim");
    fs::create_dir(&shim)?;
    std::os::unix::fs::symlink(smoke_binary(), shim.join("cargo"))?;
    let path = std::env::join_paths(std::iter::once(shim).chain(std::env::split_paths(
        &std::env::var_os("PATH").ok_or("PATH missing")?,
    )))?;
    let output = harness
        .cli()
        .args(["run", "--owner", "nested-fixture", "--units", "3", "--"])
        .arg(std::env::current_exe()?)
        .args(["--exact", "subprocess_fixture", "--ignored", "--nocapture"])
        .current_dir(project)
        .env("IX_BUILD_FIXTURE_MODE", "nested-gate")
        .env(
            "IX_BUILD_FIXTURE_MARKER",
            harness.root.path().join("marker"),
        )
        .env(
            "IX_BUILD_FIXTURE_RELEASE",
            harness.root.path().join("release"),
        )
        .env("IX_NESTED_BINARY", smoke_binary())
        .env("PATH", path)
        .env_remove("IX_BUILD_REQUEST_ID")
        .env_remove("IX_BUILD_LEASE_STATE")
        .env_remove("IX_BUILD_LEASE")
        .env_remove("LOCKED_BUILD_LEASE")
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("nested gate stdout reached caller"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("nested gate stderr reached caller"));
    let report = harness.report()?;
    assert_eq!(
        report["requests"]
            .as_array()
            .ok_or("requests missing")?
            .len(),
        1,
        "{report}"
    );
    assert_eq!(report["requests"][0]["state"], "succeeded");
    assert_eq!(report["used_units"], 0);
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-561.
#[test]
fn status_exits_cleanly_when_downstream_stdout_is_closed() -> TestResult {
    let harness = Harness::new(1, 30_000)?;
    let (reader, writer) = nix::unistd::pipe()?;
    drop(reader);
    let output = harness
        .cli()
        .arg("status")
        .stdout(Stdio::from(writer))
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert!(!stderr.contains("IB_STATE_UNAVAILABLE"), "{stderr}");
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-472.
#[test]
fn cancel_prints_group_gone_only_after_terminal_cancelled_state() -> TestResult {
    let harness = Harness::new(1, 30_000)?;
    let marker = harness.root.path().join("cancel-marker");
    let mut child = harness.command("block", &marker, &harness.root.path().join("never"), 1)?;
    observed(|| marker.exists());
    let row = harness.request(0)?;
    let id = row["request_id"].as_str().ok_or("id missing")?;
    let output = harness.cli().args(["cancel", id]).output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout)?,
        format!("cancelled: group gone request={id}\n")
    );
    assert_eq!(harness.request(0)?["state"], "cancelled");
    assert!(!fixture_alive(&marker)?);
    assert_eq!(complete(&mut child)?.code(), Some(130));
    Ok(())
}

/// Trace: FR-005-AC-4. Provenance: SWM-622.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires IX_BUILD_COMPAT_BINARY pointing to a released ix-build binary"]
fn mixed_version_writers_preserve_active_and_queued_commands() -> TestResult {
    let released =
        PathBuf::from(std::env::var_os("IX_BUILD_COMPAT_BINARY").ok_or("compat binary missing")?);
    for coexisting in [false, true] {
        for (first, second) in [
            (released.clone(), smoke_binary()),
            (smoke_binary(), released.clone()),
        ] {
            let harness = Harness::new(1, 120_000)?;
            let start = |binary: &Path,
                         marker: &Path,
                         release: &Path|
             -> Result<Child, Box<dyn std::error::Error>> {
                Ok(Command::new(binary)
                    .arg("--state")
                    .arg(&harness.state)
                    .arg("--config")
                    .arg(&harness.config)
                    .args(["run", "--owner", "fixture", "--ticket", "SWM-622", "--"])
                    .arg(std::env::current_exe()?)
                    .args(["--exact", "subprocess_fixture", "--ignored", "--nocapture"])
                    .env("IX_BUILD_FIXTURE_MODE", "block")
                    .env("IX_BUILD_FIXTURE_MARKER", marker)
                    .env("IX_BUILD_FIXTURE_RELEASE", release)
                    .stdout(Stdio::null())
                    .stderr(Stdio::inherit())
                    .spawn()?)
            };
            let marker1 = harness.root.path().join("first");
            let release1 = harness.root.path().join("release-first");
            let marker2 = harness.root.path().join("second");
            let release2 = harness.root.path().join("release-second");
            let mut child1 = start(&first, &marker1, &release1)?;
            observed(|| marker1.exists());
            if coexisting {
                // Establish the already-deployed coexistence shape under its lock,
                // using the real running writer's records rather than synthesized identities.
                let lock = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(harness.state.join("lock"))?;
                lock.lock()?;
                let state = harness.persisted()?;
                let requests: serde_json::Map<String, Value> = state["requests"]
                    .as_array()
                    .ok_or("requests absent")?
                    .iter()
                    .map(|r| Ok((r["id"].as_str().ok_or("id absent")?.to_owned(), json!([r]))))
                    .collect::<Result<_, Box<dyn std::error::Error>>>()?;
                let events: serde_json::Map<String, Value> = state["events"]
                    .as_array()
                    .ok_or("events absent")?
                    .iter()
                    .map(|e| {
                        Ok((
                            e["event_id"].as_str().ok_or("event id absent")?.to_owned(),
                            json!([e]),
                        ))
                    })
                    .collect::<Result<_, Box<dyn std::error::Error>>>()?;
                fs::copy(
                    harness.state.join("metrics.json"),
                    harness.state.join("metrics-v2.json"),
                )?;
                fs::write(
                    harness.state.join("state-v2.json"),
                    serde_json::to_vec(&json!({
                        "schema_version":1,"store_id":state["store_id"],"requests":requests,"events":events
                    }))?,
                )?;
                fs::write(
                    harness.state.join("coexistence.json"),
                    serde_json::to_vec(&json!({
                        "schema_version":1,"store_id":state["store_id"],"baseline_event_sequence":0
                    }))?,
                )?;
                drop(lock);
            }
            let mut child2 = start(&second, &marker2, &release2)?;
            observed(|| {
                harness.report().is_ok_and(|report| {
                    report["requests"].as_array().is_some_and(|rows| {
                        rows.len() == 2
                            && rows.iter().all(|row| {
                                row["pid_namespace"].as_str().is_some()
                                    && row["current_blocked_reasons"].as_array().is_some_and(
                                        |reasons| {
                                            reasons.iter().all(|reason| {
                                                reason["reason"]
                                                    != "legacy_worker_requires_reattach"
                                            })
                                        },
                                    )
                            })
                    })
                })
            });
            fs::write(&release1, "release")?;
            assert!(complete(&mut child1)?.success());
            observed(|| marker2.exists());
            fs::write(&release2, "release")?;
            assert!(complete(&mut child2)?.success());
            let report = harness.report()?;
            assert_eq!(report["used_units"], 0);
            for request in report["requests"].as_array().ok_or("missing requests")? {
                assert_eq!(request["state"], "succeeded", "{request}");
                assert!(request["code"].is_null(), "{request}");
            }
        }
    }
    Ok(())
}
