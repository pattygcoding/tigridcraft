//! Stored Tiger scripts kept inside the workbook through GridCraft's hidden defined-name
//! storage ([`super::stash`]).
//!
//! Each script is stored as one hidden workbook-scope item `_gc_tiger_<n>_<k>` holding versioned
//! JSON (`v: 2`):
//! `{"v": 2, "name": "<name>", "source": "<tiger source>", "trigger": "manual"|"open"|"edit", "scope": {"sheet": "...", "range": "A1:C10"}}`.
//! Existing v1 records (`{"v": 1, "name": "...", "source": "..."}`) migrate cleanly on read to
//! `trigger: "manual"` with `scope: None`. Because the chunks are ordinary hidden defined names
//! with Excel-safe string-literal formulas, stored scripts survive `.xlsx`, `.xlsm`, `.xltx`,
//! `.xltm`, and GridCraft JSON save/reopen round trips without touching VBA projects.

use std::collections::{BTreeMap, HashSet};

use gridcraft_core::{CellRef, RangeRef};
use gridcraft_model::{DefinedName, Workbook};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json, json};

use super::stash;
use super::{CommandSpec, EngineError, Result, Session, bad, cmd, edit, has_doc, str_param};

/// Storage schema version written by this build (`1` = manual-only, `2` = optional trigger/scope).
pub const TIGER_SCRIPT_VERSION: u32 = 2;
/// Maximum stored Tiger scripts per workbook (counting newer-format entries kept unread).
pub const MAX_TIGER_SCRIPTS: usize = 100;
/// Maximum script name length in Unicode scalar values (mirrors `MAX_MACRO_NAME` and Excel's
/// 255-character defined-name limit).
pub const MAX_TIGER_SCRIPT_NAME: usize = 255;
/// Maximum sheet-scope length in Unicode scalar values.
pub const MAX_TIGER_SCOPE_SHEET: usize = 255;
/// Maximum Tiger source length in Unicode scalar values (256 KiB of chars).
pub const MAX_TIGER_SCRIPT_CHARS: usize = 256 * 1024;

/// Hidden-data key prefix of a stored Tiger script (`tiger_<n>`).
const TIGER_KEY: &str = "tiger_";

/// When a stored Tiger script runs automatically.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TigerTrigger {
    /// Only runs when invoked explicitly (default).
    #[default]
    Manual,
    /// Runs when a trusted workbook is opened (or once the user allows handlers for the session).
    Open,
    /// Runs after a matching user cell edit commits (once handlers are allowed for the document).
    Edit,
}

impl TigerTrigger {
    /// Parses a trigger string (`"manual"`, `"open"`, or `"edit"`, ASCII case-insensitive).
    pub fn parse(raw: &str) -> std::result::Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "manual" => Ok(Self::Manual),
            "open" => Ok(Self::Open),
            "edit" => Ok(Self::Edit),
            _ => Err(format!("Unknown Tiger script trigger '{raw}'. Expected \"manual\", \"open\", or \"edit\".")),
        }
    }

    /// Canonical serialized name (`"manual"`, `"open"`, or `"edit"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Open => "open",
            Self::Edit => "edit",
        }
    }

    /// Human-readable English label for UI pickers and status lines.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Manual => "Manual",
            Self::Open => "Workbook open",
            Self::Edit => "After cell edit",
        }
    }

    /// Returns `true` when this trigger fires automatically on workbook events (`open` or `edit`).
    pub const fn is_event(self) -> bool {
        !matches!(self, Self::Manual)
    }
}

/// Optional sheet and A1-style range scope for an [`TigerTrigger::Edit`] handler.
///
/// Matching rule: an edited cell matches when `sheet` is `None` or equals the edited sheet name
/// (ASCII case-insensitive), AND `range` is `None` or the edited cell falls inside the parsed
/// [`RangeRef`]. Omitting both fields matches any cell edit on any sheet.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TigerTriggerScope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sheet: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<String>,
}

impl TigerTriggerScope {
    /// Returns `true` when neither sheet nor range restriction is set.
    pub fn is_empty(&self) -> bool {
        self.sheet.is_none() && self.range.is_none()
    }

    /// Reports whether an edit at `(sheet, cell)` falls within this scope.
    pub fn matches(&self, sheet: &str, cell: CellRef) -> bool {
        if let Some(expected_sheet) = self.sheet.as_deref()
            && !expected_sheet.eq_ignore_ascii_case(sheet)
        {
            return false;
        }
        if let Some(expected_range) = self.range.as_deref() {
            return RangeRef::parse(expected_range).is_some_and(|range| range.contains(cell));
        }
        true
    }

