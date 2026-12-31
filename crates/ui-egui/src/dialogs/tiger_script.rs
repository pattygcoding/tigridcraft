//! Tiger Script dialog (`tigerScript`) and workbook event-hook UI: edit, save, load, delete,
//! configure automatic triggers (`manual`, `open`, `edit` with optional sheet/range scope), gate
//! untrusted workbooks via a non-blocking notice bar, and run scripts off the UI thread through
//! `gridcraft-script` and the `tiger.*` commands.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use egui::{Key, Sense, Stroke, StrokeKind, vec2};
use gridcraft_engine::DocState;
use gridcraft_engine::core::{CellRef, RangeRef, unquote_sheet};
use gridcraft_script::{
    BackgroundEventRun, BackgroundRun, EventRunSummary, EventTrustDecision, EventTrustState, ScriptOptions, StoredTigerScript,
    StoredTigerScriptSummary, TigerEvent, TigerTrigger, TigerTriggerScope, evaluate_event_trust, event_handler_counts, format_trigger_summary,
    has_event_handlers, is_event_handler_active, list_stored_scripts, load_stored_script, matching_scripts, stored_script_filename,
};
use serde_json::{Map, Value as Json, json};

use super::{Dialog, SheetApp};
use crate::code_editor::{self, FieldOptions, Lang};
use crate::i18n::Language;
use crate::icons::{self, Icon};
use crate::theme::{self, Tokens};
use crate::widgets::icon_button;

/// Virtual filename passed to `gridcraft_script::run_script` for unsaved editor diagnostics.
pub const SCRIPT_FILENAME: &str = "tiger-script.tg";

/// Undo history label recorded for edits performed by the dialog.
pub const UNDO_LABEL: &str = "Run Tiger Script";

/// Default sample script shown when no scripts are stored in the workbook and the dialog opens empty.
pub const DEFAULT_SOURCE: &str = r#"import * as gridcraft from "gridcraft";

gridcraft.run("cell.set", {"cell": "A1", "input": "Hello from Tiger"});
gridcraft.run("cell.set", {"cell": "A2", "input": "=21*2"});
print("Wrote A1 and A2 on " + gridcraft.active_sheet() + ": " + str(gridcraft.get_cell("A2")));
"#;

/// User commands that count as cell-value edits for `After cell edit` Tiger hooks.
///
/// `edit.undo`, `edit.redo`, formatting commands, script saves/deletes, and script-driven edits
/// are intentionally excluded so undoing or running a hook never re-triggers an edit hook.
const CELL_EDIT_COMMANDS: &[&str] = &[
    "cell.set",
    "range.setValues",
    "range.fill",
    "edit.fillDown",
    "edit.fillRight",
    "edit.fillUp",
    "edit.fillLeft",
    "edit.fillSeries",
    "edit.paste",
    "edit.pasteSpecial",
    "edit.clear",
    "edit.clearContents",
    "edit.clearAll",
    "edit.replace",
    "edit.replaceAll",
];

/// Captured result of the most recent Tiger script run in this dialog.
#[derive(Clone, Debug, PartialEq)]
pub enum TigerScriptRun {
    Ok { output: String, return_value: Option<Json>, changed: bool },
    Stopped { output: String },
    Err { kind: String, origin: String, message: String, output: String },
}

/// Inline status line shown in the Tiger Script dialog after save, load, delete, or run actions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TigerScriptStatus {
    pub text: String,
    pub is_error: bool,
}

impl TigerScriptStatus {
    pub fn info(text: impl Into<String>) -> Self {
        Self { text: text.into(), is_error: false }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self { text: text.into(), is_error: true }
    }
}

/// Non-blocking banner shown under the ribbon when an automatic Tiger event script fails, stops,
/// or hits a host conflict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TigerEventNotice {
    pub doc_uid: u64,
    pub text: String,
    pub is_error: bool,
    pub script_name: Option<String>,
    pub offer_undo: bool,
}

#[derive(Debug)]
enum ActiveRunKind {
    Manual { run: BackgroundRun, script_name: Option<String> },
    Event { run: BackgroundEventRun, doc_uid: u64 },
}

#[derive(Debug)]
struct ActiveTigerRun {
    kind: ActiveRunKind,
    focus_stop: bool,
}

impl ActiveTigerRun {
    fn cancel(&self) {
        match &self.kind {
            ActiveRunKind::Manual { run, .. } => run.cancel(),
            ActiveRunKind::Event { run, .. } => run.cancel(),
        }
    }

    fn is_cancelling(&self) -> bool {
        match &self.kind {
            ActiveRunKind::Manual { run, .. } => run.is_cancelling(),
            ActiveRunKind::Event { run, .. } => run.is_cancelling(),
        }
    }

    fn is_event(&self) -> bool {
        matches!(self.kind, ActiveRunKind::Event { .. })
    }
}

/// Session-scoped Tiger script dialog and event-hook state kept on [`SheetApp`].
#[derive(Debug)]
pub struct TigerScriptState {
    pub source: String,
    pub script_name: String,
    pub selected_script: Option<String>,
    pub trigger: TigerTrigger,
    pub scope_sheet: String,
    pub scope_range: String,
    pub last_run: Option<TigerScriptRun>,
    pub status: Option<TigerScriptStatus>,
    pub pending_overwrite: Option<String>,
    pub deleted_backup: Option<StoredTigerScript>,
    pub loaded_doc: Option<u64>,
    pub initialized: bool,
    pub event_notice: Option<TigerEventNotice>,
    active_run: Option<ActiveTigerRun>,
    seen_docs: HashSet<u64>,
    doc_trust: HashMap<u64, EventTrustState>,
    pending_open: Option<u64>,
    pending_edit: Option<(u64, String, CellRef)>,
}

impl Default for TigerScriptState {
    fn default() -> Self {
        Self {
            source: DEFAULT_SOURCE.to_string(),
            script_name: String::new(),
            selected_script: None,
            trigger: TigerTrigger::Manual,
            scope_sheet: String::new(),
            scope_range: String::new(),
            last_run: None,
            status: None,
            pending_overwrite: None,
            deleted_backup: None,
            loaded_doc: None,
            initialized: false,
            event_notice: None,
            active_run: None,
            seen_docs: HashSet::new(),
            doc_trust: HashMap::new(),
            pending_open: None,
            pending_edit: None,
        }
    }
}

impl TigerScriptState {
    /// Reports whether any Tiger script (manual or event handler) is currently executing on the
    /// background worker.
    pub fn is_running(&self) -> bool {
        self.active_run.is_some()
    }

    /// Reports whether an automatic event-handler batch is currently executing in the background.
    pub fn is_event_running(&self) -> bool {
        self.active_run.as_ref().is_some_and(ActiveTigerRun::is_event)
    }

    /// Reports whether cancellation has been requested for the active background run.
    pub fn is_stopping(&self) -> bool {
        self.active_run.as_ref().is_some_and(ActiveTigerRun::is_cancelling)
    }

    /// Returns the recorded session trust state for `doc_uid`, if any.
    pub fn doc_trust_state(&self, doc_uid: u64) -> Option<EventTrustState> {
        self.doc_trust.get(&doc_uid).copied()
    }

    /// Reports whether `doc` has automatic Tiger event scripts that are currently disabled or
    /// awaiting user approval.
    pub fn event_scripts_disabled_for(&self, doc: &DocState) -> bool {
        let has_handlers = has_event_handlers(&doc.wb);
        if !has_handlers {
            return false;
        }
        evaluate_event_trust(doc.trust, self.doc_trust.get(&doc.uid).copied(), true) != EventTrustDecision::Run
    }

    /// Reports whether `doc` should show the session trust-gate notice bar.
    pub fn needs_trust_prompt_for(&self, doc: &DocState) -> bool {
        let has_handlers = has_event_handlers(&doc.wb);
        if !has_handlers {
            return false;
        }
        evaluate_event_trust(doc.trust, self.doc_trust.get(&doc.uid).copied(), true) == EventTrustDecision::Prompt
    }
}

/// Formats a structured Tiger script failure for display (kind, origin when present, and message).
pub fn format_failure_summary(kind: &str, origin: &str, message: &str) -> String {
    match (kind.is_empty(), origin.is_empty()) {
        (false, false) => format!("[{kind}] {origin}: {message}"),
        (false, true) => format!("[{kind}] {message}"),
        (true, false) => format!("{origin}: {message}"),
        (true, true) => message.to_string(),
    }
}

/// Formats a JSON return value for display in the output area.
pub fn format_return_value(value: &Json) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

/// Formats a saved script picker entry so automatic triggers stand out next to manual scripts.
pub fn picker_item_label(item: &StoredTigerScriptSummary) -> String {
    match item.trigger {
        TigerTrigger::Manual => item.name.clone(),
        TigerTrigger::Open => format!("{} [On open]", item.name),
        TigerTrigger::Edit => match item.scope.as_ref().and_then(TigerTriggerScope::describe) {
            Some(desc) => format!("{} [After edit: {desc}]", item.name),
            None => format!("{} [After edit]", item.name),
        },
    }
}

