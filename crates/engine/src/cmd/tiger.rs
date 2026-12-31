//! Stored Tiger scripts kept inside the workbook through GridCraft's hidden defined-name
//! storage ([`super::stash`]).
//!
//! Each script is stored as one hidden workbook-scope item `_gc_tiger_<n>_<k>` holding JSON:
//! `{"v": 1, "name": "<name>", "source": "<tiger source>"}`. Because the chunks are ordinary
//! hidden defined names with Excel-safe string-literal formulas, stored scripts survive `.xlsx`,
//! `.xlsm`, `.xltx`, `.xltm`, and GridCraft JSON save/reopen round trips without touching VBA
//! projects or enabling automatic execution.

use std::collections::{BTreeMap, HashSet};

use gridcraft_model::{DefinedName, Workbook};
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};

use super::stash;
use super::{CommandSpec, EngineError, Result, Session, bad, cmd, edit, has_doc, str_param};

/// Storage schema version written by this build.
pub const TIGER_SCRIPT_VERSION: u32 = 1;
/// Maximum stored Tiger scripts per workbook (counting newer-format entries kept unread).
pub const MAX_TIGER_SCRIPTS: usize = 100;
/// Maximum script name length in Unicode scalar values (mirrors `MAX_MACRO_NAME` and Excel's
/// 255-character defined-name limit).
pub const MAX_TIGER_SCRIPT_NAME: usize = 255;
/// Maximum Tiger source length in Unicode scalar values (256 KiB of chars).
pub const MAX_TIGER_SCRIPT_CHARS: usize = 256 * 1024;

/// Hidden-data key prefix of a stored Tiger script (`tiger_<n>`).
const TIGER_KEY: &str = "tiger_";

/// A stored Tiger script read from a workbook's hidden defined names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredTigerScript {
    /// Format version ([`TIGER_SCRIPT_VERSION`]).
    #[serde(default = "default_version")]
    pub v: u32,
    pub name: String,
    pub source: String,
}

fn default_version() -> u32 {
    TIGER_SCRIPT_VERSION
}

impl StoredTigerScript {
    pub fn lines(&self) -> usize {
        line_count(&self.source)
    }

    pub fn bytes(&self) -> usize {
        self.source.len()
    }
}

/// Summary metadata for a stored Tiger script (returned by `tiger.listScripts`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredTigerScriptSummary {
    pub name: String,
    pub v: u32,
    pub bytes: usize,
    pub lines: usize,
}

#[derive(Clone, Debug)]
struct StoredEntry {
    key: String,
    script: StoredTigerScript,
}

#[derive(Clone, Debug)]
struct NewerEntry {
    name: Option<String>,
}

#[derive(Default)]
struct Scan {
    scripts: Vec<StoredEntry>,
    newer: Vec<NewerEntry>,
    used_indices: HashSet<u64>,
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            query "tiger.listScripts",
            "List Tiger Scripts",
            [],
            None,
            "{} → [{name, v, bytes, lines}] stored in the active workbook",
            has_doc,
            list_scripts_cmd
        ),
        cmd!(
            query "tiger.getScript",
            "Get Tiger Script",
            [],
            None,
            "{name} → {v, name, source}",
            has_doc,
            get_script_cmd
        ),
        cmd!(
            "tiger.saveScript",
            "Save Tiger Script",
            [],
            None,
            "{name, source, replace?: bool (default false: saving over an existing script is refused)} → {name, v, bytes, lines, replaced}",
            has_doc,
            save_script_cmd
        ),
        cmd!("tiger.deleteScript", "Delete Tiger Script", [], None, "{name} → {name, deleted}", has_doc, delete_script_cmd),
    ]
}

