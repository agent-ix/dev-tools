// SPDX-License-Identifier: MIT
//! Real default-path commands in a private Linux user/mount namespace.
#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-436.
#[test]
#[ignore = "native Linux namespace lane: requires unprivileged user/mount namespaces and mount"]
fn isolated_default_and_explicit_namespace_metrics() -> Result {
    let output = Command::new("unshare")
        .args([
            "--user",
            "--map-root-user",
            "--mount",
            "--propagation",
            "private",
        ])
        .arg(std::env::current_exe()?)
        .args([
            "--exact",
            "namespace_fixture_child",
            "--ignored",
            "--nocapture",
            "--test-threads=4",
        ])
        .env("IX_BUILD_NAMESPACE_FIXTURE", "1")
        .env(
            "IX_BUILD_PARENT_USER_NAMESPACE",
            fs::read_link("/proc/self/ns/user")?,
        )
        .env(
            "IX_BUILD_PARENT_MOUNT_NAMESPACE",
            fs::read_link("/proc/self/ns/mnt")?,
        )
        .output()?;
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// Trace: FR-011-AC-7, FR-005-AC-4. Provenance: SWM-436.
#[test]
#[ignore = "owned child of isolated_default_and_explicit_namespace_metrics; never run directly"]
fn namespace_fixture_child() -> Result {
    assert_eq!(
        std::env::var("IX_BUILD_NAMESPACE_FIXTURE").as_deref(),
        Ok("1")
    );
    assert_eq!(nix::unistd::geteuid().as_raw(), 0);
    for (namespace, variable) in [
        ("user", "IX_BUILD_PARENT_USER_NAMESPACE"),
        ("mnt", "IX_BUILD_PARENT_MOUNT_NAMESPACE"),
    ] {
        let parent = std::env::var_os(variable).ok_or("parent namespace identity required")?;
        assert_ne!(
            fs::read_link(format!("/proc/self/ns/{namespace}"))?,
            PathBuf::from(parent),
            "refusing to mount in the parent's namespace"
        );
    }
    let mounted = Command::new("mount")
        .args(["-t", "tmpfs", "-o", "mode=1777,size=64m", "tmpfs", "/tmp"])
        .output()?;
    assert!(
        mounted.status.success(),
        "{}",
        String::from_utf8_lossy(&mounted.stderr)
    );
    std::env::set_current_dir("/")?;
    let scratch = tempfile::tempdir_in("/tmp")?;
    let binary = std::env::var_os("IX_BUILD_METRICS_TEST_BINARY")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_ix-build")));
    let executable = scratch.path().join("ix-build");
    let legacy_command = scratch.path().join("locked-build");
    symlink(binary, &executable)?;
    symlink(&executable, &legacy_command)?;
    let home = scratch.path().join("home");
    fs::create_dir(&home)?;
    let new = Path::new("/tmp/ix-build-0");
    let legacy = Path::new("/tmp/locked-build-0");
    for reverse in [false, true] {
        let (real, alias) = if reverse {
            (new, legacy)
        } else {
            (legacy, new)
        };
        fs::DirBuilder::new().mode(0o700).create(real)?;
        symlink(real, alias)?;
        let policy = br#"{"host":"namespace-fixture","capacity_units":1,"maximum_units":1,"disk_path":"/tmp","cache":{"enabled":false}}"#;
        fs::write(real.join("policy.json"), policy)?;
        // Hand-written legacy state/ledger; do not generate them with the producer.
        let state = serde_json::json!({
            "schema_version":1,"store_id":"0123456789abcdef0123456789abcdef",
            "config_path":real.join("policy.json"),"host":"namespace-fixture",
            "boot_time":0,"next_sequence":1,"next_event":1,"pruned_events":0,
            "requests":[],"events":[]
        });
        let state_bytes = serde_json::to_vec(&state)?;
        fs::write(real.join("state.json"), &state_bytes)?;
        let ledger = br#"{"store_id":"0123456789abcdef0123456789abcdef","last_event_sequence":0}"#;
        fs::write(real.join("metrics.json"), ledger)?;
        let host_namespace = serde_json::json!({
            "boot_id":fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim(),
            "pid_namespace":fs::read_link("/proc/self/ns/pid")?
        });
        fs::write(
            real.join("host-namespace.json"),
            serde_json::to_vec(&host_namespace)?,
        )?;
        fs::write(real.join("lock"), b"shared inode")?;
        let inode = fs::metadata(real.join("lock"))?.ino();
        for selection in [
            Selection::Default,
            Selection::Flag(new),
            Selection::Flag(legacy),
            Selection::Env(new),
            Selection::Env(legacy),
        ] {
            for command in ["metrics-collect", "metrics-publish", "metrics"] {
                let output_path = scratch.path().join(format!("{reverse}-{command}.prom"));
                let mut invocation = invoke(&legacy_command, &home, selection);
                invocation.arg(command);
                if command != "metrics-collect" {
                    invocation.arg("--output").arg(&output_path);
                }
                let output = invocation.output()?;
                assert_success(&output, command, selection, reverse);
                let text = if command == "metrics" {
                    assert!(output.stdout.is_empty());
                    fs::read_to_string(&output_path)?
                } else {
                    String::from_utf8(output.stdout)?
                };
                assert!(
                    text.contains("ix_build_state_dir_free_bytes{host=\"namespace-fixture\"}"),
                    "missing fixture metrics: {command} {selection:?} reverse={reverse}"
                );
                assert!(text.contains("# ix-build-checkpoint {\"store_id\":\"0123456789abcdef0123456789abcdef\",\"sequence\":0}"));
                if command != "metrics-collect" {
                    assert!(
                        text.contains("ix_build_export_error{host=\"namespace-fixture\"} 0"),
                        "collector failed: {text}"
                    );
                    assert_eq!(fs::read_to_string(&output_path)?, text);
                    let checkpoint: serde_json::Value =
                        serde_json::from_slice(&fs::read(real.join("exported.json"))?)?;
                    assert_eq!(
                        checkpoint,
                        serde_json::json!({"store_id":"0123456789abcdef0123456789abcdef","sequence":0})
                    );
                }
            }
            let report = invoke(&legacy_command, &home, selection)
                .args(["recover", "--dry-run"])
                .output()?;
            assert_success(&report, "recover --dry-run", selection, reverse);
            let report: serde_json::Value = serde_json::from_slice(&report.stdout)?;
            assert_eq!(report, serde_json::json!({"dry_run":true,"decisions":[]}));
            let status = invoke(&legacy_command, &home, selection)
                .arg("status")
                .output()?;
            assert_success(&status, "status", selection, reverse);
            let status: serde_json::Value = serde_json::from_slice(&status.stdout)?;
            assert_eq!(status["state_path"], real.to_str().ok_or("fixture path")?);
            assert_eq!(fs::read(real.join("state.json"))?, state_bytes);
            assert_eq!(fs::read(real.join("policy.json"))?, policy);
            assert_eq!(fs::read(real.join("metrics.json"))?, ledger);
            assert_eq!(fs::metadata(real.join("lock"))?.ino(), inode);
        }
        // Recreated temporary policy links must find the durable HOME policy.
        let durable_policy = home.join(".ix/ix-build/policy.json");
        let durable_bytes = fs::read(&durable_policy)?;
        fs::remove_file(real.join("policy.json"))?;
        let restored = invoke(&legacy_command, &home, Selection::Default)
            .arg("status")
            .output()?;
        assert_success(
            &restored,
            "status after temporary policy loss",
            Selection::Default,
            reverse,
        );
        assert_eq!(
            real.join("policy.json").canonicalize()?,
            durable_policy.canonicalize()?
        );
        assert_eq!(fs::read(&durable_policy)?, durable_bytes);
        let collected = invoke(&legacy_command, &home, Selection::Default)
            .arg("metrics-collect")
            .output()?;
        assert_success(
            &collected,
            "metrics after temporary policy loss",
            Selection::Default,
            reverse,
        );
        assert!(
            String::from_utf8_lossy(&collected.stdout)
                .contains("ix_build_state_dir_free_bytes{host=\"namespace-fixture\"}")
        );
        // Arbitrary aliases retain strict rejection; only the two namespace names qualify.
        let foreign = scratch.path().join("custom-state");
        symlink(real, &foreign)?;
        let denied = invoke(&legacy_command, &home, Selection::Flag(&foreign))
            .arg("metrics-collect")
            .output()?;
        assert_eq!(denied.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&denied.stderr).contains("IB_STATE_UNAVAILABLE"));
        fs::remove_file(foreign)?;
        fs::remove_file(alias)?;
        fs::remove_dir_all(real)?;
        // Clear only this isolated HOME's links before reversing namespace direction.
        fs::remove_dir_all(&home)?;
        fs::create_dir(&home)?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum Selection<'a> {
    Default,
    Flag(&'a Path),
    Env(&'a Path),
}

fn invoke(binary: &Path, home: &Path, selection: Selection<'_>) -> Command {
    let mut command = Command::new(binary);
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home);
    match selection {
        Selection::Default => {}
        Selection::Flag(path) => {
            command.arg("--state").arg(path);
        }
        Selection::Env(path) => {
            command.env("IX_BUILD_STATE", path);
        }
    }
    command
}

fn assert_success(output: &Output, command: &str, selection: Selection<'_>, reverse: bool) {
    assert!(
        output.status.success(),
        "{command} {selection:?} reverse={reverse}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("IB_STATE_UNAVAILABLE"));
}
