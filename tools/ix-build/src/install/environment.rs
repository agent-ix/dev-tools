// SPDX-License-Identifier: MIT
//! Preserve metrics environments before replacing or retiring unit files.
use super::*;

pub(super) fn capture(home: &Path, macos: bool, kache: Option<&Path>) -> Result<String> {
    let mut preserved = String::new();
    let names: &[&str] = if macos {
        &[
            "com.agentix.locked-build-metrics.plist",
            "com.agent-ix.locked-build-metrics.plist",
            "com.agent-ix.ix-build-metrics.plist",
        ]
    } else {
        &["locked-build-metrics.service", "ix-build-metrics.service"]
    };
    let directory = home.join(if macos {
        "Library/LaunchAgents"
    } else {
        ".config/systemd/user"
    });
    let mut entries = std::collections::BTreeMap::new();
    for name in names {
        let path = directory.join(name);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if macos {
            let value = plist::Value::from_reader(std::io::Cursor::new(&bytes))
                .map_err(|e| Error::new(ErrorCode::Configuration, e.to_string()))?;
            if let Some(env) = value
                .as_dictionary()
                .and_then(|dict| dict.get("EnvironmentVariables"))
            {
                let env = env.as_dictionary().ok_or_else(|| {
                    Error::new(
                        ErrorCode::Configuration,
                        "metrics environment must be a dictionary",
                    )
                })?;
                for (key, value) in env {
                    let value = value.as_string().ok_or_else(|| {
                        Error::new(
                            ErrorCode::Configuration,
                            "metrics environment must contain strings",
                        )
                    })?;
                    entries.insert(key.clone(), value.to_owned());
                }
                println!(
                    "preserved metrics environment keys from {}: {}",
                    path.display(),
                    env.keys().cloned().collect::<Vec<_>>().join(", ")
                );
            }
        } else {
            let body = std::str::from_utf8(&bytes)
                .map_err(|e| Error::new(ErrorCode::Configuration, e.to_string()))?;
            let mut service = false;
            let mut continuation = false;
            for line in body.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with('[') {
                    service = trimmed == "[Service]";
                }
                if service
                    && (continuation
                        || trimmed.split_once('=').is_some_and(|(key, _)| {
                            matches!(key.trim(), "Environment" | "EnvironmentFile")
                        }))
                {
                    preserved.push_str(line);
                    preserved.push('\n');
                    continuation = line.ends_with('\\');
                }
            }
        }
        println!(
            "preserved all metrics Environment/EnvironmentFile entries from {}",
            path.display()
        );
    }
    if macos {
        if let Some(kache) = kache {
            entries
                .entry("IX_BUILD_KACHE".into())
                .or_insert_with(|| kache.to_string_lossy().into_owned());
        }
        for (key, value) in entries {
            preserved.push_str(&format!(
                "<key>{}</key><string>{}</string>\n",
                xml(&key),
                xml(&value)
            ));
        }
        Ok(format!(
            "<key>EnvironmentVariables</key><dict>{preserved}</dict>\n"
        ))
    } else {
        if !preserved.contains("IX_BUILD_KACHE=")
            && let Some(kache) = kache
        {
            let value = kache
                .to_string_lossy()
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('%', "%%");
            preserved.push_str(&format!("Environment=\"IX_BUILD_KACHE={value}\"\n"));
        }
        Ok(preserved)
    }
}

fn xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub(super) fn merge(body: String, environment: &str, macos: bool) -> String {
    if macos {
        body.replacen(
            "</dict></plist>",
            &format!("{environment}</dict></plist>"),
            1,
        )
    } else {
        body.replacen("[Service]\n", &format!("[Service]\n{environment}"), 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Trace: FR-011-AC-7. Provenance: SWM-503.
    #[test]
    fn metrics_environments_preserve_custom_entries_and_only_default_absent_kache() -> Result<()> {
        for macos in [false, true] {
            let root = tempfile::tempdir()?;
            let directory = root.path().join(if macos {
                "Library/LaunchAgents"
            } else {
                ".config/systemd/user"
            });
            std::fs::create_dir_all(&directory)?;
            let path = directory.join(if macos {
                "com.agent-ix.ix-build-metrics.plist"
            } else {
                "ix-build-metrics.service"
            });
            std::fs::write(
                &path,
                if macos {
                    "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>EnvironmentVariables</key><dict><key>EXTRA</key><string>a &amp; b</string><key>IX_BUILD_KACHE</key><string>/chosen/kache</string><key>EMPTY</key><string/></dict></dict></plist>"
                } else {
                    "[Service]\nEnvironment=\"EXTRA=a b\" \"IX_BUILD_KACHE=/chosen/kache\"\nEnvironmentFile=-/chosen/env\n"
                },
            )?;
            let env = capture(root.path(), macos, Some(Path::new("/detected/kache")))?;
            assert!(env.contains("EXTRA"));
            assert!(env.contains("/chosen/kache"));
            assert!(!env.contains("/detected/kache"));
            if !macos {
                assert!(env.contains("EnvironmentFile=-/chosen/env"));
            }
            std::fs::remove_file(path)?;
            let env = capture(root.path(), macos, Some(Path::new("/detected/kache")))?;
            assert!(env.contains("IX_BUILD_KACHE"));
            assert!(env.contains("/detected/kache"));
            assert!(
                merge(
                    if macos {
                        "</dict></plist>"
                    } else {
                        "[Service]\n"
                    }
                    .into(),
                    &env,
                    macos
                )
                .contains(&env)
            );
        }
        Ok(())
    }
}
