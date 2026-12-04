// SPDX-License-Identifier: MIT
//! Strict durable records: one format, every field known. A record with an unknown
//! or missing field is an error that names its file; it is never skipped or defaulted.
use crate::error::{Error, ErrorCode, Result, reset_advice};
use serde::de::DeserializeOwned;
use std::path::Path;

/// Decode a record that lives in a queue store. Failures name the file and the store,
/// and point at `ix-build reset`.
/// Provenance: SWM-515, SWM-717.
pub(crate) fn from_slice<T: DeserializeOwned>(bytes: &[u8], path: &Path) -> Result<T> {
    let advice = path.parent().map(reset_advice).unwrap_or_default();
    decode(
        bytes,
        path,
        ErrorCode::StoreVersion,
        ErrorCode::State,
        &advice,
    )
}

/// Decode with explicit error codes and trailing advice.
pub(crate) fn decode<T: DeserializeOwned>(
    bytes: &[u8],
    path: &Path,
    unknown_code: ErrorCode,
    other_code: ErrorCode,
    advice: &str,
) -> Result<T> {
    let mut unknown = Vec::new();
    let mut decoder = serde_json::Deserializer::from_slice(bytes);
    let decoded = serde_ignored::deserialize(&mut decoder, |field| unknown.push(field.to_string()))
        .and_then(|value| decoder.end().map(|()| value));
    let fail = |code, detail: String| {
        Error::new(code, format!("record {}: {detail}{advice}", path.display()))
    };
    match decoded {
        Ok(value) if unknown.is_empty() => Ok(value),
        Ok(_) => Err(fail(
            unknown_code,
            format!("unknown field `{}`", unknown.join("`, `")),
        )),
        Err(error) if error.to_string().contains("unknown field") => {
            Err(fail(unknown_code, error.to_string()))
        }
        Err(error) => Err(fail(other_code, error.to_string())),
    }
}

/// Decode residual flattened trace fields. Serde hands a flattened struct every key
/// the parent did not consume, so a key the trace does not declare is unknown.
/// RequestTrace serializes every declared field, including nulls; its canonical
/// serializer supplies the known keys without a second field list.
/// Provenance: SWM-515.
pub(crate) fn flattened<'de, D: serde::Deserializer<'de>>(
    decoder: D,
) -> std::result::Result<ix_build::wire::RequestTrace, D::Error> {
    use serde::Deserialize;
    use serde::de::Error;
    let raw = serde_json::Value::deserialize(decoder)?;
    let keys: Vec<String> = raw
        .as_object()
        .into_iter()
        .flat_map(|map| map.keys().cloned())
        .collect();
    let trace: ix_build::wire::RequestTrace =
        serde_json::from_value(raw).map_err(D::Error::custom)?;
    let known = serde_json::to_value(&trace).map_err(D::Error::custom)?;
    for key in keys {
        if known.get(&key).is_none() {
            return Err(D::Error::custom(format!("unknown field `{key}`")));
        }
    }
    Ok(trace)
}
