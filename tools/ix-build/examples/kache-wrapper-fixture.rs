// SPDX-License-Identifier: MIT
//! Read-only health and compiler-wrapper contract fixture; never contacts a cache.
use std::io::Write;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let executable = std::env::current_exe()?;
    let name = executable
        .file_name()
        .and_then(|p| p.to_str())
        .ok_or("fixture name")?;
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    let directory = executable.parent().ok_or("fixture directory")?;
    let scenario = directory
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if arguments
        .first()
        .is_some_and(|argument| argument == "--term-resistant")
    {
        let ignored = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        signal_hook::flag::register(signal_hook::consts::SIGTERM, ignored)?;
        std::fs::write(
            directory.join("resistant.pid"),
            std::process::id().to_string(),
        )?;
        std::thread::sleep(std::time::Duration::from_secs(20));
        return Ok(());
    }
    if name == "probe-command" {
        let marker = arguments.first().ok_or("marker argument")?;
        std::fs::write(marker, arguments.len().to_string())?;
        let code: i32 = arguments
            .get(1)
            .ok_or("exit code")?
            .to_string_lossy()
            .parse()?;
        std::process::exit(code);
    }
    if scenario.starts_with("probe-") {
        if name == "git" {
            if arguments
                .first()
                .is_some_and(|argument| argument == "--no-optional-locks")
            {
                return probe_descendants(directory, scenario);
            }
            let status = std::process::Command::new("/usr/bin/git")
                .args(arguments)
                .status()?;
            std::process::exit(status.code().unwrap_or(1));
        }
        if name == "cargo" {
            if arguments
                .iter()
                .any(|argument| argument == "locate-project")
            {
                println!("{}", std::env::current_dir()?.join("Cargo.toml").display());
            } else {
                let mut command = std::process::Command::new(&executable);
                command.arg("--term-resistant");
                let _child = command.spawn()?;
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                while !directory.join("resistant.pid").is_file() {
                    if std::time::Instant::now() >= deadline {
                        return Err("resistant fixture not ready".into());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
            return Ok(());
        }
        if name == "kache" && arguments.first().is_some_and(|argument| argument == "sync") {
            return probe_descendants(directory, scenario);
        }
        if name == "kache"
            && arguments
                .first()
                .is_some_and(|argument| argument == "daemon")
        {
            return Ok(());
        }
    }

    if arguments.first().is_some_and(|s| s == "--version") {
        if name.contains("hang") {
            std::thread::sleep(std::time::Duration::from_secs(30));
        }
        if name.contains("broken") {
            return Err("unhealthy fixture".into());
        }
        if name.contains("wrong") {
            println!("other 2.4.0");
            return Ok(());
        }
        println!("kache 2.4.0");
        return Ok(());
    }
    if arguments.first().is_some_and(|s| s == "--compiler") {
        println!(
            "{}",
            serde_json::json!({"compiled":true,"wrapper":std::env::var("RUSTC_WRAPPER").unwrap_or_default(),"local_only":std::env::var("KACHE_LOCAL_ONLY").unwrap_or_default(),"jobs":std::env::var("CARGO_BUILD_JOBS").unwrap_or_default(),"threads":std::env::var("RUST_TEST_THREADS").unwrap_or_default()})
        );
        return Ok(());
    }
    if name.contains("build") {
        let wrapper = std::env::var_os("RUSTC_WRAPPER").filter(|s| !s.is_empty());
        let mut compiler = match wrapper {
            Some(wrapper) => {
                let mut c = std::process::Command::new(wrapper);
                c.arg(&executable);
                c
            }
            None => std::process::Command::new(&executable),
        };
        let output = compiler.arg("--compiler").output()?;
        std::io::stdout().write_all(&output.stdout)?;
        if !output.status.success() {
            return Err("compiler fixture failed".into());
        }
        return Ok(());
    }
    // Remote-down mode exercises the wrapper contract's local-compile route.
    // It is not a substitute for a live kache remote-outage compiler pilot.
    if name.contains("remote-down") {
        eprintln!("fixture: remote unavailable, using local compiler");
    }
    let compiler = arguments.first().ok_or("compiler argument missing")?;
    let status = std::process::Command::new(compiler)
        .args(&arguments[1..])
        .status()?;
    if !status.success() {
        return Err("wrapped compiler failed".into());
    }
    Ok(())
}

fn probe_descendants(
    directory: &std::path::Path,
    scenario: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut descendant = std::process::Command::new("/bin/sleep").arg("20").spawn()?;
    std::fs::write(
        directory.join("descendant.pid"),
        descendant.id().to_string(),
    )?;
    std::fs::write(
        directory.join("guardian.pid"),
        nix::unistd::getppid().as_raw().to_string(),
    )?;
    if scenario == "probe-error" {
        return Err("probe fixture failure".into());
    }
    if scenario == "probe-overflow" {
        std::io::stdout().write_all(&vec![b'x'; 2_097_152])?;
    }
    descendant.wait()?;
    Ok(())
}