/// Validates and trims a Tiger script name.
pub fn check_script_name(raw: &str) -> std::result::Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("A Tiger script needs a name.".into());
    }
    if name.chars().count() > MAX_TIGER_SCRIPT_NAME {
        return Err(format!("A Tiger script name can be at most {MAX_TIGER_SCRIPT_NAME} characters long."));
    }
    if name.chars().any(char::is_control) {
        return Err("A Tiger script name can't hold line breaks or other control characters.".into());
    }
    if name.contains('/') || name.contains('\\') {
        return Err("A Tiger script name can't contain '/' or '\\'.".into());
    }
    Ok(name.to_string())
}

/// Validates Tiger script source against character and workbook stash size limits.
pub fn check_script_source(source: &str) -> std::result::Result<(), String> {
    if source.chars().count() > MAX_TIGER_SCRIPT_CHARS {
        return Err(format!("A Tiger script can be at most {MAX_TIGER_SCRIPT_CHARS} characters long."));
    }
    Ok(())
}

/// Checks a complete stored Tiger script record against name, source, version, and stash limits.
pub fn check_script(script: &StoredTigerScript) -> std::result::Result<(), String> {
    if script.v == 0 {
        return Err("A Tiger script version must be at least 1.".into());
    }
    if script.v > TIGER_SCRIPT_VERSION {
        return Err(format!("This Tiger script uses format version {}, which this version of GridCraft can't read.", script.v));
    }
    let _ = check_script_name(&script.name)?;
    check_script_source(&script.source)?;
    let encoded = serde_json::to_string(script).map_err(|e| format!("Could not encode Tiger script: {e}"))?;
    if encoded.chars().count() > stash::MAX_ITEM_CHARS {
        return Err(format!("This Tiger script is too large to keep in the workbook ({} characters at most).", stash::MAX_ITEM_CHARS));
    }
    Ok(())
}

/// Lists all readable stored Tiger scripts in `wb` in saved slot order.
pub fn list_scripts(wb: &Workbook) -> Vec<StoredTigerScriptSummary> {
    scan(wb)
        .scripts
        .into_iter()
        .map(|entry| StoredTigerScriptSummary {
            name: entry.script.name,
            v: entry.script.v,
            bytes: entry.script.source.len(),
            lines: line_count(&entry.script.source),
        })
        .collect()
}

/// Reads a single stored Tiger script by name (ASCII case-insensitive).
pub fn get_script(wb: &Workbook, name: &str) -> std::result::Result<StoredTigerScript, String> {
    let wanted = name.trim();
    let scanned = scan(wb);
    if let Some(entry) = scanned.scripts.into_iter().find(|e| e.script.name.eq_ignore_ascii_case(wanted)) {
        return Ok(entry.script);
    }
    if let Some(kept) = newer_name(&scanned.newer, wanted) {
        return Err(format!("A Tiger script called '{kept}' was saved by a newer version of GridCraft; this version can't open it."));
    }
    Err(format!("There is no Tiger script called '{wanted}'."))
}

fn line_count(source: &str) -> usize {
    if source.is_empty() { 0 } else { source.lines().count() }
}

/// Parses `_gc_tiger_<n>_<k>` hidden workbook-scope names into `(key, n)`.
fn tiger_item(n: &DefinedName) -> Option<(String, u64)> {
    let key = stash::item_key(&n.name).filter(|k| n.hidden && n.scope.is_none() && k.starts_with(TIGER_KEY))?;
    let suffix = key.strip_prefix(TIGER_KEY)?;
    let canonical = !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) && (suffix == "0" || !suffix.starts_with('0'));
    if !canonical {
        return None;
    }
    let idx = suffix.parse::<u64>().ok()?;
    Some((key, idx))
}