/// Builds the trust-gate prompt message for a workbook with `open_count` open handlers and
/// `edit_count` after-edit handlers.
pub fn trigger_notice_text(open_count: usize, edit_count: usize, lang: Language) -> String {
    match (open_count, edit_count) {
        (1, 0) => lang.tr("This workbook contains 1 automatic Tiger script (on open). Allow event scripts for this session?").to_string(),
        (o, 0) => lang.tr_fill(
            "This workbook contains {count} automatic Tiger scripts (on open). Allow event scripts for this session?",
            &[("count", &o.to_string())],
        ),
        (0, 1) => lang.tr("This workbook contains 1 automatic Tiger script (after cell edit). Allow event scripts for this session?").to_string(),
        (0, e) => lang.tr_fill(
            "This workbook contains {count} automatic Tiger scripts (after cell edit). Allow event scripts for this session?",
            &[("count", &e.to_string())],
        ),
        (o, e) => lang.tr_fill(
            "This workbook contains automatic Tiger scripts ({open} on open, {edit} after cell edit). Allow event scripts for this session?",
            &[("open", &o.to_string()), ("edit", &e.to_string())],
        ),
    }
}

/// Returns a notice about the active workbook state if no workbook is open, or if the workbook or
/// active sheet is read-only or protected. The boolean is `true` when execution is blocked.
pub fn workbook_notice(session: &gridcraft_engine::Session, lang: Language) -> Option<(String, bool)> {
    let Some(doc) = session.active() else {
        return Some((lang.tr("No active workbook is open.").to_string(), true));
    };
    let read_only = doc.read_only_source.is_some();
    let sheet_protected = doc.wb.active().is_some_and(|sh| sh.is_protected());
    let structure_protected = doc.wb.protected_structure;
    if read_only && (sheet_protected || structure_protected) {
        Some((lang.tr("This workbook is open read-only and has protection enabled; blocked edits will fail and roll back.").to_string(), false))
    } else if sheet_protected {
        Some((lang.tr("The active sheet is protected; edits to locked cells will fail and roll back.").to_string(), false))
    } else if structure_protected {
        Some((lang.tr("Workbook structure is protected; sheet structure changes will fail and roll back.").to_string(), false))
    } else if read_only {
        Some((lang.tr("This workbook is open read-only; changes cannot be saved back to the original file.").to_string(), false))
    } else {
        None
    }
}

/// Grants session trust for automatic Tiger event handlers on the active workbook and schedules
/// any matching `Workbook open` handlers.
pub fn allow_events_for_active(app: &mut SheetApp, ctx: Option<&egui::Context>) {
    let Some(doc) = app.session.active() else {
        return;
    };
    let uid = doc.uid;
    let has_open = !matching_scripts(&doc.wb, &TigerEvent::Open).is_empty();
    app.tiger_script.seen_docs.insert(uid);
    app.tiger_script.doc_trust.insert(uid, EventTrustState::Allowed);
    if app.tiger_script.event_notice.as_ref().is_some_and(|n| n.doc_uid == uid) {
        app.tiger_script.event_notice = None;
    }
    if has_open {
        app.tiger_script.pending_open = Some(uid);
    }
    if let Some(ctx) = ctx {
        ctx.request_repaint();
    }
}

/// Denies automatic Tiger event handlers on the active workbook for the rest of this session.
pub fn deny_events_for_active(app: &mut SheetApp) {
    let Some(uid) = app.session.active().map(|d| d.uid) else {
        return;
    };
    app.tiger_script.seen_docs.insert(uid);
    app.tiger_script.doc_trust.insert(uid, EventTrustState::Denied);
    if app.tiger_script.pending_open == Some(uid) {
        app.tiger_script.pending_open = None;
    }
    if app.tiger_script.pending_edit.as_ref().is_some_and(|(doc_uid, ..)| *doc_uid == uid) {
        app.tiger_script.pending_edit = None;
    }
}

/// Re-opens the session trust prompt for the active workbook when automatic Tiger event scripts
/// were previously denied.
pub fn reopen_trust_prompt_for_active(app: &mut SheetApp) {
    let Some(doc) = app.session.active() else {
        return;
    };
    if !has_event_handlers(&doc.wb) {
        return;
    }
    let uid = doc.uid;
    if app.tiger_script.doc_trust.get(&uid).copied() == Some(EventTrustState::Denied) {
        app.tiger_script.doc_trust.insert(uid, EventTrustState::Pending);
    }
}

/// Records a committed user cell edit on `(doc_uid, sheet, cell)` and queues matching `edit`
/// handlers if automatic handlers are allowed for that workbook.
///
/// Multiple edits before the UI goes idle coalesce into the latest event so bursts (such as a
/// fill or scripted sequence) do not queue redundant runs and never drop the final edit.
pub fn notify_cell_edit(app: &mut SheetApp, doc_uid: u64, sheet: String, cell: CellRef) {
    if is_event_handler_active() {
        return;
    }
    let Some(doc) = app.session.documents().iter().find(|d| d.uid == doc_uid) else {
        return;
    };
    let event = TigerEvent::Edit { sheet: sheet.clone(), cell };
    let has_matching = !matching_scripts(&doc.wb, &event).is_empty();
    match evaluate_event_trust(doc.trust, app.tiger_script.doc_trust.get(&doc_uid).copied(), has_matching) {
        EventTrustDecision::Run => {
            app.tiger_script.pending_edit = Some((doc_uid, sheet, cell));
        }
        EventTrustDecision::Prompt => {
            app.tiger_script.doc_trust.entry(doc_uid).or_insert(EventTrustState::Pending);
        }
        EventTrustDecision::Disabled | EventTrustDecision::NoHandlers => {}
    }
}

/// Inspects a completed user engine command and forwards cell-content mutations to
/// [`notify_cell_edit`].
pub fn notify_command_edit(app: &mut SheetApp, id: &str, params: &Json) {
    if !CELL_EDIT_COMMANDS.contains(&id) {
        return;
    }
    let Some((doc_uid, sheet, cell)) = resolve_edited_cell(&app.session, params) else {
        return;
    };
    notify_cell_edit(app, doc_uid, sheet, cell);
}

fn resolve_edited_cell(session: &gridcraft_engine::Session, params: &Json) -> Option<(u64, String, CellRef)> {
    let doc = session.active()?;
    let active_sheet_idx = doc.wb.active_sheet();
    let mut sheet_name = doc.wb.sheet(active_sheet_idx).map(|s| s.name.clone())?;
    let mut cell = doc.selection.current().start;

    if let Some(sheet_val) = params.get("sheet") {
        if let Some(name) = sheet_val.as_str() {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                sheet_name = doc
                    .wb
                    .sheets
                    .iter()
                    .find(|s| s.name.eq_ignore_ascii_case(trimmed))
                    .map(|s| s.name.clone())
                    .unwrap_or_else(|| trimmed.to_string());
            }
        } else if let Some(idx) = sheet_val.as_u64().and_then(|n| usize::try_from(n).ok())
            && let Some(sh) = doc.wb.sheet(idx)
        {
            sheet_name = sh.name.clone();
        }
    }

    let addr = params.get("cell").or_else(|| params.get("range")).and_then(Json::as_str);
    if let Some(raw) = addr {
        let trimmed = raw.trim();
        let (maybe_sheet, body) = match trimmed.rsplit_once('!') {
            Some((s, b)) => (Some(unquote_sheet(s)), b),
            None => (None, trimmed),
        };
        if let Some(prefixed) = maybe_sheet
            && !prefixed.is_empty()
        {
            sheet_name = doc.wb.sheets.iter().find(|s| s.name.eq_ignore_ascii_case(&prefixed)).map(|s| s.name.clone()).unwrap_or(prefixed);
        }
        if let Some(parsed_cell) = CellRef::parse(body) {
            cell = parsed_cell;
        } else if let Some(parsed_range) = RangeRef::parse(body) {
            cell = parsed_range.start;
        }
    }

    Some((doc.uid, sheet_name, cell))
}

