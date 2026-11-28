// SPDX-License-Identifier: MIT
//! Declared Cargo profile, lossless managed-key updates, and build-input facts (SWM-452).

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use toml_edit::DocumentMut;

use crate::error::{Error, ErrorCode, Result};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum SplitDebuginfo {
    Off,
    Packed,
    Unpacked,
}
impl SplitDebuginfo {
    fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Packed => "packed",
            Self::Unpacked => "unpacked",
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DevProfile {
    #[serde(rename = "split-debuginfo")]
    split_debuginfo: Option<SplitDebuginfo>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PlatformProfile {
    dev: DevProfile,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProfilePolicy {
    linux: PlatformProfile,
}
impl Default for ProfilePolicy {
    fn default() -> Self {
        Self {
            linux: PlatformProfile {
                dev: DevProfile {
                    split_debuginfo: Some(SplitDebuginfo::Unpacked),
                },
            },
        }
    }
}

#[derive(Serialize)]
pub(crate) struct PolicyReport {
    effective: ProfilePolicy,
    source: &'static str,
    key: &'static str,
}
impl PolicyReport {
    fn expected(&self, platform: &str) -> Option<&'static str> {
        if platform == "linux" {
            self.effective
                .linux
                .dev
                .split_debuginfo
                .map(SplitDebuginfo::as_str)
        } else {
            None
        }
    }
}

pub(crate) fn policy(home: &Path) -> Result<PolicyReport> {
    let path = home.join(".ix/ix-build/cargo-profile.json");
    let configured = path.try_exists()?;
    Ok(PolicyReport {
        effective: if configured {
            serde_json::from_str(&std::fs::read_to_string(&path)?)?
        } else {
            ProfilePolicy::default()
        },
        source: if configured { "configured" } else { "default" },
        key: "~/.ix/ix-build/cargo-profile.json",
    })
}

fn read_optional(path: &Path) -> Result<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error.into()),
    }
}
fn parse(text: &str) -> Result<DocumentMut> {
    text.parse().map_err(|error: toml_edit::TomlError| {
        Error::new(ErrorCode::Configuration, error.to_string())
    })
}

// Diagnostics refuse selectors they cannot resolve, rather than emit guessed
// effective inputs. Paths in Cargo config files are relative to their grandparent.
fn build_config(text: &str, base: &Path) -> Result<DocumentMut> {
    let mut document = parse(text)?;
    if document.get("include").is_some() {
        return Err(Error::new(
            ErrorCode::Configuration,
            "doctor-build cannot resolve Cargo config includes",
        ));
    }
    if let Some(targets) = document
        .get_mut("target")
        .and_then(toml_edit::Item::as_table_like_mut)
    {
        for (target, item) in targets.iter_mut() {
            if target.get().starts_with("cfg(")
                && (item.get("linker").is_some() || item.get("rustflags").is_some())
            {
                return Err(Error::new(
                    ErrorCode::Configuration,
                    "doctor-build cannot resolve cfg-selected linker or rustflags; use an explicit target triple",
                ));
            }
            if let Some(linker) = item.get_mut("linker") {
                resolve_program_path(linker, base);
            }
        }
    }
    if let Some(rustc) = document
        .get_mut("build")
        .and_then(|item| item.get_mut("rustc"))
    {
        resolve_program_path(rustc, base);
    }
    Ok(document)
}

fn resolve_program_path(item: &mut toml_edit::Item, base: &Path) {
    if let Some(value) = item.as_str()
        && value.contains('/')
        && !Path::new(value).is_absolute()
    {
        *item = toml_edit::value(base.join(value).to_string_lossy().as_ref());
    }
}

fn build_setting(
    configs: &[(String, DocumentMut)],
    env: &BTreeMap<String, String>,
    key: &str,
    variable: &str,
) -> Option<String> {
    configs
        .iter()
        .rev()
        .filter(|(source, _)| source == "--config")
        .find_map(|(_, document)| setting(document, &["build", key]))
        .or_else(|| env.get(variable).cloned())
        .or_else(|| {
            configs
                .iter()
                .rev()
                .find_map(|(_, document)| setting(document, &["build", key]))
        })
}

fn config_flags(
    configs: &[(String, DocumentMut)],
    target: &str,
    env: &BTreeMap<String, String>,
) -> Result<Vec<String>> {
    if let Some(flags) = env.get("CARGO_ENCODED_RUSTFLAGS") {
        return Ok(flags.split('\u{1f}').map(str::to_owned).collect());
    }
    if let Some(flags) = env.get("RUSTFLAGS") {
        return Ok(flags.split_whitespace().map(str::to_owned).collect());
    }
    let target_key = format!(
        "CARGO_TARGET_{}_RUSTFLAGS",
        target.to_uppercase().replace('-', "_")
    );
    if let Some(flags) = layered_flags(
        configs,
        &["target", target, "rustflags"],
        env.get(&target_key),
    )? {
        return Ok(flags);
    }
    Ok(layered_flags(
        configs,
        &["build", "rustflags"],
        env.get("CARGO_BUILD_RUSTFLAGS"),
    )?
    .unwrap_or_default())
}