fn scan(wb: &Workbook) -> Scan {
    let mut grouped: BTreeMap<u64, (String, Vec<DefinedName>)> = BTreeMap::new();
    for n in wb.names.iter() {
        if let Some((key, idx)) = tiger_item(n) {
            grouped.entry(idx).or_insert_with(|| (key, Vec::new())).1.push(n.clone());
        }
    }

    let mut out = Scan::default();
    let mut seen_names: HashSet<String> = HashSet::new();
    let mut scratch = Workbook::new();

    for (idx, (key, names)) in grouped {
        out.used_indices.insert(idx);
        *scratch.names_mut() = names;
        let Some(v) = stash::get_json(&scratch, &key) else {
            continue;
        };
        if let Some(version) = v.get("v").and_then(Json::as_u64)
            && version > u64::from(TIGER_SCRIPT_VERSION)
        {
            let name = v.get("name").and_then(Json::as_str).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
            out.newer.push(NewerEntry { name });
            continue;
        }
        let Ok(mut script) = serde_json::from_value::<StoredTigerScript>(v) else {
            continue;
        };
        script.name = script.name.trim().to_string();
        if check_script(&script).is_err() {
            continue;
        }
        let lower = script.name.to_ascii_lowercase();
        if !seen_names.insert(lower) {
            continue;
        }
        out.scripts.push(StoredEntry { key, script });
    }
    out
}

fn newer_name<'a>(newer: &'a [NewerEntry], name: &str) -> Option<&'a str> {
    let wanted = name.trim();
    newer.iter().filter_map(|e| e.name.as_deref()).find(|n| n.eq_ignore_ascii_case(wanted))
}

fn visible_blocked_keys(wb: &Workbook) -> HashSet<String> {
    wb.names.iter().filter(|n| !n.hidden && n.scope.is_none()).filter_map(|n| stash::item_key(&n.name)).collect()
}

fn next_free_key(wb: &Workbook, used_indices: &HashSet<u64>) -> Result<String> {
    let blocked = visible_blocked_keys(wb);
    (0..=u64::MAX)
        .filter(|i| !used_indices.contains(i))
        .map(|i| format!("{TIGER_KEY}{i}"))
        .find(|key| !blocked.contains(key))
        .ok_or_else(|| EngineError::Other("Could not allocate a storage slot for the Tiger script.".into()))
}

fn name_param<'a>(cmd: &str, p: &'a Json) -> Result<&'a str> {
    str_param(p, "name").filter(|n| !n.trim().is_empty()).ok_or_else(|| bad(cmd, "missing `name`"))
}

fn list_scripts_cmd(s: &mut Session, _: &Json) -> Result<Json> {
    let wb = &s.doc()?.wb;
    let items: Vec<Json> = list_scripts(wb).into_iter().map(|it| json!({"name": it.name, "v": it.v, "bytes": it.bytes, "lines": it.lines})).collect();
    Ok(Json::Array(items))
}

fn get_script_cmd(s: &mut Session, p: &Json) -> Result<Json> {
    let name = name_param("tiger.getScript", p)?;
    let script = get_script(&s.doc()?.wb, name).map_err(EngineError::Other)?;
    Ok(json!({"v": script.v, "name": script.name, "source": script.source}))
}

