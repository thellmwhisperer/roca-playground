//! Core compatibility primitives mirroring La Roca's Go core packages while
//! `roca-rs/src/lib.rs` only exposes `incrementality`.

pub mod axi;
pub mod config;
pub mod data;
pub mod db;
pub mod plugin;
pub mod query;
pub mod securefile;
pub mod sqlgate;
pub mod toon;

/// Escapes JSON text identically to Go's `encoding/json` (`&`, `<`, `>`, U+2028, U+2029).
pub fn go_json_escape(s: String) -> String {
    s.replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

pub fn to_go_json_compact<T: serde::Serialize>(v: &T) -> Result<String, String> {
    let s = serde_json::to_string(v).map_err(|e| e.to_string())?;
    Ok(go_json_escape(s))
}

pub fn to_go_json_pretty<T: serde::Serialize>(v: &T) -> Result<String, String> {
    let s = serde_json::to_string_pretty(v).map_err(|e| e.to_string())?;
    Ok(go_json_escape(s))
}