fn layered_flags(
    configs: &[(String, DocumentMut)],
    keys: &[&str],
    environment: Option<&String>,
) -> Result<Option<Vec<String>>> {
    let mut merged: Option<(bool, Vec<String>)> = None;
    for cli in [false, true] {
        if cli && let Some(text) = environment {
            let values = text
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            match &mut merged {
                Some((true, flags)) => flags.extend(values),
                _ => merged = Some((false, values)),
            }
        }
        for (_, document) in configs
            .iter()
            .filter(|(source, _)| (source == "--config") == cli)
        {
            let mut item = Some(document.as_item());
            for key in keys {
                item = item.and_then(|item| item.get(key));
            }
            let Some(item) = item else { continue };
            let (array, values) = if let Some(text) = item.as_str() {
                (
                    false,
                    text.split_whitespace()
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                )
            } else if let Some(array) = item.as_array() {
                let values = array
                    .iter()
                    .map(|value| {
                        value.as_str().map(str::to_owned).ok_or_else(|| {
                            Error::new(
                                ErrorCode::Configuration,
                                "rustflags arrays must contain strings",
                            )
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                (true, values)
            } else {
                return Err(Error::new(
                    ErrorCode::Configuration,
                    "rustflags must be a string or array",
                ));
            };
            match &mut merged {
                Some((prior_array, flags)) if *prior_array == array => {
                    if array {
                        flags.extend(values);
                    } else {
                        *flags = values;
                    }
                }
                Some(_) => {
                    return Err(Error::new(
                        ErrorCode::Configuration,
                        "doctor-build cannot resolve mixed string/array rustflags layers",
                    ));
                }
                None => merged = Some((array, values)),
            }
        }
    }
    Ok(merged.map(|(_, values)| values))
}
fn setting(document: &DocumentMut, keys: &[&str]) -> Option<String> {
    let mut item = document.as_item();
    for key in keys {
        item = item.get(key)?;
    }
    item.as_str().map(str::to_owned)
}

/// Cargo prefers the extensionless file when both names exist.
fn cargo_config(directory: &Path) -> PathBuf {
    let legacy = directory.join("config");
    if legacy.exists() {
        legacy
    } else {
        directory.join("config.toml")
    }
}

fn merge(text: &str, expected: &str) -> Result<Option<String>> {
    let mut document = parse(text)?;
    if setting(&document, &["profile", "dev", "split-debuginfo"]).as_deref() == Some(expected) {
        return Ok(None);
    }
    // Refuse scalar parents instead of losing unrelated user data or panicking.
    for keys in [&["profile"][..], &["profile", "dev"][..]] {
        let mut item = document.as_item();
        for key in keys {
            let Some(next) = item.get(key) else { break };
            if !next.is_table_like() {
                return Err(Error::new(
                    ErrorCode::Configuration,
                    "managed Cargo profile parent must be a table",
                ));
            }
            item = next;
        }
    }
    let item = &mut document["profile"]["dev"]["split-debuginfo"];
    let decor = item.as_value().map(|value| value.decor().clone());
    *item = toml_edit::value(expected);
    if let (Some(decor), Some(value)) = (decor, item.as_value_mut()) {
        *value.decor_mut() = decor;
    }
    Ok(Some(document.to_string()))
}

fn atomic_write(path: &Path, text: &str) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::new(ErrorCode::Configuration, "Cargo config has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    if path.exists() {
        temp.as_file()
            .set_permissions(std::fs::metadata(path)?.permissions())?;
    }
    temp.write_all(text.as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(path)
        .map_err(|error| Error::from(error.error))?;
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}

pub(crate) fn install(home: &Path, platform: &str, caller: Option<&str>) -> Result<bool> {
    let report = policy(home)?;
    let Some(expected) = report.expected(platform) else {
        return Ok(false);
    };
    if caller.is_some() {
        return Ok(false);
    }
    let path = cargo_config(&home.join(".cargo"));
    // Replacing a symlink would silently detach a caller-owned configuration.
    if std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(Error::new(
            ErrorCode::Configuration,
            "managed Cargo config is a symlink; configure it explicitly",
        ));
    }
    let text = read_optional(&path)?;
    let Some(updated) = merge(&text, expected)? else {
        return Ok(false);
    };
    if path.exists() {
        atomic_write(&path.with_extension("ix-build.bak"), &text)?;
    }
    atomic_write(&path, &updated)?;
    Ok(true)
}

#[derive(Serialize)]
struct EffectiveSetting {
    value: String,
    source: String,
}
#[derive(Serialize)]
struct ProfileReport {
    declared: PolicyReport,
    effective_dev: BTreeMap<String, EffectiveSetting>,
    expected_split_debuginfo: Option<String>,
    drift: bool,
}

fn apply_profile(
    document: &DocumentMut,
    source: &str,
    effective: &mut BTreeMap<String, EffectiveSetting>,
) {
    if let Some(dev) = document
        .get("profile")
        .and_then(|item| item.get("dev"))
        .and_then(toml_edit::Item::as_table_like)
    {
        for (key, item) in dev.iter() {
            if let Some(value) = item.as_value() {
                effective.insert(
                    key.to_owned(),
                    EffectiveSetting {
                        value: value
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| value.to_string().trim().to_owned()),
                        source: source.to_owned(),
                    },
                );
            }
        }
    }
}

fn profile_report(
    home: &Path,
    platform: &str,
    configs: &[(String, DocumentMut)],
    env: &BTreeMap<String, String>,
) -> Result<ProfileReport> {
    let declared = policy(home)?;
    let expected = declared.expected(platform).map(str::to_owned);
    let mut effective = BTreeMap::new();
    for (source, document) in configs {
        apply_profile(document, source, &mut effective);
    }
    for (key, value) in env {
        if let Some(key) = key.strip_prefix("CARGO_PROFILE_DEV_") {
            effective.insert(
                key.to_lowercase().replace('_', "-"),
                EffectiveSetting {
                    value: value.clone(),
                    source: "environment".into(),
                },
            );
        }
    }
    // An absent maintained override is Cargo's platform default, not a match
    // inferred from the declaration. Other fields list explicit overrides only.
    effective
        .entry("split-debuginfo".into())
        .or_insert_with(|| EffectiveSetting {
            value: if platform == "macos" {
                "unpacked"
            } else {
                "off"
            }
            .into(),
            source: "Cargo platform default".into(),
        });
    let drift = expected.as_ref().is_some_and(|expected| {
        effective
            .get("split-debuginfo")
            .is_none_or(|actual| &actual.value != expected)
    });
    Ok(ProfileReport {
        declared,
        effective_dev: effective,
        expected_split_debuginfo: expected,
        drift,
    })
}

#[derive(Serialize)]
struct CommandFact {
    command: Vec<String>,
    output: Option<String>,
    available: bool,
}
fn fact(program: &str, arguments: &[&str]) -> CommandFact {
    let output = Command::new(program)
        .args(arguments)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned());
    CommandFact {
        command: std::iter::once(program.to_owned())
            .chain(arguments.iter().map(|value| (*value).to_owned()))
            .collect(),
        available: output.is_some(),
        output,
    }
}

fn rustflags_linker(flags: &[&str]) -> Option<String> {
    let mut linker = None;
    let mut flags = flags.iter().copied();
    while let Some(flag) = flags.next() {
        let option = if flag == "-C" {
            flags.next()
        } else {
            flag.strip_prefix("-C")
        };
        if let Some(value) = option.and_then(|option| option.strip_prefix("linker=")) {
            linker = Some(value.to_owned());
        }
    }
    linker
}

#[derive(Serialize)]
struct BuildReport {
    profile: ProfileReport,
    rustc: CommandFact,
    host_triple: Option<String>,
    active_toolchain: Option<String>,
    repository_toolchain_pin: Option<String>,
    toolchain_matches_pin: Option<bool>,
    linker: CommandFact,
    linker_source: String,
    glibc: CommandFact,
    gcc: CommandFact,
    binutils: CommandFact,
    rustflags: Option<String>,
    encoded_rustflags: Option<String>,
}

fn repository_pin(cwd: &Path) -> Result<Option<String>> {
    for directory in cwd.ancestors() {
        for name in ["rust-toolchain", "rust-toolchain.toml"] {
            let text = read_optional(&directory.join(name))?;
            if text.is_empty() {
                continue;
            }
            return if name.ends_with(".toml") || text.trim_start().starts_with('[') {
                Ok(setting(&parse(&text)?, &["toolchain", "channel"]))
            } else {
                Ok(Some(text.trim().to_owned()))
            };
        }
    }
    Ok(None)
}

/// Read-only diagnostics: does not open the admission store or install anything.
pub(crate) fn doctor(home: &Path, cwd: &Path, overrides: &[String]) -> Result<i32> {
    let env: BTreeMap<String, String> = std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    let cargo_home = env
        .get("CARGO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".cargo"));
    let mut configs = Vec::new();
    // Root manifest profile values are lower precedence than Cargo configuration.
    // locate-project is read-only and honors workspace membership and the repo pin.
    let located = fact(
        "cargo",
        &["locate-project", "--workspace", "--message-format", "plain"],
    );
    if let Some(manifest) = located.output {
        let path = PathBuf::from(manifest);
        configs.push(("workspace manifest".into(), parse(&read_optional(&path)?)?));
    }
    configs.push((
        "Cargo home config".into(),
        build_config(
            &read_optional(&cargo_config(&cargo_home))?,
            cargo_home.parent().unwrap_or(cwd),
        )?,
    ));
    for directory in cwd.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let path = cargo_config(&directory.join(".cargo"));
        if path == cargo_config(&cargo_home) {
            continue;
        }
        let text = read_optional(&path)?;
        if !text.is_empty() {
            configs.push((
                format!("repository config: {}", path.display()),
                build_config(&text, directory)?,
            ));
        }
    }
    let mut profile = profile_report(home, std::env::consts::OS, &configs, &env)?;
    // --config is above environment in Cargo's precedence order.
    for argument in overrides {
        let (text, base) = if argument.contains('=') {
            (argument.clone(), cwd.to_owned())
        } else {
            let path = std::path::absolute(argument)?;
            (
                std::fs::read_to_string(&path)?,
                path.parent()
                    .and_then(Path::parent)
                    .unwrap_or(cwd)
                    .to_owned(),
            )
        };
        let document = build_config(&text, &base)?;
        apply_profile(&document, "--config", &mut profile.effective_dev);
        configs.push(("--config".into(), document));
    }
    profile.drift = profile
        .expected_split_debuginfo
        .as_ref()
        .is_some_and(|expected| {
            profile
                .effective_dev
                .get("split-debuginfo")
                .is_none_or(|actual| &actual.value != expected)
        });
    let rustc_program = env
        .get("RUSTC")
        .cloned()
        .or_else(|| build_setting(&configs, &env, "rustc", "CARGO_BUILD_RUSTC"))
        .unwrap_or_else(|| "rustc".into());
    let rustc = fact(&rustc_program, &["-vV"]);
    let host = rustc
        .output
        .as_deref()
        .and_then(|text| text.lines().find_map(|line| line.strip_prefix("host: ")))
        .map(str::to_owned);
    let active = fact("rustup", &["show", "active-toolchain"])
        .output
        .and_then(|text| text.split_whitespace().next().map(str::to_owned));
    let pin = repository_pin(cwd)?;
    let matches = pin.as_ref().zip(active.as_ref()).map(|(pin, active)| {
        active == pin
            || host
                .as_ref()
                .is_some_and(|host| active == &format!("{pin}-{host}"))
    });
    let target =
        build_setting(&configs, &env, "target", "CARGO_BUILD_TARGET").or_else(|| host.clone());
    let mut linker = "cc".to_owned();
    let mut linker_source = "compiler default C driver".to_owned();
    if let Some(target) = &target {
        for (source, document) in &configs {
            if let Some(value) = setting(document, &["target", &target, "linker"]) {
                linker = value;
                linker_source = source.clone();
            }
        }
        let key = format!(
            "CARGO_TARGET_{}_LINKER",
            target.to_uppercase().replace('-', "_")
        );
        if let Some(value) = env.get(&key) {
            linker = value.clone();
            linker_source = key;
        }
        // CLI target linker settings outrank the environment too.
        for (source, document) in configs.iter().filter(|(source, _)| source == "--config") {
            if let Some(value) = setting(document, &["target", &target, "linker"]) {
                linker = value;
                linker_source = source.clone();
            }
        }
    }
    let flags = config_flags(&configs, target.as_deref().unwrap_or_default(), &env)?;
    if let Some(value) = rustflags_linker(&flags.iter().map(String::as_str).collect::<Vec<_>>()) {
        linker = value;
        linker_source = "effective rustflags".into();
    }
    let drift = profile.drift;
    let report = BuildReport {
        profile,
        rustc,
        host_triple: host,
        active_toolchain: active,
        repository_toolchain_pin: pin,
        toolchain_matches_pin: matches,
        linker: fact(&linker, &["--version"]),
        linker_source,
        glibc: fact("getconf", &["GNU_LIBC_VERSION"]),
        gcc: fact("gcc", &["--version"]),
        binutils: fact("ld", &["--version"]),
        rustflags: env.get("RUSTFLAGS").cloned(),
        encoded_rustflags: env.get("CARGO_ENCODED_RUSTFLAGS").cloned(),
    };
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(i32::from(drift))
}

#[cfg(test)]
mod tests;