    /// Formats a compact human-readable scope descriptor (`Sheet1!A1:B10`, `Sheet1`, or `A1:B10`).
    pub fn describe(&self) -> Option<String> {
        match (self.sheet.as_deref(), self.range.as_deref()) {
            (Some(sheet), Some(range)) => Some(format!("{sheet}!{range}")),
            (Some(sheet), None) => Some(sheet.to_string()),
            (None, Some(range)) => Some(range.to_string()),
            (None, None) => None,
        }
    }
}

/// Workbook event that can invoke matching stored Tiger event handlers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TigerEvent {
    /// Workbook opened (after trust is granted for the session).
    Open,
    /// A cell edit committed on `sheet` at `cell`.
    Edit { sheet: String, cell: CellRef },
}

impl TigerEvent {
    /// Builds an edit event for `(sheet, cell)`.
    pub fn edit(sheet: impl Into<String>, cell: CellRef) -> Self {
        Self::Edit { sheet: sheet.into(), cell }
    }

    /// Parses an A1 cell address into an edit event on `sheet`.
    pub fn edit_a1(sheet: impl Into<String>, cell_a1: &str) -> std::result::Result<Self, String> {
        let cell = CellRef::parse(cell_a1).ok_or_else(|| format!("Invalid A1 cell address '{cell_a1}'."))?;
        Ok(Self::Edit { sheet: sheet.into(), cell })
    }

    /// Returns the [`TigerTrigger`] corresponding to this event kind.
    pub const fn trigger(&self) -> TigerTrigger {
        match self {
            Self::Open => TigerTrigger::Open,
            Self::Edit { .. } => TigerTrigger::Edit,
        }
    }
}

/// A stored Tiger script read from a workbook's hidden defined names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredTigerScript {
    /// Format version ([`TIGER_SCRIPT_VERSION`]; `1` records migrate to `Manual` on read).
    #[serde(default = "default_version")]
    pub v: u32,
    pub name: String,
    pub source: String,
    #[serde(default)]
    pub trigger: TigerTrigger,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<TigerTriggerScope>,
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

    /// Reports whether this script's trigger and scope match `event`.
    pub fn matches_event(&self, event: &TigerEvent) -> bool {
        match (self.trigger, event) {
            (TigerTrigger::Open, TigerEvent::Open) => true,
            (TigerTrigger::Edit, TigerEvent::Edit { sheet, cell }) => self.scope.as_ref().is_none_or(|scope| scope.matches(sheet, *cell)),
            _ => false,
        }
    }

    /// Formats a compact trigger summary for CLI/UI display (`manual`, `open`, `edit`, or
    /// `edit (Sheet1!A1:B10)`).
    pub fn trigger_summary(&self) -> String {
        format_trigger_summary(self.trigger, self.scope.as_ref())
    }
}

/// Summary metadata for a stored Tiger script (returned by `tiger.listScripts`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredTigerScriptSummary {
    pub name: String,
    pub v: u32,
    pub bytes: usize,
    pub lines: usize,
    #[serde(default)]
    pub trigger: TigerTrigger,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<TigerTriggerScope>,
}

impl StoredTigerScriptSummary {
    /// Formats a compact trigger summary for CLI/UI display (`manual`, `open`, `edit`, or
    /// `edit (Sheet1!A1:B10)`).
    pub fn trigger_summary(&self) -> String {
        format_trigger_summary(self.trigger, self.scope.as_ref())
    }
}