/// Per-frame Tiger event lifecycle tick: prunes closed documents, polls any running background
/// script or event batch, inspects newly opened workbooks for on-open handlers, and launches
/// queued event runs once the UI is idle.
pub fn tick_events(app: &mut SheetApp, ctx: Option<&egui::Context>) {
    let open_uids: HashSet<u64> = app.session.documents().iter().map(|d| d.uid).collect();
    app.tiger_script.seen_docs.retain(|uid| open_uids.contains(uid));
    app.tiger_script.doc_trust.retain(|uid, _| open_uids.contains(uid));
    if app.tiger_script.pending_open.is_some_and(|uid| !open_uids.contains(&uid)) {
        app.tiger_script.pending_open = None;
    }
    if app.tiger_script.pending_edit.as_ref().is_some_and(|(uid, ..)| !open_uids.contains(uid)) {
        app.tiger_script.pending_edit = None;
    }
    if app.tiger_script.event_notice.as_ref().is_some_and(|n| !open_uids.contains(&n.doc_uid)) {
        app.tiger_script.event_notice = None;
    }

    poll_active_script(app, ctx);

    // Inspect unseen active workbook once for open-time trust gate or immediate local open hook.
    if let Some(doc) = app.session.active() {
        let uid = doc.uid;
        if app.tiger_script.seen_docs.insert(uid) {
            let has_handlers = has_event_handlers(&doc.wb);
            if has_handlers {
                match evaluate_event_trust(doc.trust, app.tiger_script.doc_trust.get(&uid).copied(), true) {
                    EventTrustDecision::Prompt => {
                        app.tiger_script.doc_trust.insert(uid, EventTrustState::Pending);
                    }
                    EventTrustDecision::Run => {
                        app.tiger_script.doc_trust.insert(uid, EventTrustState::Allowed);
                        if !matching_scripts(&doc.wb, &TigerEvent::Open).is_empty() {
                            app.tiger_script.pending_open = Some(uid);
                        }
                    }
                    EventTrustDecision::Disabled | EventTrustDecision::NoHandlers => {}
                }
            }
        }
    }

    // Launch at most one queued event run when the UI is idle.
    if !is_ui_idle_for_events(app) {
        return;
    }
    let Some(active_uid) = app.session.active().map(|d| d.uid) else {
        return;
    };
    if app.tiger_script.pending_open == Some(active_uid) {
        app.tiger_script.pending_open = None;
        start_event_run(app, active_uid, TigerEvent::Open, ctx.cloned());
        return;
    }
    if app.tiger_script.pending_edit.as_ref().is_some_and(|(uid, ..)| *uid == active_uid)
        && let Some((doc_uid, sheet, cell)) = app.tiger_script.pending_edit.take()
    {
        start_event_run(app, doc_uid, TigerEvent::Edit { sheet, cell }, ctx.cloned());
    }
}

fn is_ui_idle_for_events(app: &SheetApp) -> bool {
    if app.tiger_script.is_running()
        || app.editor.is_some()
        || app.text_box_editor.is_some()
        || app.grid.drag_select
        || !matches!(app.grid.drag, crate::grid::Drag::None)
    {
        return false;
    }
    let Some(doc) = app.session.active() else {
        return false;
    };
    !app.session.in_group(doc.uid)
}

fn start_event_run(app: &mut SheetApp, doc_uid: u64, event: TigerEvent, ctx: Option<egui::Context>) {
    let Some(doc) = app.session.active().filter(|d| d.uid == doc_uid) else {
        return;
    };
    let has_matching = !matching_scripts(&doc.wb, &event).is_empty();
    if evaluate_event_trust(doc.trust, app.tiger_script.doc_trust.get(&doc_uid).copied(), has_matching) != EventTrustDecision::Run {
        return;
    }
    let wake = ctx.as_ref().map(|c| {
        let repaint_ctx = c.clone();
        Box::new(move || repaint_ctx.request_repaint()) as Box<dyn FnOnce() + Send>
    });
    match BackgroundEventRun::start_with_wake(&app.session, event, ScriptOptions::default(), wake) {
        Ok(run) => {
            app.tiger_script.active_run = Some(ActiveTigerRun { kind: ActiveRunKind::Event { run, doc_uid }, focus_stop: false });
            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        }
        Err(failure) => {
            let lang = app.ui.language;
            let text = lang.tr_fill("Automatic Tiger script could not start: {error}", &[("error", &failure.message)]);
            app.tiger_script.event_notice = Some(TigerEventNotice { doc_uid, text, is_error: true, script_name: None, offer_undo: false });
        }
    }
}

