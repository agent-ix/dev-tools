// SPDX-License-Identifier: MIT
//! Additive durable records; incompatible layouts remain guarded by store versions.
use serde::de::DeserializeOwned;
use std::sync::atomic::{AtomicBool, Ordering};

static WARNED: AtomicBool = AtomicBool::new(false);

fn warn(path: impl std::fmt::Display) {
    if !WARNED.swap(true, Ordering::Relaxed) {
        eprintln!("ix-build: ignoring unknown record field {path}; further warnings suppressed");
    }
}

/// Decode a durable record, reporting ignored fields once per process.
/// Provenance: SWM-515.
pub(crate) fn from_slice<T: DeserializeOwned>(bytes: &[u8]) -> serde_json::Result<T> {
    let mut decoder = serde_json::Deserializer::from_slice(bytes);
    let value = serde_ignored::deserialize(&mut decoder, |path| warn(path))?;
    decoder.end()?;
    Ok(value)
}

/// Decode residual flattened trace fields, including keys Serde otherwise buffers
/// without reporting. RequestTrace serializes every declared field, including nulls;
/// its canonical serializer supplies the known keys without a second field list.
/// Provenance: SWM-515.
pub(crate) fn flattened<'de, D: serde::Deserializer<'de>>(
    decoder: D,
) -> Result<ix_build::wire::RequestTrace, D::Error> {
    use serde::Deserialize;
    use serde::de::Error;
    let raw = serde_json::Value::deserialize(decoder)?;
    let keys: Vec<String> = raw
        .as_object()
        .into_iter()
        .flat_map(|map| map.keys().cloned())
        .collect();
    let trace: ix_build::wire::RequestTrace =
        serde_ignored::deserialize(raw, |path| warn(path)).map_err(D::Error::custom)?;
    let known = serde_json::to_value(&trace).map_err(D::Error::custom)?;
    for key in keys {
        if known.get(&key).is_none() {
            warn(key);
        }
    }
    Ok(trace)
}

#[cfg(test)]
mod tests;