fn save_script_cmd(s: &mut Session, p: &Json) -> Result<Json> {
    let raw_name = str_param(p, "name").ok_or_else(|| bad("tiger.saveScript", "missing `name`"))?;
    let name = check_script_name(raw_name).map_err(|e| bad("tiger.saveScript", e))?;
    let source = match p.get("source") {
        Some(Json::String(text)) => text.clone(),
        None => return Err(bad("tiger.saveScript", "missing `source`")),
        Some(_) => return Err(bad("tiger.saveScript", "`source` must be a string")),
    };
    let replace = match p.get("replace") {
        None | Some(Json::Null) => false,
        Some(Json::Bool(b)) => *b,
        Some(_) => return Err(bad("tiger.saveScript", "`replace` must be true or false")),
    };

    let script = StoredTigerScript { v: TIGER_SCRIPT_VERSION, name, source };
    check_script(&script).map_err(|e| bad("tiger.saveScript", e))?;
    let encoded = serde_json::to_string(&script).map_err(|e| EngineError::Other(e.to_string()))?;
    let bytes = script.bytes();
    let lines = script.lines();
    let saved_name = script.name.clone();

    let replaced = edit(s, |cx| {
        let scanned = scan(&cx.wb);
        if let Some(kept) = newer_name(&scanned.newer, &script.name) {
            return Err(EngineError::Other(format!(
                "A Tiger script called '{kept}' was saved by a newer version of GridCraft; this version can't change it. Choose another name."
            )));
        }
        let existing = scanned.scripts.iter().find(|e| e.script.name.eq_ignore_ascii_case(&script.name));
        match existing {
            Some(entry) if !replace => {
                Err(EngineError::Other(format!("A Tiger script called '{}' already exists. Pass `replace: true` to replace it.", entry.script.name)))
            }
            Some(entry) => {
                let blocked = visible_blocked_keys(&cx.wb);
                let target_key = if blocked.contains(&entry.key) {
                    let fresh = next_free_key(&cx.wb, &scanned.used_indices)?;
                    stash::remove(&mut cx.wb, &entry.key);
                    fresh
                } else {
                    entry.key.clone()
                };
                stash::set(&mut cx.wb, &target_key, &encoded)?;
                Ok(true)
            }
            None => {
                let total = scanned.scripts.len().saturating_add(scanned.newer.len());
                if total >= MAX_TIGER_SCRIPTS {
                    let msg = match scanned.newer.len() {
                        0 => format!("A workbook can hold at most {MAX_TIGER_SCRIPTS} Tiger scripts."),
                        kept => format!(
                            "A workbook can hold at most {MAX_TIGER_SCRIPTS} Tiger scripts, and {kept} of the {total} in this one {} made by a newer version of GridCraft and kept unchanged.",
                            if kept == 1 { "was" } else { "were" }
                        ),
                    };
                    return Err(EngineError::Other(msg));
                }
                let key = next_free_key(&cx.wb, &scanned.used_indices)?;
                stash::set(&mut cx.wb, &key, &encoded)?;
                Ok(false)
            }
        }
    })?;

    Ok(json!({
        "name": saved_name,
        "v": TIGER_SCRIPT_VERSION,
        "bytes": bytes,
        "lines": lines,
        "replaced": replaced,
    }))
}

