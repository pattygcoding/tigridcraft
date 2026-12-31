//! Helpers for managing Tiger scripts stored inside a GridCraft workbook.
//!
//! All mutations go through the `tiger.*` commands registered on [`Session`], so saves and
//! deletes participate in workbook undo/redo and persist via hidden workbook-scope defined names.

use gridcraft_engine::Session;
use serde_json::{Map, Value as Json, json};

pub use gridcraft_engine::cmd::tiger::{
    MAX_TIGER_SCOPE_SHEET, MAX_TIGER_SCRIPT_CHARS, MAX_TIGER_SCRIPT_NAME, MAX_TIGER_SCRIPTS, StoredTigerScript, StoredTigerScriptSummary,
    TIGER_SCRIPT_VERSION, TigerEvent, TigerTrigger, TigerTriggerScope, check_script_name, check_script_source, check_trigger_scope,
    event_handler_counts, format_trigger_summary, has_event_handlers, matching_scripts,
};

use crate::{ScriptFailure, ScriptOptions, ScriptOutcome, run_script};

/// Lists all Tiger scripts stored in the active workbook, in saved slot order.
pub fn list_stored_scripts(session: &mut Session) -> Result<Vec<StoredTigerScriptSummary>, String> {
    let raw = session.run("tiger.listScripts", json!({}))?;
    serde_json::from_value(raw).map_err(|e| format!("could not decode stored Tiger script list: {e}"))
}

/// Loads a stored Tiger script by name (case-insensitive) from the active workbook.
pub fn load_stored_script(session: &mut Session, name: &str) -> Result<StoredTigerScript, String> {
    let raw = session.run("tiger.getScript", json!({"name": name}))?;
    serde_json::from_value(raw).map_err(|e| format!("could not decode stored Tiger script '{name}': {e}"))
}

/// Saves a manual Tiger script into the active workbook under `name`.
///
/// When `replace` is `false`, saving over an existing script of the same name fails.
pub fn save_stored_script(session: &mut Session, name: &str, source: &str, replace: bool) -> Result<StoredTigerScriptSummary, String> {
    save_stored_script_with_trigger(session, name, source, TigerTrigger::Manual, None, replace)
}

/// Saves a Tiger script with an explicit [`TigerTrigger`] and optional [`TigerTriggerScope`] into
/// the active workbook under `name`.
///
/// When `replace` is `false`, saving over an existing script of the same name fails.
pub fn save_stored_script_with_trigger(
    session: &mut Session,
    name: &str,
    source: &str,
    trigger: TigerTrigger,
    scope: Option<TigerTriggerScope>,
    replace: bool,
) -> Result<StoredTigerScriptSummary, String> {
    let mut params = Map::new();
    params.insert("name".into(), json!(name));
    params.insert("source".into(), json!(source));
    params.insert("replace".into(), json!(replace));
    params.insert("trigger".into(), json!(trigger));
    if let Some(scope) = scope {
        params.insert("scope".into(), json!(scope));
    }
    let raw = session.run("tiger.saveScript", Json::Object(params))?;
    parse_summary(&raw)
}

/// Deletes a stored Tiger script by name from the active workbook, returning its canonical name.
pub fn delete_stored_script(session: &mut Session, name: &str) -> Result<String, String> {
    let raw = session.run("tiger.deleteScript", json!({"name": name}))?;
    raw.get("name").and_then(Json::as_str).map(str::to_string).ok_or_else(|| format!("could not decode delete result for Tiger script '{name}'"))
}

/// Formats a virtual diagnostic filename for a stored script name.
pub fn stored_script_filename(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return "tiger-script.tg".to_string();
    }
    if trimmed.len() >= 3 && trimmed[trimmed.len() - 3..].eq_ignore_ascii_case(".tg") { trimmed.to_string() } else { format!("{trimmed}.tg") }
}

/// Loads a stored Tiger script by name from the active workbook and executes it with `options`.
pub fn run_stored_script(session: &mut Session, name: &str, options: &ScriptOptions) -> Result<ScriptOutcome, ScriptFailure> {
    let stored = load_stored_script(session, name).map_err(|e| ScriptFailure::host(e, String::new()))?;
    let filename = stored_script_filename(&stored.name);
    run_script(session, &stored.source, &filename, options)
}

fn parse_summary(raw: &Json) -> Result<StoredTigerScriptSummary, String> {
    let name = raw.get("name").and_then(Json::as_str).ok_or_else(|| "missing `name` in tiger.saveScript result".to_string())?.to_string();
    let v = raw
        .get("v")
        .and_then(Json::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| "missing `v` in tiger.saveScript result".to_string())?;
    let bytes = raw
        .get("bytes")
        .and_then(Json::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| "missing `bytes` in tiger.saveScript result".to_string())?;
    let lines = raw
        .get("lines")
        .and_then(Json::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| "missing `lines` in tiger.saveScript result".to_string())?;
    let trigger = match raw.get("trigger") {
        None | Some(Json::Null) => TigerTrigger::Manual,
        Some(val) => serde_json::from_value(val.clone()).map_err(|e| format!("invalid `trigger` in tiger.saveScript result: {e}"))?,
    };
    let scope = match raw.get("scope") {
        None | Some(Json::Null) => None,
        Some(val) => Some(serde_json::from_value(val.clone()).map_err(|e| format!("invalid `scope` in tiger.saveScript result: {e}"))?),
    };
    Ok(StoredTigerScriptSummary { name, v, bytes, lines, trigger, scope })
}