/// Formats a compact trigger + optional scope string.
pub fn format_trigger_summary(trigger: TigerTrigger, scope: Option<&TigerTriggerScope>) -> String {
    match (trigger, scope.and_then(TigerTriggerScope::describe)) {
        (TigerTrigger::Edit, Some(desc)) => format!("edit ({desc})"),
        _ => trigger.as_str().to_string(),
    }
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
            "{} → [{name, v, bytes, lines, trigger, scope?}] stored in the active workbook",
            has_doc,
            list_scripts_cmd
        ),
        cmd!(
            query "tiger.getScript",
            "Get Tiger Script",
            [],
            None,
            "{name} → {v, name, source, trigger, scope?}",
            has_doc,
            get_script_cmd
        ),
        cmd!(
            "tiger.saveScript",
            "Save Tiger Script",
            [],
            None,
            "{name, source, replace?: bool (default false), trigger?: \"manual\"|\"open\"|\"edit\", scope?: {sheet?, range?}} → {name, v, bytes, lines, replaced, trigger, scope?}",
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

/// Validates and normalizes an optional [`TigerTriggerScope`] for `trigger`.
///
/// Empty/whitespace fields normalize to `None`. Non-empty `range` values are parsed as A1
/// references (`A1`, `B2:D10`, `A:C`, `2:5`, with optional `$` anchors) and canonicalized via
/// [`RangeRef::a1`]. Scope fields are rejected when `trigger` is not [`TigerTrigger::Edit`].
pub fn check_trigger_scope(trigger: TigerTrigger, scope: Option<TigerTriggerScope>) -> std::result::Result<Option<TigerTriggerScope>, String> {
    let Some(raw) = scope else {
        return Ok(None);
    };
    let sheet = match raw.sheet {
        Some(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                if trimmed.chars().count() > MAX_TIGER_SCOPE_SHEET {
                    return Err(format!("A Tiger trigger sheet scope can be at most {MAX_TIGER_SCOPE_SHEET} characters long."));
                }
                if trimmed.chars().any(char::is_control) {
                    return Err("A Tiger trigger sheet scope can't hold line breaks or other control characters.".into());
                }
                Some(trimmed.to_string())
            }
        }
        None => None,
    };
    let range = match raw.range {
        Some(r) => {
            let trimmed = r.trim();
            if trimmed.is_empty() {
                None
            } else {
                let parsed = RangeRef::parse(trimmed)
                    .ok_or_else(|| format!("Invalid A1 range scope '{trimmed}'. Use an A1 cell or range such as A1, B2:D10, A:C, or 2:5."))?;
                Some(parsed.a1())
            }
        }
        None => None,
    };
    let normalized = if sheet.is_none() && range.is_none() { None } else { Some(TigerTriggerScope { sheet, range }) };
    if normalized.is_some() && trigger != TigerTrigger::Edit {
        return Err("Trigger scope (`sheet` or `range`) is only allowed when `trigger` is \"edit\".".into());
    }
    Ok(normalized)
}