fn delete_script_cmd(s: &mut Session, p: &Json) -> Result<Json> {
    let name = name_param("tiger.deleteScript", p)?.trim().to_string();
    let deleted_name = edit(s, |cx| {
        let scanned = scan(&cx.wb);
        if let Some(entry) = scanned.scripts.into_iter().find(|e| e.script.name.eq_ignore_ascii_case(&name)) {
            stash::remove(&mut cx.wb, &entry.key);
            return Ok(entry.script.name);
        }
        if let Some(kept) = newer_name(&scanned.newer, &name) {
            return Err(EngineError::Other(format!(
                "A Tiger script called '{kept}' was saved by a newer version of GridCraft; this version can't delete it."
            )));
        }
        Err(EngineError::Other(format!("There is no Tiger script called '{name}'.")))
    })?;
    Ok(json!({"name": deleted_name, "deleted": true}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io;

    fn session() -> Session {
        let mut s = Session::new();
        s.new_workbook();
        s
    }

    #[test]
    fn save_list_get_replace_delete_and_undo_round_trip() {
        let mut s = session();

        assert_eq!(s.execute("tiger.listScripts", json!({})).unwrap(), json!([]));

        let saved = s.execute("tiger.saveScript", json!({"name": "  Totals  ", "source": "print(1);\nprint(2);\n"})).unwrap();
        assert_eq!(saved["name"], json!("Totals"));
        assert_eq!(saved["v"], json!(TIGER_SCRIPT_VERSION));
        assert_eq!(saved["lines"], json!(2));
        assert_eq!(saved["replaced"], json!(false));

        // Duplicate name without replace is refused case-insensitively.
        let dup = s.execute("tiger.saveScript", json!({"name": "totals", "source": "print(3);"})).unwrap_err();
        assert!(dup.to_string().contains("already exists"), "{dup}");

        // Replace updates content and casing.
        let replaced = s.execute("tiger.saveScript", json!({"name": "totals", "source": "print(99);", "replace": true})).unwrap();
        assert_eq!(replaced["replaced"], json!(true));
        assert_eq!(s.execute("tiger.getScript", json!({"name": "TOTALS"})).unwrap()["source"], json!("print(99);"));

        // Undo reverts the replace back to the original source.
        s.execute("edit.undo", json!({})).unwrap();
        assert_eq!(s.execute("tiger.getScript", json!({"name": "Totals"})).unwrap()["source"], json!("print(1);\nprint(2);\n"));

        // Redo reapplies the replace.
        s.execute("edit.redo", json!({})).unwrap();
        assert_eq!(s.execute("tiger.getScript", json!({"name": "totals"})).unwrap()["source"], json!("print(99);"));

        // Delete is undoable too.
        let del = s.execute("tiger.deleteScript", json!({"name": "TOTALS"})).unwrap();
        assert_eq!(del, json!({"name": "totals", "deleted": true}));
        assert_eq!(s.execute("tiger.listScripts", json!({})).unwrap(), json!([]));
        assert!(s.execute("tiger.getScript", json!({"name": "totals"})).is_err());

        s.execute("edit.undo", json!({})).unwrap();
        assert_eq!(s.execute("tiger.getScript", json!({"name": "totals"})).unwrap()["source"], json!("print(99);"));

        // Stored names are hidden from Name Manager.
        let nm = s.execute("formulas.nameManager", json!({})).unwrap();
        assert_eq!(nm, json!([]));
    }

    #[test]
    fn survives_xlsx_xlsm_and_json_round_trip_with_long_script_and_special_chars() {
        let mut s = session();
        // Long script spanning multiple 255-char literals and multiple 8192-char chunks, plus quotes/newlines/unicode.
        let mut long_source = String::from("import * as gc from \"gridcraft\";\n");
        for i in 0..400 {
            long_source.push_str(&format!("// line {i}: \"quoted\" & café — λ\n"));
        }
        s.execute("tiger.saveScript", json!({"name": "Long Script", "source": long_source})).unwrap();
        s.execute("tiger.saveScript", json!({"name": "Short", "source": "print(\"hi\");"})).unwrap();

        // Add a fake opaque VBA blob to verify .xlsm round-trip keeps both VBA and Tiger scripts untouched.
        let vba_blob = b"opaque-vba-bytes".to_vec();
        std::sync::Arc::make_mut(&mut s.doc_mut().unwrap().wb).vba_project = Some(vba_blob.clone().into());

        for filename in ["book.xlsx", "book.xlsm", "book.gridcraft.json"] {
            let bytes = io::save_bytes(&s.doc().unwrap().wb, filename).unwrap();
            let (reopened, warnings) = io::open_bytes(filename, &bytes).unwrap();
            assert!(
                warnings.iter().all(|w| filename.ends_with(".xlsm") && w.contains("VBA project")),
                "{filename}: unexpected warnings {warnings:?}"
            );

            let listed = list_scripts(&reopened);
            let names: Vec<&str> = listed.iter().map(|it| it.name.as_str()).collect();
            assert_eq!(names, vec!["Long Script", "Short"], "{filename}");
            assert_eq!(get_script(&reopened, "Long Script").unwrap().source, long_source, "{filename}");
            assert_eq!(get_script(&reopened, "short").unwrap().source, "print(\"hi\");", "{filename}");
            if filename.ends_with(".xlsm") {
                assert_eq!(reopened.vba_project.as_deref(), Some(&vba_blob), "VBA blob preserved in .xlsm");
            }
        }
    }

    #[test]
    fn enforces_name_size_and_count_limits() {
        let mut s = session();

        for bad_name in ["", "   ", "bad\nname", "bad\tname", "dir/script", "dir\\script"] {
            assert!(s.execute("tiger.saveScript", json!({"name": bad_name, "source": "1;"})).is_err(), "{bad_name:?}");
        }
        let too_long_name = "a".repeat(MAX_TIGER_SCRIPT_NAME + 1);
        assert!(s.execute("tiger.saveScript", json!({"name": too_long_name, "source": "1;"})).is_err());

        let too_long_source = "x".repeat(MAX_TIGER_SCRIPT_CHARS + 1);
        assert!(s.execute("tiger.saveScript", json!({"name": "Huge", "source": too_long_source})).is_err());

        // Non-string source and non-bool replace are rejected.
        assert!(s.execute("tiger.saveScript", json!({"name": "Ok", "source": 123})).is_err());
        assert!(s.execute("tiger.saveScript", json!({"name": "Ok", "source": "1;", "replace": "yes"})).is_err());

        // Count limit.
        for i in 0..MAX_TIGER_SCRIPTS {
            s.execute("tiger.saveScript", json!({"name": format!("S{i}"), "source": "print(1);"})).unwrap();
        }
        let overflow = s.execute("tiger.saveScript", json!({"name": "OneTooMany", "source": "print(1);"})).unwrap_err();
        assert!(overflow.to_string().contains(&MAX_TIGER_SCRIPTS.to_string()), "{overflow}");

        // Replacing an existing script still works when at capacity.
        s.execute("tiger.saveScript", json!({"name": "S0", "source": "print(2);", "replace": true})).unwrap();
    }

    #[test]
    fn newer_format_scripts_are_kept_unread_and_protect_their_names() {
        let mut s = session();
        {
            let wb = std::sync::Arc::make_mut(&mut s.doc_mut().unwrap().wb);
            stash::set(wb, "tiger_0", &json!({"v": TIGER_SCRIPT_VERSION + 1, "name": "Future", "source": "new syntax"}).to_string()).unwrap();
        }

        // Not listed or readable by this build.
        assert_eq!(s.execute("tiger.listScripts", json!({})).unwrap(), json!([]));
        let get_err = s.execute("tiger.getScript", json!({"name": "Future"})).unwrap_err();
        assert!(get_err.to_string().contains("newer version"), "{get_err}");

        // Saving or deleting with the same name is refused so future data isn't clobbered.
        let save_err = s.execute("tiger.saveScript", json!({"name": "future", "source": "1;", "replace": true})).unwrap_err();
        assert!(save_err.to_string().contains("newer version"), "{save_err}");
        let del_err = s.execute("tiger.deleteScript", json!({"name": "Future"})).unwrap_err();
        assert!(del_err.to_string().contains("newer version"), "{del_err}");

        // Saving a different script picks slot 1 and leaves slot 0 untouched through xlsx round trip.
        s.execute("tiger.saveScript", json!({"name": "Current", "source": "print(1);"})).unwrap();
        let bytes = io::save_bytes(&s.doc().unwrap().wb, "future.xlsx").unwrap();
        let (reopened, _) = io::open_bytes("future.xlsx", &bytes).unwrap();
        assert!(stash::get(&reopened, "tiger_0").is_some(), "future-version hidden name preserved");
        assert_eq!(get_script(&reopened, "Current").unwrap().source, "print(1);");
    }

    #[test]
    fn steps_around_visible_user_defined_name_colliding_with_storage_shape() {
        let mut s = session();
        {
            let wb = std::sync::Arc::make_mut(&mut s.doc_mut().unwrap().wb);
            wb.names_mut().push(DefinedName {
                name: "_gc_tiger_0_0".into(),
                scope: None,
                formula: "42".into(),
                comment: String::new(),
                hidden: false,
            });
        }
        s.execute("tiger.saveScript", json!({"name": "Safe", "source": "print(1);"})).unwrap();
        assert_eq!(s.execute("tiger.getScript", json!({"name": "Safe"})).unwrap()["source"], json!("print(1);"));
        // The user's visible name is still intact.
        let visible = s.doc().unwrap().wb.names.iter().find(|n| !n.hidden && n.name == "_gc_tiger_0_0");
        assert!(visible.is_some());
    }
}