/// Renders the non-blocking Tiger event notice bar directly below the ribbon:
/// - Trust-gate prompt (`Run` / `Don't run`) for untrusted workbooks containing event scripts.
/// - Active background event indicator with `Stop`.
/// - Failure / cancellation feedback with optional `Undo` and `Open Script` actions.
pub fn event_notice_bar(app: &mut SheetApp, ui: &mut egui::Ui) {
    let Some(doc) = app.session.active() else {
        return;
    };
    let active_uid = doc.uid;
    let lang = app.ui.language;
    let t = Tokens::get(ui.ctx());

    // 1. Trust gate prompt takes priority while undecided.
    if app.tiger_script.needs_trust_prompt_for(doc) {
        let (open_count, edit_count) = event_handler_counts(&doc.wb);
        let text = trigger_notice_text(open_count, edit_count, lang);
        let mut allow_clicked = false;
        let mut deny_clicked = false;
        egui::Panel::top("tiger_trust_bar").frame(egui::Frame::NONE.fill(t.notice_warn_bg).inner_margin(egui::Margin::symmetric(12, 4))).show(
            ui,
            |ui| {
                let bar = ui.max_rect();
                ui.painter().rect_stroke(bar, 0.0, Stroke::new(1.0, t.notice_warn_border), StrokeKind::Inside);
                egui::containers::Sides::new().shrink_left().wrap().show(
                    ui,
                    |ui| {
                        let (r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                        icons::paint(ui.painter(), r, Icon::Lock, t.notice_warn_border);
                        ui.add_space(6.0);
                        let lbl = ui.add(egui::Label::new(egui::RichText::new(&text).font(theme::ui_font(12.5)).color(t.text)).wrap());
                        ui.ctx().accesskit_node_builder(lbl.id, |node| node.set_live(egui::accesskit::Live::Polite));
                    },
                    |ui| {
                        if icon_button(ui, Icon::Close, t.text_dim, "Dismiss", vec2(20.0, 20.0)).clicked() {
                            deny_clicked = true;
                        }
                        if ui.button(egui::RichText::new(lang.tr("Don't run")).font(theme::ui_font(12.5))).clicked() {
                            deny_clicked = true;
                        }
                        if ui
                            .add(egui::Button::new(egui::RichText::new(lang.tr("Run")).font(theme::ui_font(12.5)).color(t.on_accent)).fill(t.accent))
                            .clicked()
                        {
                            allow_clicked = true;
                        }
                    },
                );
            },
        );
        if allow_clicked {
            allow_events_for_active(app, Some(ui.ctx()));
        } else if deny_clicked {
            deny_events_for_active(app);
        }
        return;
    }

    // 2. Non-blocking running banner while an automatic event handler batch executes.
    if app.tiger_script.is_event_running() {
        let stopping = app.tiger_script.is_stopping();
        let text = if stopping { lang.tr("Stopping automatic Tiger script…") } else { lang.tr("Running automatic Tiger script…") };
        let mut stop_clicked = false;
        egui::Panel::top("tiger_event_running_bar")
            .frame(egui::Frame::NONE.fill(t.notice_info_bg).inner_margin(egui::Margin::symmetric(12, 4)))
            .show(ui, |ui| {
                let bar = ui.max_rect();
                ui.painter().rect_stroke(bar, 0.0, Stroke::new(1.0, t.notice_info_border), StrokeKind::Inside);
                egui::containers::Sides::new().shrink_left().wrap().show(
                    ui,
                    |ui| {
                        let (r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                        icons::paint(ui.painter(), r, Icon::Note, t.notice_info_border);
                        ui.add_space(6.0);
                        let lbl = ui.add(egui::Label::new(egui::RichText::new(text).font(theme::ui_font(12.5)).color(t.text)).wrap());
                        ui.ctx().accesskit_node_builder(lbl.id, |node| node.set_live(egui::accesskit::Live::Polite));
                    },
                    |ui| {
                        let stop_label = if stopping { lang.tr("Stopping…") } else { lang.tr("Stop") };
                        if ui
                            .add_enabled(
                                !stopping,
                                egui::Button::new(egui::RichText::new(stop_label).font(theme::ui_font(12.5)).color(t.danger))
                                    .stroke(Stroke::new(1.0, t.danger)),
                            )
                            .clicked()
                        {
                            stop_clicked = true;
                        }
                    },
                );
            });
        if stop_clicked {
            stop_active_script(app);
        }
        return;
    }

    // 3. Failure or stopped banner for the active document.
    let Some(notice) = app.tiger_script.event_notice.clone().filter(|n| n.doc_uid == active_uid) else {
        return;
    };
    let (bg, border, icon) =
        if notice.is_error { (t.notice_warn_bg, t.notice_warn_border, Icon::Lock) } else { (t.notice_info_bg, t.notice_info_border, Icon::Note) };
    let mut dismiss = false;
    let mut undo_clicked = false;
    let mut open_script: Option<String> = None;
    egui::Panel::top("tiger_event_notice_bar").frame(egui::Frame::NONE.fill(bg).inner_margin(egui::Margin::symmetric(12, 4))).show(ui, |ui| {
        let bar = ui.max_rect();
        ui.painter().rect_stroke(bar, 0.0, Stroke::new(1.0, border), StrokeKind::Inside);
        egui::containers::Sides::new().shrink_left().wrap().show(
            ui,
            |ui| {
                let (r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                icons::paint(ui.painter(), r, icon, border);
                ui.add_space(6.0);
                let lbl = ui.add(egui::Label::new(egui::RichText::new(&notice.text).font(theme::ui_font(12.5)).color(t.text)).wrap());
                ui.ctx().accesskit_node_builder(lbl.id, |node| node.set_live(egui::accesskit::Live::Polite));
            },
            |ui| {
                if icon_button(ui, Icon::Close, t.text_dim, "Dismiss", vec2(20.0, 20.0)).clicked() {
                    dismiss = true;
                }
                if notice.offer_undo && ui.button(egui::RichText::new(lang.tr("Undo")).font(theme::ui_font(12.5))).clicked() {
                    undo_clicked = true;
                }
                if let Some(name) = &notice.script_name
                    && ui.button(egui::RichText::new(lang.tr("Open Script")).font(theme::ui_font(12.5))).clicked()
                {
                    open_script = Some(name.clone());
                }
            },
        );
    });
    if undo_clicked {
        app.run_or_alert("edit.undo", json!({}));
        app.tiger_script.event_notice = None;
    } else if let Some(name) = open_script {
        load_script_into_editor(app, &name);
        app.open_dialog("tigerScript", json!({}));
        app.tiger_script.event_notice = None;
    } else if dismiss {
        app.tiger_script.event_notice = None;
    }
}

fn apply_loaded_script(state: &mut TigerScriptState, loaded: StoredTigerScript) {
    state.source = loaded.source;
    state.script_name = loaded.name.clone();
    state.selected_script = Some(loaded.name);
    state.trigger = loaded.trigger;
    match loaded.scope {
        Some(scope) => {
            state.scope_sheet = scope.sheet.unwrap_or_default();
            state.scope_range = scope.range.unwrap_or_default();
        }
        None => {
            state.scope_sheet.clear();
            state.scope_range.clear();
        }
    }
}

/// Synchronizes dialog state with the active workbook when the dialog opens or the active
/// workbook changes. Pre-fills [`DEFAULT_SOURCE`] only when no scripts are stored and the editor
/// opens empty; otherwise loads the first stored script automatically.
pub fn sync_with_workbook(app: &mut SheetApp) -> Vec<StoredTigerScriptSummary> {
    let active_uid = app.session.active().map(|d| d.uid);
    let stored = if active_uid.is_some() { list_stored_scripts(&mut app.session).unwrap_or_default() } else { Vec::new() };
    if app.tiger_script.is_running() {
        return stored;
    }

    let switched_doc = app.tiger_script.initialized && app.tiger_script.loaded_doc != active_uid;
    if !app.tiger_script.initialized || switched_doc {
        app.tiger_script.initialized = true;
        app.tiger_script.loaded_doc = active_uid;
        app.tiger_script.pending_overwrite = None;
        app.tiger_script.deleted_backup = None;
        if switched_doc {
            app.tiger_script.status = None;
            app.tiger_script.last_run = None;
        }
        if let Some(first) = stored.first() {
            let can_autofill = switched_doc || app.tiger_script.source.is_empty() || app.tiger_script.source == DEFAULT_SOURCE;
            if can_autofill && let Ok(loaded) = load_stored_script(&mut app.session, &first.name) {
                apply_loaded_script(&mut app.tiger_script, loaded);
            }
        } else {
            app.tiger_script.selected_script = None;
            if switched_doc || app.tiger_script.source.is_empty() {
                app.tiger_script.source = DEFAULT_SOURCE.to_string();
                app.tiger_script.script_name.clear();
                app.tiger_script.trigger = TigerTrigger::Manual;
                app.tiger_script.scope_sheet.clear();
                app.tiger_script.scope_range.clear();
            }
        }
    } else if let Some(sel) = app.tiger_script.selected_script.as_deref()
        && !stored.iter().any(|s| s.name.eq_ignore_ascii_case(sel))
    {
        app.tiger_script.selected_script = None;
    }

    stored
}

/// Loads a stored script by name into the editor.
pub fn load_script_into_editor(app: &mut SheetApp, name: &str) {
    let lang = app.ui.language;
    match load_stored_script(&mut app.session, name) {
        Ok(loaded) => {
            let loaded_name = loaded.name.clone();
            let trigger_note = loaded.trigger.is_event().then(|| loaded.trigger_summary());
            apply_loaded_script(&mut app.tiger_script, loaded);
            app.tiger_script.pending_overwrite = None;
            let msg = match trigger_note {
                Some(summary) => lang.tr_fill("Loaded script “{name}” ({trigger})", &[("name", &loaded_name), ("trigger", &summary)]),
                None => lang.tr_fill("Loaded script “{name}”", &[("name", &loaded_name)]),
            };
            app.tiger_script.status = Some(TigerScriptStatus::info(msg));
        }
        Err(e) => {
            app.tiger_script.status = Some(TigerScriptStatus::error(crate::clean_error(&e)));
        }
    }
}

fn build_save_params(name: &str, source: &str, trigger: TigerTrigger, scope_sheet: &str, scope_range: &str, replace: bool) -> Json {
    let mut params = Map::new();
    params.insert("name".into(), json!(name));
    params.insert("source".into(), json!(source));
    params.insert("replace".into(), json!(replace));
    params.insert("trigger".into(), json!(trigger));
    if trigger == TigerTrigger::Edit {
        let sheet = scope_sheet.trim();
        let range = scope_range.trim();
        if !sheet.is_empty() || !range.is_empty() {
            let mut scope = Map::new();
            if !sheet.is_empty() {
                scope.insert("sheet".into(), json!(sheet));
            }
            if !range.is_empty() {
                scope.insert("range".into(), json!(range));
            }
            params.insert("scope".into(), Json::Object(scope));
        }
    }
    Json::Object(params)
}

/// Saves the editor source, trigger, and optional scope into the active workbook using
/// `tiger.saveScript`.
pub fn save_active_script(app: &mut SheetApp, replace: bool) -> bool {
    let lang = app.ui.language;
    let name = app.tiger_script.script_name.trim().to_string();
    if name.is_empty() {
        app.tiger_script.status = Some(TigerScriptStatus::error(lang.tr("Enter a script name before saving.")));
        return false;
    }
    let source = app.tiger_script.source.clone();
    let trigger = app.tiger_script.trigger;
    let scope_sheet = app.tiger_script.scope_sheet.clone();
    let scope_range = app.tiger_script.scope_range.clone();
    let params = build_save_params(&name, &source, trigger, &scope_sheet, &scope_range, replace);
    match app.run("tiger.saveScript", params) {
        Ok(val) => {
            let saved_name = val.get("name").and_then(Json::as_str).unwrap_or(&name).to_string();
            let saved_scope: Option<TigerTriggerScope> = val.get("scope").and_then(|v| serde_json::from_value(v.clone()).ok());
            app.tiger_script.script_name = saved_name.clone();
            app.tiger_script.selected_script = Some(saved_name.clone());
            match &saved_scope {
                Some(scope) => {
                    app.tiger_script.scope_sheet = scope.sheet.clone().unwrap_or_default();
                    app.tiger_script.scope_range = scope.range.clone().unwrap_or_default();
                }
                None => {
                    app.tiger_script.scope_sheet.clear();
                    app.tiger_script.scope_range.clear();
                }
            }
            app.tiger_script.pending_overwrite = None;
            app.tiger_script.deleted_backup = None;
            // Authoring an event script in a workbook that opened without untrusted event handlers
            // marks this session document allowed (never overriding an explicit denial/pending gate).
            if trigger.is_event()
                && let Some(uid) = app.session.active().map(|d| d.uid)
            {
                app.tiger_script.doc_trust.entry(uid).or_insert(EventTrustState::Allowed);
            }
            let msg = if trigger.is_event() {
                let summary = format_trigger_summary(trigger, saved_scope.as_ref());
                lang.tr_fill("Saved script “{name}” ({trigger})", &[("name", &saved_name), ("trigger", &summary)])
            } else {
                lang.tr_fill("Saved script “{name}”", &[("name", &saved_name)])
            };
            app.tiger_script.status = Some(TigerScriptStatus::info(msg));
            true
        }
        Err(e) => {
            app.tiger_script.status = Some(TigerScriptStatus::error(crate::clean_error(&e)));
            false
        }
    }
}

/// Handles a Save button press: saves immediately when creating a new script or updating the
/// currently selected script, and asks for inline overwrite confirmation when targeting a
/// different existing script.
fn request_save_script(app: &mut SheetApp, stored: &[StoredTigerScriptSummary]) {
    let trimmed = app.tiger_script.script_name.trim().to_string();
    if trimmed.is_empty() {
        let lang = app.ui.language;
        app.tiger_script.status = Some(TigerScriptStatus::error(lang.tr("Enter a script name before saving.")));
        return;
    }
    let existing = stored.iter().find(|s| s.name.eq_ignore_ascii_case(&trimmed));
    match existing {
        Some(found) => {
            let same_selected = app.tiger_script.selected_script.as_deref().is_some_and(|sel| sel.eq_ignore_ascii_case(&found.name));
            if same_selected {
                save_active_script(app, true);
            } else {
                app.tiger_script.pending_overwrite = Some(found.name.clone());
            }
        }
        None => {
            save_active_script(app, false);
        }
    }
}

/// Deletes a stored script from the active workbook and keeps a reversible undo backup in dialog
/// state so the user can restore it in one click.
pub fn delete_active_script(app: &mut SheetApp, name: &str) -> bool {
    let lang = app.ui.language;
    let backup = load_stored_script(&mut app.session, name).ok();
    match app.run("tiger.deleteScript", json!({"name": name})) {
        Ok(val) => {
            let deleted_name = val.get("name").and_then(Json::as_str).unwrap_or(name).to_string();
            if app.tiger_script.selected_script.as_deref().is_some_and(|sel| sel.eq_ignore_ascii_case(&deleted_name)) {
                app.tiger_script.selected_script = None;
            }
            if app.tiger_script.script_name.trim().eq_ignore_ascii_case(&deleted_name) {
                app.tiger_script.script_name.clear();
            }
            app.tiger_script.pending_overwrite = None;
            app.tiger_script.deleted_backup = backup;
            let msg = lang.tr_fill("Deleted script “{name}”", &[("name", &deleted_name)]);
            app.tiger_script.status = Some(TigerScriptStatus::info(msg));
            true
        }
        Err(e) => {
            app.tiger_script.status = Some(TigerScriptStatus::error(crate::clean_error(&e)));
            false
        }
    }
}

/// Restores the most recently deleted script, using workbook undo when it is still the top undo
/// entry and falling back to `tiger.saveScript` otherwise.
pub fn undo_deleted_script(app: &mut SheetApp) -> bool {
    let Some(backup) = app.tiger_script.deleted_backup.clone() else {
        return false;
    };
    let lang = app.ui.language;
    let top_is_delete = app.session.active().and_then(|d| d.undo.last()).is_some_and(|entry| entry.label == "Delete Tiger Script");
    let restored = if top_is_delete {
        app.run("edit.undo", json!({})).is_ok()
    } else {
        let sheet = backup.scope.as_ref().and_then(|s| s.sheet.as_deref()).unwrap_or("");
        let range = backup.scope.as_ref().and_then(|s| s.range.as_deref()).unwrap_or("");
        let params = build_save_params(&backup.name, &backup.source, backup.trigger, sheet, range, false);
        app.run("tiger.saveScript", params).is_ok()
    };
    if restored {
        let name = backup.name.clone();
        app.tiger_script.deleted_backup = None;
        app.tiger_script.pending_overwrite = None;
        apply_loaded_script(&mut app.tiger_script, backup);
        let msg = lang.tr_fill("Restored script “{name}”", &[("name", &name)]);
        app.tiger_script.status = Some(TigerScriptStatus::info(msg));
        true
    } else {
        app.tiger_script.status = Some(TigerScriptStatus::error(lang.tr("Could not restore the deleted script.")));
        false
    }
}

fn start_new_script(app: &mut SheetApp, has_stored_scripts: bool) {
    app.tiger_script.selected_script = None;
    app.tiger_script.script_name.clear();
    app.tiger_script.trigger = TigerTrigger::Manual;
    app.tiger_script.scope_sheet.clear();
    app.tiger_script.scope_range.clear();
    app.tiger_script.pending_overwrite = None;
    app.tiger_script.source = if has_stored_scripts { String::new() } else { DEFAULT_SOURCE.to_string() };
    app.tiger_script.status = None;
}

/// Starts running the script currently stored in `app.tiger_script.source` in the background
/// against a copy-on-write snapshot of `app.session`.
pub fn execute_active_script(app: &mut SheetApp) {
    start_active_script(app, None);
}

/// Starts executing the active Tiger script on a background worker thread and schedules an
/// immediate UI repaint via `ctx` when the worker finishes.
pub fn start_active_script(app: &mut SheetApp, ctx: Option<egui::Context>) {
    if app.tiger_script.is_running() {
        return;
    }
    let lang = app.ui.language;
    if app.session.active().is_none() {
        let msg = lang.tr("No active workbook is open.").to_string();
        app.tiger_script.last_run =
            Some(TigerScriptRun::Err { kind: "host error".to_string(), origin: String::new(), message: msg.clone(), output: String::new() });
        app.tiger_script.status = Some(TigerScriptStatus::error(msg));
        return;
    }
    app.tiger_script.pending_overwrite = None;
    let options = ScriptOptions::default().with_undo_label(UNDO_LABEL);
    let source = app.tiger_script.source.clone();
    let script_name = app.tiger_script.selected_script.clone();
    let filename = script_name.as_deref().map(stored_script_filename).unwrap_or_else(|| SCRIPT_FILENAME.to_string());
    let wake = ctx.as_ref().map(|c| {
        let repaint_ctx = c.clone();
        Box::new(move || repaint_ctx.request_repaint()) as Box<dyn FnOnce() + Send>
    });
    match BackgroundRun::start_with_wake(&app.session, source, filename, options, wake) {
        Ok(run) => {
            let status_text = match &script_name {
                Some(name) => lang.tr_fill("Running “{name}”…", &[("name", name)]),
                None => lang.tr("Running script…").to_string(),
            };
            app.tiger_script.status = Some(TigerScriptStatus::info(status_text));
            app.tiger_script.active_run = Some(ActiveTigerRun { kind: ActiveRunKind::Manual { run, script_name }, focus_stop: true });
            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        }
        Err(failure) => {
            app.tiger_script.status = Some(TigerScriptStatus::error(lang.tr("Script failed — changes rolled back")));
            app.tiger_script.last_run =
                Some(TigerScriptRun::Err { kind: failure.kind, origin: failure.origin, message: failure.message, output: failure.output });
        }
    }
}

/// Requests cooperative cancellation of the currently running background Tiger script or event run.
pub fn stop_active_script(app: &mut SheetApp) {
    let Some(active) = app.tiger_script.active_run.as_ref() else {
        return;
    };
    active.cancel();
    let lang = app.ui.language;
    app.tiger_script.status = Some(TigerScriptStatus::info(lang.tr("Stopping script…")));
}

/// Updates the status line when the user tries to close the dialog (Escape or window close button)
/// while a script is still running.
pub(crate) fn blocked_close_notice(app: &mut SheetApp) {
    if !app.tiger_script.is_running() || app.tiger_script.is_stopping() {
        return;
    }
    let lang = app.ui.language;
    app.tiger_script.status = Some(TigerScriptStatus::info(lang.tr("Script is running — click Stop to cancel before closing.")));
}

/// Polls an active background Tiger script or event-handler run without blocking the UI thread.
///
/// Returns `true` when a run completed or stopped on this poll.
pub fn poll_active_script(app: &mut SheetApp, ctx: Option<&egui::Context>) -> bool {
    enum FinishedRun {
        Manual { result: gridcraft_script::BackgroundResult, script_name: Option<String> },
        Event { result: gridcraft_script::BackgroundEventResult, doc_uid: u64 },
    }

    let finished = match app.tiger_script.active_run.as_mut() {
        Some(ActiveTigerRun { kind: ActiveRunKind::Manual { run, script_name }, .. }) => {
            run.try_finish().map(|result| FinishedRun::Manual { result, script_name: script_name.clone() })
        }
        Some(ActiveTigerRun { kind: ActiveRunKind::Event { run, doc_uid }, .. }) => {
            let doc_uid = *doc_uid;
            run.try_finish().map(|result| FinishedRun::Event { result, doc_uid })
        }
        None => return false,
    };

    let Some(finished) = finished else {
        if let Some(ctx) = ctx {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        return false;
    };

    app.tiger_script.active_run = None;
    let lang = app.ui.language;
    match finished {
        FinishedRun::Manual { result, script_name } => {
            let cancelled = result.is_cancelled();
            match result.apply(&mut app.session) {
                Ok(outcome) => {
                    app.after_engine();
                    let status_text = match (&script_name, outcome.changed) {
                        (Some(name), true) => lang.tr_fill("Ran “{name}” — workbook changed", &[("name", name)]),
                        (Some(name), false) => lang.tr_fill("Ran “{name}” — workbook unchanged", &[("name", name)]),
                        (None, true) => lang.tr("Ran script — workbook changed").to_string(),
                        (None, false) => lang.tr("Ran script — workbook unchanged").to_string(),
                    };
                    app.tiger_script.status = Some(TigerScriptStatus::info(status_text));
                    app.tiger_script.last_run =
                        Some(TigerScriptRun::Ok { output: outcome.output, return_value: outcome.return_value, changed: outcome.changed });
                }
                Err(failure) if cancelled || failure.kind == "interrupted" => {
                    app.tiger_script.status = Some(TigerScriptStatus::info(lang.tr("Stopped — no changes applied")));
                    app.tiger_script.last_run = Some(TigerScriptRun::Stopped { output: failure.output });
                }
                Err(failure) => {
                    app.tiger_script.status = Some(TigerScriptStatus::error(lang.tr("Script failed — changes rolled back")));
                    app.tiger_script.last_run =
                        Some(TigerScriptRun::Err { kind: failure.kind, origin: failure.origin, message: failure.message, output: failure.output });
                }
            }
        }
        FinishedRun::Event { result, doc_uid } => {
            let cancelled = result.is_cancelled();
            match result.apply(&mut app.session) {
                Ok(summary) => apply_event_run_feedback(app, doc_uid, summary, cancelled, lang),
                Err(failure) if cancelled || failure.kind == "interrupted" => {
                    app.tiger_script.event_notice = Some(TigerEventNotice {
                        doc_uid,
                        text: lang.tr("Stopped automatic Tiger script — no changes applied.").to_string(),
                        is_error: false,
                        script_name: None,
                        offer_undo: false,
                    });
                }
                Err(failure) => {
                    let text = lang.tr_fill("Automatic Tiger script skipped: {error}", &[("error", &failure.message)]);
                    app.tiger_script.event_notice = Some(TigerEventNotice { doc_uid, text, is_error: true, script_name: None, offer_undo: false });
                }
            }
        }
    }
    if let Some(ctx) = ctx {
        ctx.request_repaint();
    }
    true
}

fn apply_event_run_feedback(app: &mut SheetApp, doc_uid: u64, summary: EventRunSummary, cancelled: bool, lang: Language) {
    if summary.any_changed {
        app.after_engine();
    }
    if cancelled || summary.cancelled {
        let msg = lang.tr("Stopped automatic Tiger script — no changes applied.").to_string();
        app.tiger_script.status = Some(TigerScriptStatus::info(lang.tr("Stopped — no changes applied")));
        app.tiger_script.event_notice = Some(TigerEventNotice { doc_uid, text: msg, is_error: false, script_name: None, offer_undo: false });
        return;
    }
    if let Some((failed_name, failure)) = summary.failures().next() {
        let detail = format_failure_summary(&failure.kind, &failure.origin, &failure.message);
        let extra = summary.failed().saturating_sub(1);
        let text = if extra == 0 {
            lang.tr_fill("Tiger event script “{name}” failed (changes rolled back): {detail}", &[("name", failed_name), ("detail", &detail)])
        } else {
            lang.tr_fill(
                "Tiger event script “{name}” failed (+{extra} more; failed changes rolled back): {detail}",
                &[("name", failed_name), ("extra", &extra.to_string()), ("detail", &detail)],
            )
        };
        let can_undo = app.session.documents().iter().find(|d| d.uid == doc_uid).is_some_and(|d| !d.undo.is_empty());
        app.tiger_script.status = Some(TigerScriptStatus::error(lang.tr("Script failed — changes rolled back")));
        app.tiger_script.last_run = Some(TigerScriptRun::Err {
            kind: failure.kind.clone(),
            origin: failure.origin.clone(),
            message: failure.message.clone(),
            output: failure.output.clone(),
        });
        app.tiger_script.event_notice =
            Some(TigerEventNotice { doc_uid, text, is_error: true, script_name: Some(failed_name.to_string()), offer_undo: can_undo });
        return;
    }
    if app.tiger_script.event_notice.as_ref().is_some_and(|n| n.doc_uid == doc_uid) {
        app.tiger_script.event_notice = None;
    }
    if summary.matched() > 0 {
        let toast_msg = if summary.matched() == 1 {
            let name = summary.reports.first().map(|r| r.name.as_str()).unwrap_or("");
            lang.tr_fill("Ran Tiger event script “{name}”", &[("name", name)])
        } else {
            lang.tr_fill("Ran {count} Tiger event scripts", &[("count", &summary.matched().to_string())])
        };
        app.toast = Some((toast_msg, crate::now_ms()));
    }
}

/// Renders the `tigerScript` dialog body.
pub(super) fn tiger_script(app: &mut SheetApp, ui: &mut egui::Ui, d: &mut Dialog, open: &mut bool) {
    poll_active_script(app, Some(ui.ctx()));
    let lang = app.ui.language;
    let t = Tokens::get(ui.ctx());
    let stored = sync_with_workbook(app);
    let running = app.tiger_script.is_running();
    let stopping = app.tiger_script.is_stopping();

    if let Some((notice, blocking)) = workbook_notice(&app.session, lang) {
        let color = if blocking { t.danger } else { t.text_dim };
        ui.add(egui::Label::new(egui::RichText::new(notice).color(color)).wrap());
        ui.add_space(4.0);
    }

    if let Some(doc) = app.session.active()
        && app.tiger_script.event_scripts_disabled_for(doc)
    {
        let mut allow_clicked = false;
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(lang.tr("Automatic event scripts are disabled for this workbook.")).small().color(t.text_dim));
            if ui.add_enabled(!running, egui::Button::new(lang.tr("Allow for session")).min_size(vec2(108.0, 22.0))).clicked() {
                allow_clicked = true;
            }
        });
        ui.add_space(4.0);
        if allow_clicked {
            allow_events_for_active(app, Some(ui.ctx()));
        }
    }

    render_script_manager(app, ui, lang, &stored, running);
    ui.add_space(4.0);
    render_trigger_row(app, ui, lang, running);
    if !running {
        render_overwrite_confirm(app, ui, lang);
    }
    render_status_line(app, ui, lang, running);

    ui.add_space(4.0);
    ui.label(lang.tr("Script:"));
    let edit_id = ui.scope_id().with("tiger-script-source");
    let row_h = ui.ctx().fonts_mut(|f| f.row_height(&code_editor::font()));
    let mut editor_resp = None;
    egui::Frame::new().fill(t.input_bg).stroke(egui::Stroke::new(1.0, t.input_border)).corner_radius(4.0).inner_margin(4.0).show(ui, |ui| {
        let options =
            FieldOptions { max_height: row_h * 12.0, interactive: !running, name: lang.tr("Tiger script source"), ..FieldOptions::new(Lang::Tiger) };
        editor_resp = Some(code_editor::code_field(ui, edit_id, &mut app.tiger_script.source, &options).response);
    });
    if let Some(resp) = editor_resp
        && !running
        && !d.focus_initialized
    {
        resp.request_focus();
        d.focus_initialized = true;
    }

    ui.add_space(8.0);
    let focus_stop = app.tiger_script.active_run.as_mut().is_some_and(|active| std::mem::take(&mut active.focus_stop));
    let controls = ControlsState { running, stopping, focus_stop, has_output: app.tiger_script.last_run.is_some() };
    match render_controls(ui, lang, controls, open) {
        ControlAction::None => {}
        ControlAction::Run => start_active_script(app, Some(ui.ctx().clone())),
        ControlAction::Stop => stop_active_script(app),
        ControlAction::Clear => app.tiger_script.last_run = None,
    }

    ui.add_space(6.0);
    ui.separator();
    ui.add_space(4.0);
    render_output(ui, lang, app.tiger_script.is_running(), app.tiger_script.is_stopping(), app.tiger_script.last_run.as_ref());
}

fn render_script_manager(app: &mut SheetApp, ui: &mut egui::Ui, lang: Language, stored: &[StoredTigerScriptSummary], running: bool) {
    let mut load_name: Option<String> = None;
    let mut new_clicked = false;
    let mut save_clicked = false;
    let mut delete_name: Option<String> = None;

    ui.add_enabled_ui(!running, |ui| {
        ui.horizontal(|ui| {
            let saved_label = ui.label(lang.tr("Saved:"));
            let selected_item =
                app.tiger_script.selected_script.as_deref().and_then(|sel| stored.iter().find(|item| item.name.eq_ignore_ascii_case(sel)));
            let picker_text = match (selected_item, &app.tiger_script.selected_script, stored.is_empty()) {
                (Some(item), _, _) => picker_item_label(item),
                (None, Some(name), _) => name.clone(),
                (None, None, true) => lang.tr("No saved scripts").to_string(),
                (None, None, false) => lang.tr("Unsaved script").to_string(),
            };
            let combo = egui::ComboBox::from_id_salt("tiger-script-picker").width(175.0).selected_text(picker_text).show_ui(ui, |ui| {
                let new_selected = app.tiger_script.selected_script.is_none();
                if ui.selectable_label(new_selected, lang.tr("New script")).clicked() {
                    new_clicked = true;
                }
                for item in stored {
                    let selected = app.tiger_script.selected_script.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(&item.name));
                    if ui.selectable_label(selected, picker_item_label(item)).clicked() {
                        load_name = Some(item.name.clone());
                    }
                }
            });
            let combo_resp = combo.response.labelled_by(saved_label.id);
            combo_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, !running, lang.tr("Saved scripts")));

            let name_label = ui.label(lang.tr("Name:"));
            let name_resp = ui.add(
                egui::TextEdit::singleline(&mut app.tiger_script.script_name)
                    .id_salt("tiger-script-name")
                    .desired_width(135.0)
                    .hint_text(lang.tr("Script name")),
            );
            let name_resp = name_resp.labelled_by(name_label.id);
            if name_resp.changed() {
                app.tiger_script.pending_overwrite = None;
            }

            let has_doc = app.session.active().is_some();
            let trimmed = app.tiger_script.script_name.trim().to_string();
            if ui.add_enabled(has_doc && !trimmed.is_empty(), egui::Button::new(lang.tr("Save")).min_size(vec2(58.0, 26.0))).clicked() {
                save_clicked = true;
            }

            let delete_target = app
                .tiger_script
                .selected_script
                .clone()
                .or_else(|| stored.iter().find(|s| s.name.eq_ignore_ascii_case(&trimmed)).map(|s| s.name.clone()));
            if ui.add_enabled(has_doc && delete_target.is_some(), egui::Button::new(lang.tr("Delete")).min_size(vec2(64.0, 26.0))).clicked() {
                delete_name = delete_target;
            }
        });
    });

    if running {
        return;
    }
    if new_clicked {
        start_new_script(app, !stored.is_empty());
    }
    if let Some(name) = load_name {
        load_script_into_editor(app, &name);
    }
    if save_clicked {
        request_save_script(app, stored);
    }
    if let Some(name) = delete_name {
        delete_active_script(app, &name);
    }
}