/// Checks a complete stored Tiger script record against name, source, trigger, scope, version, and
/// stash limits.
pub fn check_script(script: &StoredTigerScript) -> std::result::Result<(), String> {
    if script.v == 0 {
        return Err("A Tiger script version must be at least 1.".into());
    }
    if script.v > TIGER_SCRIPT_VERSION {
        return Err(format!("This Tiger script uses format version {}, which this version of GridCraft can't read.", script.v));
    }
    if script.v == 1 && (script.trigger != TigerTrigger::Manual || script.scope.is_some()) {
        return Err("Version 1 Tiger scripts only support the `manual` trigger without a scope.".into());
    }
    let _ = check_script_name(&script.name)?;
    check_script_source(&script.source)?;
    let _ = check_trigger_scope(script.trigger, script.scope.clone())?;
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
            trigger: entry.script.trigger,
            scope: entry.script.scope,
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

/// Reports whether `wb` contains any stored Tiger script with an automatic event trigger (`open`
/// or `edit`).
pub fn has_event_handlers(wb: &Workbook) -> bool {
    scan(wb).scripts.iter().any(|entry| entry.script.trigger.is_event())
}

/// Counts stored automatic event handlers in `wb` as `(on_open_count, on_edit_count)`.
pub fn event_handler_counts(wb: &Workbook) -> (usize, usize) {
    let mut open_count = 0usize;
    let mut edit_count = 0usize;
    for entry in scan(wb).scripts {
        match entry.script.trigger {
            TigerTrigger::Open => open_count += 1,
            TigerTrigger::Edit => edit_count += 1,
            TigerTrigger::Manual => {}
        }
    }
    (open_count, edit_count)
}

/// Returns all readable stored Tiger scripts matching `event`, in saved slot order.
pub fn matching_scripts(wb: &Workbook, event: &TigerEvent) -> Vec<StoredTigerScript> {
    scan(wb).scripts.into_iter().map(|entry| entry.script).filter(|script| script.matches_event(event)).collect()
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
        let Ok(normalized_scope) = check_trigger_scope(script.trigger, script.scope.take()) else {
            continue;
        };
        script.scope = normalized_scope;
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

fn parse_trigger_param(p: &Json) -> Result<TigerTrigger> {
    match p.get("trigger") {
        None | Some(Json::Null) => Ok(TigerTrigger::Manual),
        Some(Json::String(raw)) => TigerTrigger::parse(raw).map_err(|e| bad("tiger.saveScript", e)),
        Some(_) => Err(bad("tiger.saveScript", "`trigger` must be \"manual\", \"open\", or \"edit\"")),
    }
}

fn parse_optional_string_field(obj: &Map<String, Json>, key: &str, ctx_name: &str) -> Result<Option<String>> {
    match obj.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(bad("tiger.saveScript", format!("`{ctx_name}` must be a string"))),
    }
}

fn parse_scope_param(p: &Json) -> Result<Option<TigerTriggerScope>> {
    let top_obj = p.as_object();
    let has_top_sheet = top_obj.and_then(|o| o.get("sheet")).is_some_and(|v| !v.is_null());
    let has_top_range = top_obj.and_then(|o| o.get("range")).is_some_and(|v| !v.is_null());

    match p.get("scope") {
        Some(Json::Object(scope_obj)) => {
            if has_top_sheet || has_top_range {
                return Err(bad("tiger.saveScript", "pass either `scope` or top-level `sheet`/`range`, not both"));
            }
            for key in scope_obj.keys() {
                if key != "sheet" && key != "range" {
                    return Err(bad("tiger.saveScript", format!("unknown key `{key}` in `scope` (expected `sheet` or `range`)")));
                }
            }
            let sheet = parse_optional_string_field(scope_obj, "sheet", "scope.sheet")?;
            let range = parse_optional_string_field(scope_obj, "range", "scope.range")?;
            Ok(Some(TigerTriggerScope { sheet, range }))
        }
        None | Some(Json::Null) => {
            let Some(obj) = top_obj else {
                return Ok(None);
            };
            let sheet = parse_optional_string_field(obj, "sheet", "sheet")?;
            let range = parse_optional_string_field(obj, "range", "range")?;
            if sheet.is_none() && range.is_none() { Ok(None) } else { Ok(Some(TigerTriggerScope { sheet, range })) }
        }
        Some(_) => Err(bad("tiger.saveScript", "`scope` must be an object with optional `sheet` and `range` strings")),
    }
}

fn summary_to_json(it: &StoredTigerScriptSummary) -> Json {
    let mut obj = Map::new();
    obj.insert("name".into(), json!(it.name));
    obj.insert("v".into(), json!(it.v));
    obj.insert("bytes".into(), json!(it.bytes));
    obj.insert("lines".into(), json!(it.lines));
    obj.insert("trigger".into(), json!(it.trigger));
    if let Some(scope) = &it.scope {
        obj.insert("scope".into(), json!(scope));
    }
    Json::Object(obj)
}

fn list_scripts_cmd(s: &mut Session, _: &Json) -> Result<Json> {
    let wb = &s.doc()?.wb;
    let items: Vec<Json> = list_scripts(wb).iter().map(summary_to_json).collect();
    Ok(Json::Array(items))
}

fn get_script_cmd(s: &mut Session, p: &Json) -> Result<Json> {
    let name = name_param("tiger.getScript", p)?;
    let script = get_script(&s.doc()?.wb, name).map_err(EngineError::Other)?;
    let mut obj = Map::new();
    obj.insert("v".into(), json!(script.v));
    obj.insert("name".into(), json!(script.name));
    obj.insert("source".into(), json!(script.source));
    obj.insert("trigger".into(), json!(script.trigger));
    if let Some(scope) = &script.scope {
        obj.insert("scope".into(), json!(scope));
    }
    Ok(Json::Object(obj))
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
    let trigger = parse_trigger_param(p)?;
    let raw_scope = parse_scope_param(p)?;
    let scope = check_trigger_scope(trigger, raw_scope).map_err(|e| bad("tiger.saveScript", e))?;

    let script = StoredTigerScript { v: TIGER_SCRIPT_VERSION, name, source, trigger, scope };
    check_script(&script).map_err(|e| bad("tiger.saveScript", e))?;
    let encoded = serde_json::to_string(&script).map_err(|e| EngineError::Other(e.to_string()))?;
    let bytes = script.bytes();
    let lines = script.lines();
    let saved_name = script.name.clone();
    let saved_trigger = script.trigger;
    let saved_scope = script.scope.clone();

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

    let mut out = Map::new();
    out.insert("name".into(), json!(saved_name));
    out.insert("v".into(), json!(TIGER_SCRIPT_VERSION));
    out.insert("bytes".into(), json!(bytes));
    out.insert("lines".into(), json!(lines));
    out.insert("replaced".into(), json!(replaced));
    out.insert("trigger".into(), json!(saved_trigger));
    if let Some(scope) = saved_scope {
        out.insert("scope".into(), json!(scope));
    }
    Ok(Json::Object(out))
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
        assert_eq!(saved["trigger"], json!("manual"));
        assert!(saved.get("scope").is_none());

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
    fn migrates_v1_records_to_manual_and_round_trips_v2_triggers_and_scopes() {
        let mut s = session();
        {
            let wb = std::sync::Arc::make_mut(&mut s.doc_mut().unwrap().wb);
            stash::set(wb, "tiger_0", &json!({"v": 1, "name": "LegacyV1", "source": "print(\"v1\");"}).to_string()).unwrap();
        }

        // Legacy v1 record reads cleanly as Manual with no scope.
        let legacy = get_script(&s.doc().unwrap().wb, "LegacyV1").unwrap();
        assert_eq!(legacy.v, 1);
        assert_eq!(legacy.trigger, TigerTrigger::Manual);
        assert_eq!(legacy.scope, None);
        assert!(!has_event_handlers(&s.doc().unwrap().wb));

        // Save v2 open and scoped edit scripts.
        let on_open = s.execute("tiger.saveScript", json!({"name": "OnOpen", "source": "print(\"opened\");", "trigger": "open"})).unwrap();
        assert_eq!(on_open["v"], json!(TIGER_SCRIPT_VERSION));
        assert_eq!(on_open["trigger"], json!("open"));
        assert!(on_open.get("scope").is_none());

        let on_edit = s
            .execute(
                "tiger.saveScript",
                json!({
                    "name": "WatchTotals",
                    "source": "print(\"edited\");",
                    "trigger": "edit",
                    "scope": {"sheet": "  Sales  ", "range": "$b$2:$d$10"}
                }),
            )
            .unwrap();
        assert_eq!(on_edit["trigger"], json!("edit"));
        assert_eq!(on_edit["scope"], json!({"sheet": "Sales", "range": "B2:D10"}));
        assert!(has_event_handlers(&s.doc().unwrap().wb));
        assert_eq!(event_handler_counts(&s.doc().unwrap().wb), (1, 1));

        // Round-trip v1 + v2 scripts through .xlsx, .xlsm, and .gridcraft.json.
        for filename in ["hooks.xlsx", "hooks.xlsm", "hooks.gridcraft.json"] {
            let bytes = io::save_bytes(&s.doc().unwrap().wb, filename).unwrap();
            let (reopened, warnings) = io::open_bytes(filename, &bytes).unwrap();
            assert!(warnings.is_empty(), "{filename}: unexpected warnings {warnings:?}");

            let listed = list_scripts(&reopened);
            assert_eq!(listed.len(), 3, "{filename}");
            assert_eq!(listed[0].name, "LegacyV1");
            assert_eq!(listed[0].trigger, TigerTrigger::Manual);
            assert_eq!(listed[0].scope, None);
            assert_eq!(listed[1].name, "OnOpen");
            assert_eq!(listed[1].trigger, TigerTrigger::Open);
            assert_eq!(listed[1].scope, None);
            assert_eq!(listed[2].name, "WatchTotals");
            assert_eq!(listed[2].trigger, TigerTrigger::Edit);
            assert_eq!(listed[2].scope, Some(TigerTriggerScope { sheet: Some("Sales".into()), range: Some("B2:D10".into()) }));
        }
    }

    #[test]
    fn validates_triggers_and_scopes_and_rejects_unknown_values() {
        let mut s = session();

        // Unknown or non-string trigger rejected.
        for bad_trigger in [json!("onSave"), json!(""), json!(123), json!(true)] {
            let err = s.execute("tiger.saveScript", json!({"name": "Bad", "source": "1;", "trigger": bad_trigger})).unwrap_err();
            assert!(err.to_string().contains("trigger"), "{bad_trigger}: {err}");
        }

        // Scope rejected when trigger is manual or open.
        let err = s
            .execute("tiger.saveScript", json!({"name": "ManualScoped", "source": "1;", "trigger": "manual", "scope": {"range": "A1"}}))
            .unwrap_err();
        assert!(err.to_string().contains("only allowed when `trigger` is \"edit\""), "{err}");

        let err = s
            .execute("tiger.saveScript", json!({"name": "OpenScoped", "source": "1;", "trigger": "open", "scope": {"sheet": "Sheet1"}}))
            .unwrap_err();
        assert!(err.to_string().contains("only allowed when `trigger` is \"edit\""), "{err}");

        // Invalid A1 ranges rejected.
        for bad_range in ["not-a-range", "Sheet1!A1:B2", "A0:B2", "A1:B2:C3", "1:0"] {
            let err = s
                .execute("tiger.saveScript", json!({"name": "BadRange", "source": "1;", "trigger": "edit", "scope": {"range": bad_range}}))
                .unwrap_err();
            assert!(err.to_string().contains("Invalid A1 range scope"), "{bad_range}: {err}");
        }

        // Unknown scope keys or wrong types rejected.
        assert!(s.execute("tiger.saveScript", json!({"name": "BadKey", "source": "1;", "trigger": "edit", "scope": {"column": "A"}})).is_err());
        assert!(s.execute("tiger.saveScript", json!({"name": "BadScopeType", "source": "1;", "trigger": "edit", "scope": "A1"})).is_err());
        assert!(
            s.execute("tiger.saveScript", json!({"name": "Both", "source": "1;", "trigger": "edit", "scope": {"range": "A1"}, "range": "A1"}))
                .is_err()
        );
        assert!(
            s.execute("tiger.saveScript", json!({"name": "BadSheet", "source": "1;", "trigger": "edit", "scope": {"sheet": "Line\nBreak"}})).is_err()
        );

        // Blank scope fields normalize to None even on manual/open.
        let ok = s
            .execute("tiger.saveScript", json!({"name": "BlankScope", "source": "1;", "trigger": "open", "scope": {"sheet": "  ", "range": ""}}))
            .unwrap();
        assert!(ok.get("scope").is_none());

        // Top-level sheet/range convenience parameters work when `scope` is absent.
        let top =
            s.execute("tiger.saveScript", json!({"name": "TopScope", "source": "1;", "trigger": "edit", "sheet": "Sheet1", "range": "c:e"})).unwrap();
        assert_eq!(top["scope"], json!({"sheet": "Sheet1", "range": "C:E"}));
    }

    #[test]
    fn scope_matching_checks_sheet_case_insensitively_and_range_containment() {
        let mut s = session();
        s.execute("tiger.saveScript", json!({"name": "ManualOne", "source": "1;", "trigger": "manual"})).unwrap();
        s.execute("tiger.saveScript", json!({"name": "OpenOne", "source": "1;", "trigger": "open"})).unwrap();
        s.execute("tiger.saveScript", json!({"name": "EditAll", "source": "1;", "trigger": "edit"})).unwrap();
        s.execute("tiger.saveScript", json!({"name": "EditSheet", "source": "1;", "trigger": "edit", "scope": {"sheet": "Sales"}})).unwrap();
        s.execute("tiger.saveScript", json!({"name": "EditRange", "source": "1;", "trigger": "edit", "scope": {"range": "B2:C4"}})).unwrap();
        s.execute("tiger.saveScript", json!({"name": "EditBoth", "source": "1;", "trigger": "edit", "scope": {"sheet": "Sales", "range": "B2:C4"}}))
            .unwrap();

        let wb = &s.doc().unwrap().wb;
        let open_names: Vec<String> = matching_scripts(wb, &TigerEvent::Open).into_iter().map(|s| s.name).collect();
        assert_eq!(open_names, vec!["OpenOne"]);

        let inside_sales: Vec<String> = matching_scripts(wb, &TigerEvent::edit_a1("sales", "C3").unwrap()).into_iter().map(|s| s.name).collect();
        assert_eq!(inside_sales, vec!["EditAll", "EditSheet", "EditRange", "EditBoth"]);

        let outside_range_sales: Vec<String> =
            matching_scripts(wb, &TigerEvent::edit_a1("Sales", "D4").unwrap()).into_iter().map(|s| s.name).collect();
        assert_eq!(outside_range_sales, vec!["EditAll", "EditSheet"]);

        let inside_other_sheet: Vec<String> =
            matching_scripts(wb, &TigerEvent::edit_a1("Sheet1", "B2").unwrap()).into_iter().map(|s| s.name).collect();
        assert_eq!(inside_other_sheet, vec!["EditAll", "EditRange"]);

        let outside_both: Vec<String> = matching_scripts(wb, &TigerEvent::edit_a1("Sheet1", "Z9").unwrap()).into_iter().map(|s| s.name).collect();
        assert_eq!(outside_both, vec!["EditAll"]);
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
