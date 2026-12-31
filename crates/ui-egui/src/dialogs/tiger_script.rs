//! Tiger Script dialog (`tigerScript`): edit, save, load, delete, and run in-process Tiger
//! scripts against the active workbook through `gridcraft-script` and the `tiger.*` commands.

use std::time::Duration;

use egui::{Key, vec2};
use gridcraft_script::{BackgroundRun, ScriptOptions, StoredTigerScriptSummary, list_stored_scripts, load_stored_script, stored_script_filename};
use serde_json::{Value as Json, json};

use super::{Dialog, SheetApp};
use crate::code_editor::{self, FieldOptions, Lang};
use crate::i18n::Language;
use crate::theme::Tokens;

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

#[derive(Debug)]
struct ActiveTigerRun {
    run: BackgroundRun,
    script_name: Option<String>,
    focus_stop: bool,
}

/// Session-scoped Tiger script dialog state kept on [`SheetApp`].
#[derive(Debug)]
pub struct TigerScriptState {
    pub source: String,
    pub script_name: String,
    pub selected_script: Option<String>,
    pub last_run: Option<TigerScriptRun>,
    pub status: Option<TigerScriptStatus>,
    pub pending_overwrite: Option<String>,
    pub deleted_backup: Option<(String, String)>,
    pub loaded_doc: Option<u64>,
    pub initialized: bool,
    active_run: Option<ActiveTigerRun>,
}

impl Default for TigerScriptState {
    fn default() -> Self {
        Self {
            source: DEFAULT_SOURCE.to_string(),
            script_name: String::new(),
            selected_script: None,
            last_run: None,
            status: None,
            pending_overwrite: None,
            deleted_backup: None,
            loaded_doc: None,
            initialized: false,
            active_run: None,
        }
    }
}

impl TigerScriptState {
    /// Reports whether a Tiger script is currently executing on the background worker.
    pub fn is_running(&self) -> bool {
        self.active_run.is_some()
    }

    /// Reports whether cancellation has been requested for the active background run.
    pub fn is_stopping(&self) -> bool {
        self.active_run.as_ref().is_some_and(|active| active.run.is_cancelling())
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
                app.tiger_script.source = loaded.source;
                app.tiger_script.script_name = loaded.name.clone();
                app.tiger_script.selected_script = Some(loaded.name);
            }
        } else {
            app.tiger_script.selected_script = None;
            if switched_doc || app.tiger_script.source.is_empty() {
                app.tiger_script.source = DEFAULT_SOURCE.to_string();
                app.tiger_script.script_name.clear();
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
            app.tiger_script.source = loaded.source;
            app.tiger_script.script_name = loaded.name.clone();
            app.tiger_script.selected_script = Some(loaded.name.clone());
            app.tiger_script.pending_overwrite = None;
            app.tiger_script.status = Some(TigerScriptStatus::info(lang.tr_fill("Loaded script “{name}”", &[("name", &loaded.name)])));
        }
        Err(e) => {
            app.tiger_script.status = Some(TigerScriptStatus::error(crate::clean_error(&e)));
        }
    }
}

/// Saves the editor source into the active workbook using `tiger.saveScript`.
pub fn save_active_script(app: &mut SheetApp, replace: bool) -> bool {
    let lang = app.ui.language;
    let name = app.tiger_script.script_name.trim().to_string();
    if name.is_empty() {
        app.tiger_script.status = Some(TigerScriptStatus::error(lang.tr("Enter a script name before saving.")));
        return false;
    }
    let source = app.tiger_script.source.clone();
    match app.run("tiger.saveScript", json!({"name": name, "source": source, "replace": replace})) {
        Ok(val) => {
            let saved_name = val.get("name").and_then(Json::as_str).unwrap_or(&name).to_string();
            app.tiger_script.script_name = saved_name.clone();
            app.tiger_script.selected_script = Some(saved_name.clone());
            app.tiger_script.pending_overwrite = None;
            app.tiger_script.deleted_backup = None;
            let msg = lang.tr_fill("Saved script “{name}”", &[("name", &saved_name)]);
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
    let backup_source = load_stored_script(&mut app.session, name).ok().map(|s| s.source);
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
            app.tiger_script.deleted_backup = backup_source.map(|src| (deleted_name.clone(), src));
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
    let Some((name, source)) = app.tiger_script.deleted_backup.clone() else {
        return false;
    };
    let lang = app.ui.language;
    let top_is_delete = app.session.active().and_then(|d| d.undo.last()).is_some_and(|entry| entry.label == "Delete Tiger Script");
    let restored = if top_is_delete {
        app.run("edit.undo", json!({})).is_ok()
    } else {
        app.run("tiger.saveScript", json!({"name": name, "source": source, "replace": false})).is_ok()
    };
    if restored {
        app.tiger_script.deleted_backup = None;
        app.tiger_script.pending_overwrite = None;
        app.tiger_script.script_name = name.clone();
        app.tiger_script.selected_script = Some(name.clone());
        app.tiger_script.source = source;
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
            app.tiger_script.active_run = Some(ActiveTigerRun { run, script_name, focus_stop: true });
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

/// Requests cooperative cancellation of the currently running background Tiger script.
pub fn stop_active_script(app: &mut SheetApp) {
    let Some(active) = app.tiger_script.active_run.as_ref() else {
        return;
    };
    active.run.cancel();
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

/// Polls an active background Tiger script run without blocking the UI thread.
///
/// Returns `true` when a run completed or stopped on this poll.
pub fn poll_active_script(app: &mut SheetApp, ctx: Option<&egui::Context>) -> bool {
    let finished = match app.tiger_script.active_run.as_mut() {
        Some(active) => active.run.try_finish(),
        None => return false,
    };
    let Some(result) = finished else {
        if let Some(ctx) = ctx {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        return false;
    };
    let active = app.tiger_script.active_run.take();
    let script_name = active.and_then(|a| a.script_name);
    let cancelled = result.is_cancelled();
    let lang = app.ui.language;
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
    if let Some(ctx) = ctx {
        ctx.request_repaint();
    }
    true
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

    render_script_manager(app, ui, lang, &stored, running);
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
            let picker_text = match (&app.tiger_script.selected_script, stored.is_empty()) {
                (Some(name), _) => name.clone(),
                (None, true) => lang.tr("No saved scripts").to_string(),
                (None, false) => lang.tr("Unsaved script").to_string(),
            };
            let combo = egui::ComboBox::from_id_salt("tiger-script-picker").width(150.0).selected_text(picker_text).show_ui(ui, |ui| {
                let new_selected = app.tiger_script.selected_script.is_none();
                if ui.selectable_label(new_selected, lang.tr("New script")).clicked() {
                    new_clicked = true;
                }
                for item in stored {
                    let selected = app.tiger_script.selected_script.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(&item.name));
                    if ui.selectable_label(selected, &item.name).clicked() {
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
                    .desired_width(150.0)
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
        session.execute("tiger.saveScript", json!({"name": "SavedOne", "source": "print(\"saved\");"})).expect("save");
        let mut app = SheetApp::new(session, Default::default());

        let stored = sync_with_workbook(&mut app);
        assert_eq!(stored.len(), 1);
        assert_eq!(app.tiger_script.selected_script.as_deref(), Some("SavedOne"));
        assert_eq!(app.tiger_script.script_name, "SavedOne");
        assert_eq!(app.tiger_script.source, "print(\"saved\");");
    }
}