fn render_trigger_row(app: &mut SheetApp, ui: &mut egui::Ui, lang: Language, running: bool) {
    let mut picked_trigger: Option<TigerTrigger> = None;
    let mut scope_submitted = false;

    ui.add_enabled_ui(!running, |ui| {
        ui.horizontal(|ui| {
            let runs_on_label = ui.label(lang.tr("Runs on:"));
            let current = app.tiger_script.trigger;
            let combo = egui::ComboBox::from_id_salt("tiger-script-trigger").width(135.0).selected_text(lang.tr(current.label())).show_ui(ui, |ui| {
                for choice in [TigerTrigger::Manual, TigerTrigger::Open, TigerTrigger::Edit] {
                    if ui.selectable_label(current == choice, lang.tr(choice.label())).clicked() && choice != current {
                        picked_trigger = Some(choice);
                    }
                }
            });
            let combo_resp = combo.response.labelled_by(runs_on_label.id);
            combo_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, !running, lang.tr("Runs on")));

            if app.tiger_script.trigger == TigerTrigger::Edit {
                let sheet_label = ui.label(lang.tr("Sheet:"));
                let sheet_resp = ui
                    .add(
                        egui::TextEdit::singleline(&mut app.tiger_script.scope_sheet)
                            .id_salt("tiger-script-scope-sheet")
                            .desired_width(105.0)
                            .hint_text(lang.tr("Any sheet")),
                    )
                    .labelled_by(sheet_label.id);
                let range_label = ui.label(lang.tr("Range:"));
                let range_resp = ui
                    .add(
                        egui::TextEdit::singleline(&mut app.tiger_script.scope_range)
                            .id_salt("tiger-script-scope-range")
                            .desired_width(120.0)
                            .hint_text(lang.tr("Any cell")),
                    )
                    .labelled_by(range_label.id);
                if (sheet_resp.lost_focus() || range_resp.lost_focus()) && ui.input(|i| i.key_pressed(Key::Enter)) {
                    scope_submitted = true;
                }
            }
        });
    });

    if running {
        return;
    }
    let editing_selected =
        app.tiger_script.selected_script.as_deref().is_some_and(|sel| sel.eq_ignore_ascii_case(app.tiger_script.script_name.trim()));

    if let Some(next_trigger) = picked_trigger {
        app.tiger_script.trigger = next_trigger;
        if next_trigger != TigerTrigger::Edit {
            app.tiger_script.scope_sheet.clear();
            app.tiger_script.scope_range.clear();
        }
        if editing_selected && app.session.active().is_some() {
            save_active_script(app, true);
        }
    } else if scope_submitted && editing_selected && app.session.active().is_some() {
        save_active_script(app, true);
    }
}

