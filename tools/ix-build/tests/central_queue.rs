// SPDX-License-Identifier: MIT
//! Central queue end to end: one server, two host agents, unchanged `ix-build run` callers.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Guard(Child);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn base(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ix-build"));
    command
        .env("HOME", home)
        .env("USER", "qa")
        .env("IX_BUILD_STATE", home.join(".ix/ix-build/state"))
        .env_remove("IX_BUILD_CONFIG")
        .env_remove("IX_BUILD_LEASE")
        .env_remove("IX_BUILD_QUEUE")
        .env_remove("IX_BUILD_OWNER")
        .env_remove("IX_BUILD_TICKET")
        .env_remove("IX_BUILD_CLASS");
    command
}

/// A host home whose policy admits one unit at a time.
fn host_home(root: &Path, name: &str) -> Result<PathBuf> {
    let home = root.join(name);
    std::fs::create_dir_all(&home)?;
    let init = base(&home).args(["policy", "init"]).output()?;
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    let path = home.join(".ix/ix-build/policy.json");
    let mut policy: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    policy["maximum_units"] = 1.into();
    policy["capacity_units"] = 1.into();
    std::fs::write(&path, serde_json::to_vec_pretty(&policy)?)?;
    Ok(home)
}

fn free_address() -> Result<String> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.to_string())
}

fn caller(home: &Path, address: &str, token: &Path, cwd: &Path, script: &str) -> Result<Child> {
    Ok(base(home)
        .env("IX_BUILD_QUEUE", address)
        .env("IX_BUILD_QUEUE_TOKEN_FILE", token)
        .current_dir(cwd)
        .args(["run", "--class", "point", "--", "sh", "-c", script])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?)
}

fn finished(child: Child) -> Result<Output> {
    Ok(child.wait_with_output()?)
}

/// Trace: FR-018-AC-1, FR-018-AC-2. Two one-unit hosts: two concurrent builds land on different
/// hosts, the caller sees the output and exit code of its command, and a wrong
/// token is refused.
#[test]
fn builds_are_placed_on_whichever_host_has_room() -> Result {
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let token = root.path().join("token");
    std::fs::write(&token, "queue-secret\n")?;
    std::fs::set_permissions(&token, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    let work = root.path().join("work");
    std::fs::create_dir_all(&work)?;
    let address = free_address()?;

    let server_home = root.path().join("server");
    std::fs::create_dir_all(&server_home)?;
    let _server = Guard(
        base(&server_home)
            .args(["queue-server", "--listen", &address, "--data"])
            .arg(root.path().join("queue"))
            .arg("--token-file")
            .arg(&token)
            .stderr(Stdio::null())
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::net::TcpStream::connect(&address).is_err() {
        assert!(Instant::now() < deadline, "queue server did not start");
        std::thread::sleep(Duration::from_millis(100));
    }

    let terra = host_home(root.path(), "terra")?;
    let titan = host_home(root.path(), "titan")?;
    let _agents: Vec<Guard> = [(&terra, "terra"), (&titan, "titan")]
        .into_iter()
        .map(|(home, name)| {
            Ok(Guard(
                base(home)
                    .env("IX_BUILD_QUEUE_TOKEN_FILE", &token)
                    .args(["host-agent", "--queue", &address, "--host", name])
                    .stderr(Stdio::null())
                    .spawn()?,
            ))
        })
        .collect::<Result<_>>()?;

    let wrong = root.path().join("wrong-token");
    std::fs::write(&wrong, "nope")?;
    std::fs::set_permissions(&wrong, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    let refused = base(&terra)
        .env("IX_BUILD_QUEUE_TOKEN_FILE", &wrong)
        .args(["queue-status", "--queue", &address])
        .output()?;
    assert!(!refused.status.success());

    // Each build holds its host's only unit for a while: the second goes to the other host.
    let script = "echo built; sleep 3; echo warn >&2; exit 3";
    let first = caller(&terra, &address, &token, &work, script)?;
    std::thread::sleep(Duration::from_secs(1));
    let second = caller(&terra, &address, &token, &work, script)?;
    let (first, second) = (finished(first)?, finished(second)?);

    for output in [&first, &second] {
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&output.stdout), "built\n");
        assert!(String::from_utf8_lossy(&output.stderr).contains("warn"));
    }
    let hosts: Vec<String> = [&first, &second]
        .iter()
        .filter_map(|output| {
            String::from_utf8_lossy(&output.stderr)
                .lines()
                .find_map(|line| line.strip_prefix("ix-build: placed on ").map(str::to_owned))
        })
        .collect();
    assert_eq!(hosts.len(), 2, "{hosts:?}");
    assert_ne!(hosts[0], hosts[1], "both builds ran on one host");
    Ok(())
}