fn render_overwrite_confirm(app: &mut SheetApp, ui: &mut egui::Ui, lang: Language) {
    let Some(existing) = app.tiger_script.pending_overwrite.clone() else {
        return;
    };
    let t = Tokens::get(ui.ctx());
    ui.add_space(4.0);
    let mut replace_clicked = false;
    let mut cancel_clicked = false;
    egui::Frame::new()
        .fill(t.notice_warn_bg)
        .stroke(egui::Stroke::new(1.0, t.notice_warn_border))
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(8, 5))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                let prompt = lang.tr_fill("Script “{name}” already exists. Replace it?", &[("name", &existing)]);
                let lbl = ui.label(egui::RichText::new(prompt).color(t.text));
                ui.ctx().accesskit_node_builder(lbl.id, |node| node.set_live(egui::accesskit::Live::Polite));
                if ui
                    .add(egui::Button::new(egui::RichText::new(lang.tr("Replace")).color(t.on_accent)).fill(t.accent).min_size(vec2(68.0, 24.0)))
                    .clicked()
                {
                    replace_clicked = true;
                }
                if ui.add(egui::Button::new(lang.tr("Cancel")).min_size(vec2(64.0, 24.0))).clicked() {
                    cancel_clicked = true;
                }
            });
        });
    if replace_clicked {
        save_active_script(app, true);
    } else if cancel_clicked {
        app.tiger_script.pending_overwrite = None;
    }
}

fn render_status_line(app: &mut SheetApp, ui: &mut egui::Ui, lang: Language, running: bool) {
    let Some(status) = app.tiger_script.status.clone() else {
        return;
    };
    let t = Tokens::get(ui.ctx());
    let has_undo = !running && app.tiger_script.deleted_backup.is_some();
    let mut undo_clicked = false;
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        let color = if status.is_error { t.danger } else { t.text_dim };
        let lbl = ui.add(egui::Label::new(egui::RichText::new(&status.text).small().color(color)).wrap());
        ui.ctx().accesskit_node_builder(lbl.id, |node| node.set_live(egui::accesskit::Live::Polite));
        if has_undo && ui.add(egui::Button::new(lang.tr("Restore deleted")).min_size(vec2(96.0, 24.0))).clicked() {
            undo_clicked = true;
        }
    });
    if undo_clicked {
        undo_deleted_script(app);
    }
}

struct ControlsState {
    running: bool,
    stopping: bool,
    focus_stop: bool,
    has_output: bool,
}

enum ControlAction {
    None,
    Run,
    Stop,
    Clear,
}

fn render_controls(ui: &mut egui::Ui, lang: Language, state: ControlsState, open: &mut bool) -> ControlAction {
    let t = Tokens::get(ui.ctx());
    let cmd_enter = !state.running && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::Enter));
    let mut action = if cmd_enter { ControlAction::Run } else { ControlAction::None };
    ui.allocate_ui_with_layout(vec2(ui.available_width(), 28.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
        if state.running {
            let stop_label = if state.stopping { lang.tr("Stopping…") } else { lang.tr("Stop") };
            let stop_btn = ui.add_enabled(
                !state.stopping,
                egui::Button::new(egui::RichText::new(stop_label).color(t.danger)).stroke(egui::Stroke::new(1.0, t.danger)).min_size(vec2(68.0, 0.0)),
            );
            if state.focus_stop {
                stop_btn.request_focus();
            }
            if stop_btn.clicked() {
                action = ControlAction::Stop;
            }
        } else {
            let run_btn = ui.add(egui::Button::new(egui::RichText::new(lang.tr("Run")).color(t.on_accent)).fill(t.accent).min_size(vec2(68.0, 0.0)));
            if run_btn.clicked() {
                action = ControlAction::Run;
            }
        }
        if ui.add_enabled(!state.running && state.has_output, egui::Button::new(lang.tr("Clear")).min_size(vec2(64.0, 0.0))).clicked() {
            action = ControlAction::Clear;
        }
        if ui.add_enabled(!state.running, egui::Button::new(lang.tr("Close")).min_size(vec2(64.0, 0.0))).clicked() {
            *open = false;
        }
        let hint = if state.running {
            lang.tr("Stop cancels without changing the workbook.")
        } else if ui.ctx().os() == egui::os::OperatingSystem::Mac {
            lang.tr("Cmd+Enter to run")
        } else {
            lang.tr("Ctrl+Enter to run")
        };
        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.label(egui::RichText::new(hint).small().color(t.text_dim));
        });
    });
    action
}

fn render_output(ui: &mut egui::Ui, lang: Language, running: bool, stopping: bool, last_run: Option<&TigerScriptRun>) {
    let t = Tokens::get(ui.ctx());
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(lang.tr("Output")).strong());
        if running {
            let status = if stopping { lang.tr("Stopping…") } else { lang.tr("Running…") };
            ui.label(egui::RichText::new(status).small().color(t.text_dim));
        } else if let Some(run) = last_run {
            let (status, color) = match run {
                TigerScriptRun::Ok { changed: true, .. } => (lang.tr("Completed — workbook changed"), t.text_dim),
                TigerScriptRun::Ok { changed: false, .. } => (lang.tr("Completed — workbook unchanged"), t.text_dim),
                TigerScriptRun::Stopped { .. } => (lang.tr("Stopped"), t.text_dim),
                TigerScriptRun::Err { .. } => (lang.tr("Failed — changes rolled back"), t.danger),
            };
            ui.label(egui::RichText::new(status).small().color(color));
        }
    });
    ui.add_space(4.0);
    egui::Frame::new().fill(t.input_bg).stroke(egui::Stroke::new(1.0, t.input_border)).corner_radius(4.0).inner_margin(6.0).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        egui::ScrollArea::vertical().id_salt("tiger-script-output").max_height(150.0).auto_shrink([false, true]).show(ui, |ui| {
            render_output_body(ui, lang, running, last_run);
        });
    });
}

fn render_output_body(ui: &mut egui::Ui, lang: Language, running: bool, last_run: Option<&TigerScriptRun>) {
    let t = Tokens::get(ui.ctx());
    let mono = code_editor::font();
    if running {
        ui.label(egui::RichText::new(lang.tr("Waiting for script to finish.")).color(t.text_dim));
        return;
    }
    match last_run {
        None => {
            ui.label(egui::RichText::new(lang.tr("Run the script to see output.")).color(t.text_dim));
        }
        Some(TigerScriptRun::Ok { output, return_value, .. }) => {
            if !output.is_empty() {
                ui.add(egui::Label::new(egui::RichText::new(output).font(mono.clone()).color(t.text)).wrap());
            }
            if let Some(val) = return_value {
                if !output.is_empty() {
                    ui.add_space(4.0);
                }
                ui.label(egui::RichText::new(lang.tr("Return value:")).small().color(t.text_dim));
                ui.add(egui::Label::new(egui::RichText::new(format_return_value(val)).font(mono).color(t.text)).wrap());
            }
            if output.is_empty() && return_value.is_none() {
                ui.label(egui::RichText::new(lang.tr("No output.")).color(t.text_dim));
            }
        }
        Some(TigerScriptRun::Stopped { output }) => {
            if !output.is_empty() {
                ui.label(egui::RichText::new(lang.tr("Output before stop:")).small().color(t.text_dim));
                ui.add(egui::Label::new(egui::RichText::new(output).font(mono).color(t.text)).wrap());
            } else {
                ui.label(egui::RichText::new(lang.tr("No output before stop.")).color(t.text_dim));
            }
        }
        Some(TigerScriptRun::Err { kind, origin, message, output }) => {
            let summary = format_failure_summary(kind, origin, message);
            ui.add(egui::Label::new(egui::RichText::new(summary).color(t.danger)).wrap());
            if !output.is_empty() {
                ui.add_space(6.0);
                ui.label(egui::RichText::new(lang.tr("Output before error:")).small().color(t.text_dim));
                ui.add(egui::Label::new(egui::RichText::new(output).font(mono).color(t.text)).wrap());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn failure_summary_includes_kind_origin_and_message() {
        assert_eq!(format_failure_summary("runtime error", "tiger-script.tg:3:1", "boom"), "[runtime error] tiger-script.tg:3:1: boom");
        assert_eq!(format_failure_summary("host error", "", "no workbook"), "[host error] no workbook");
        assert_eq!(format_failure_summary("", "tiger-script.tg:1:1", "bad token"), "tiger-script.tg:1:1: bad token");
        assert_eq!(format_failure_summary("", "", "failed"), "failed");
    }

    #[test]
    fn return_value_formats_primitives_and_objects() {
        assert_eq!(format_return_value(&json!(42)), "42");
        assert_eq!(format_return_value(&json!("ok")), "\"ok\"");
        let obj = format_return_value(&json!({"a": 1}));
        assert!(obj.contains("\"a\": 1"));
    }

    #[test]
    fn picker_labels_surface_automatic_triggers_and_scopes() {
        let manual = StoredTigerScriptSummary { name: "Plain".into(), v: 2, bytes: 1, lines: 1, trigger: TigerTrigger::Manual, scope: None };
        assert_eq!(picker_item_label(&manual), "Plain");

        let on_open = StoredTigerScriptSummary { name: "Boot".into(), v: 2, bytes: 1, lines: 1, trigger: TigerTrigger::Open, scope: None };
        assert_eq!(picker_item_label(&on_open), "Boot [On open]");

        let on_edit = StoredTigerScriptSummary {
            name: "Watch".into(),
            v: 2,
            bytes: 1,
            lines: 1,
            trigger: TigerTrigger::Edit,
            scope: Some(TigerTriggerScope { sheet: Some("Sales".into()), range: Some("B2:C5".into()) }),
        };
        assert_eq!(picker_item_label(&on_edit), "Watch [After edit: Sales!B2:C5]");
    }

    #[test]
    fn workbook_notice_reports_missing_protected_and_read_only_states() {
        let empty = gridcraft_engine::Session::new();
        let (msg, blocking) = workbook_notice(&empty, Language::En).expect("missing workbook notice");
        assert!(blocking);
        assert!(msg.contains("No active workbook"));

        let mut session = gridcraft_engine::Session::new();
        session.new_workbook();
        assert!(workbook_notice(&session, Language::En).is_none());

        session.execute("review.protectSheet", json!({})).expect("protect sheet");
        let (msg, blocking) = workbook_notice(&session, Language::En).expect("protected sheet notice");
        assert!(!blocking);
        assert!(msg.contains("protected"));

        session.execute("review.unprotectSheet", json!({})).expect("unprotect sheet");
        session.doc_mut().expect("active doc").read_only_source = Some("reserved.xlsx".into());
        let (msg, blocking) = workbook_notice(&session, Language::En).expect("read-only notice");
        assert!(!blocking);
        assert!(msg.contains("read-only"));
    }

    #[test]
    fn execute_active_script_handles_no_document_without_panicking() {
        let mut app = SheetApp::new(gridcraft_engine::Session::new(), Default::default());
        execute_active_script(&mut app);
        match app.tiger_script.last_run {
            Some(TigerScriptRun::Err { ref kind, ref message, .. }) => {
                assert_eq!(kind, "host error");
                assert!(message.contains("No active workbook"));
            }
            other => panic!("expected host error when no document is open, got {other:?}"),
        }
    }

    #[test]
    fn execute_active_script_runs_default_script_in_one_undo_step() {
        let mut session = gridcraft_engine::Session::new();
        session.new_workbook();
        let mut app = SheetApp::new(session, Default::default());
        execute_active_script(&mut app);
        let deadline_ms = crate::monotonic_ms() + 5_000.0;
        while app.tiger_script.is_running() {
            assert!(crate::monotonic_ms() < deadline_ms, "background Tiger script timed out");
            poll_active_script(&mut app, None);
            std::thread::yield_now();
        }
        match app.tiger_script.last_run {
            Some(TigerScriptRun::Ok { ref output, changed, return_value: None }) => {
                assert!(changed);
                assert!(output.contains("Wrote A1 and A2 on Sheet1: 42"), "unexpected output: {output:?}");
            }
            other => panic!("expected Ok outcome, got {other:?}"),
        }
        let history = app.session.execute_headless("history.list", json!({})).expect("history");
        assert_eq!(history["undo"], json!([UNDO_LABEL]));
    }

    #[test]
    fn sync_loads_stored_script_instead_of_starter_when_present() {
        let mut session = gridcraft_engine::Session::new();
        session.new_workbook();
        session
            .execute("tiger.saveScript", json!({"name": "SavedOne", "source": "print(\"saved\");", "trigger": "edit", "range": "A1:B2"}))
            .expect("save");
        let mut app = SheetApp::new(session, Default::default());

        let stored = sync_with_workbook(&mut app);
        assert_eq!(stored.len(), 1);
        assert_eq!(app.tiger_script.selected_script.as_deref(), Some("SavedOne"));
        assert_eq!(app.tiger_script.script_name, "SavedOne");
        assert_eq!(app.tiger_script.source, "print(\"saved\");");
        assert_eq!(app.tiger_script.trigger, TigerTrigger::Edit);
        assert_eq!(app.tiger_script.scope_range, "A1:B2");
    }

    #[test]
    fn cell_edit_burst_coalesces_to_final_edit_without_retriggering_on_undo() {
        let mut session = gridcraft_engine::Session::new();
        session.new_workbook();
        session
            .execute(
                "tiger.saveScript",
                json!({
                    "name": "EchoEdit",
                    "source": r#"import * as gc from "gridcraft"; const ev = gc.event(); gc.run("cell.set", {"cell": "D1", "input": ev["cell"]});"#,
                    "trigger": "edit",
                    "range": "A1:A10"
                }),
            )
            .expect("save hook");
        let mut app = SheetApp::new(session, Default::default());
        tick_events(&mut app, None);

        // Simulate a burst of edits before idle tick: A1, A2, A3 -> coalesces to A3.
        app.run("cell.set", json!({"cell": "A1", "input": "1"})).expect("set A1");
        app.run("cell.set", json!({"cell": "A2", "input": "2"})).expect("set A2");
        app.run("cell.set", json!({"cell": "A3", "input": "3"})).expect("set A3");

        tick_events(&mut app, None);
        let deadline_ms = crate::monotonic_ms() + 5_000.0;
        while app.tiger_script.is_running() {
            assert!(crate::monotonic_ms() < deadline_ms, "background event timed out");
            tick_events(&mut app, None);
            std::thread::yield_now();
        }
        assert_eq!(app.session.execute_headless("cell.get", json!({"cell": "D1"})).unwrap()["value"], json!("A3"));

        // Undoing the hook edit does NOT re-trigger the edit hook.
        app.run("edit.undo", json!({})).expect("undo hook");
        tick_events(&mut app, None);
        assert!(!app.tiger_script.is_running());
        assert_eq!(app.session.execute_headless("cell.get", json!({"cell": "D1"})).unwrap()["value"], json!(null));
    }
}
