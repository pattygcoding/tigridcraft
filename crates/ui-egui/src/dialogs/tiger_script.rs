//! Tiger Script dialog (`tigerScript`): edit, save, load, delete, and run in-process Tiger
//! scripts against the active workbook through `gridcraft-script` and the `tiger.*` commands.

use egui::{Key, vec2};
use gridcraft_script::{ScriptOptions, StoredTigerScriptSummary, list_stored_scripts, load_stored_script, run_script, stored_script_filename};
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

/// Session-scoped Tiger script dialog state kept on [`SheetApp`].
#[derive(Clone, Debug)]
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
        }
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

/// Runs the script currently stored in `app.tiger_script.source` against `app.session`.
pub fn execute_active_script(app: &mut SheetApp) {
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
    let filename = app.tiger_script.selected_script.as_deref().map(stored_script_filename).unwrap_or_else(|| SCRIPT_FILENAME.to_string());
    let result = run_script(&mut app.session, &source, &filename, &options);
    app.after_engine();
    match result {
        Ok(outcome) => {
            let status_text = match (&app.tiger_script.selected_script, outcome.changed) {
                (Some(name), true) => lang.tr_fill("Ran “{name}” — workbook changed", &[("name", name)]),
                (Some(name), false) => lang.tr_fill("Ran “{name}” — workbook unchanged", &[("name", name)]),
                (None, true) => lang.tr("Ran script — workbook changed").to_string(),
                (None, false) => lang.tr("Ran script — workbook unchanged").to_string(),
            };
            app.tiger_script.status = Some(TigerScriptStatus::info(status_text));
            app.tiger_script.last_run =
                Some(TigerScriptRun::Ok { output: outcome.output, return_value: outcome.return_value, changed: outcome.changed });
        }
        Err(failure) => {
            app.tiger_script.status = Some(TigerScriptStatus::error(lang.tr("Script failed — changes rolled back")));
            app.tiger_script.last_run =
                Some(TigerScriptRun::Err { kind: failure.kind, origin: failure.origin, message: failure.message, output: failure.output });
        }
    }
}

/// Renders the `tigerScript` dialog body.
pub(super) fn tiger_script(app: &mut SheetApp, ui: &mut egui::Ui, d: &mut Dialog, open: &mut bool) {
    let lang = app.ui.language;
    let t = Tokens::get(ui.ctx());
    let stored = sync_with_workbook(app);

    if let Some((notice, blocking)) = workbook_notice(&app.session, lang) {
        let color = if blocking { t.danger } else { t.text_dim };
        ui.add(egui::Label::new(egui::RichText::new(notice).color(color)).wrap());
        ui.add_space(4.0);
    }

    render_script_manager(app, ui, lang, &stored);
    render_overwrite_confirm(app, ui, lang);
    render_status_line(app, ui, lang);

    ui.add_space(4.0);
    ui.label(lang.tr("Script:"));
    let edit_id = ui.scope_id().with("tiger-script-source");
    let row_h = ui.ctx().fonts_mut(|f| f.row_height(&code_editor::font()));
    let mut editor_resp = None;
    egui::Frame::new().fill(t.input_bg).stroke(egui::Stroke::new(1.0, t.input_border)).corner_radius(4.0).inner_margin(4.0).show(ui, |ui| {
        let options = FieldOptions { max_height: row_h * 12.0, name: lang.tr("Tiger script source"), ..FieldOptions::new(Lang::Tiger) };
        editor_resp = Some(code_editor::code_field(ui, edit_id, &mut app.tiger_script.source, &options).response);
    });
    if let Some(resp) = editor_resp
        && !d.focus_initialized
    {
        resp.request_focus();
        d.focus_initialized = true;
    }

    ui.add_space(8.0);
    let run_requested = render_controls(ui, lang, app.tiger_script.last_run.is_some(), open, &mut app.tiger_script.last_run);
    if run_requested {
        execute_active_script(app);
    }

    ui.add_space(6.0);
    ui.separator();
    ui.add_space(4.0);
    render_output(ui, lang, app.tiger_script.last_run.as_ref());
}

fn render_script_manager(app: &mut SheetApp, ui: &mut egui::Ui, lang: Language, stored: &[StoredTigerScriptSummary]) {
    let mut load_name: Option<String> = None;
    let mut new_clicked = false;
    let mut save_clicked = false;
    let mut delete_name: Option<String> = None;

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
        combo_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, true, lang.tr("Saved scripts")));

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

fn render_status_line(app: &mut SheetApp, ui: &mut egui::Ui, lang: Language) {
    let Some(status) = app.tiger_script.status.clone() else {
        return;
    };
    let t = Tokens::get(ui.ctx());
    let has_undo = app.tiger_script.deleted_backup.is_some();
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

fn render_controls(ui: &mut egui::Ui, lang: Language, has_output: bool, open: &mut bool, last_run: &mut Option<TigerScriptRun>) -> bool {
    let t = Tokens::get(ui.ctx());
    let cmd_enter = ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::Enter));
    let mut run_clicked = false;
    ui.allocate_ui_with_layout(vec2(ui.available_width(), 28.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let run_btn = ui.add(egui::Button::new(egui::RichText::new(lang.tr("Run")).color(t.on_accent)).fill(t.accent).min_size(vec2(68.0, 0.0)));
        if run_btn.clicked() {
            run_clicked = true;
        }
        if ui.add_enabled(has_output, egui::Button::new(lang.tr("Clear")).min_size(vec2(64.0, 0.0))).clicked() {
            *last_run = None;
        }
        if ui.add(egui::Button::new(lang.tr("Close")).min_size(vec2(64.0, 0.0))).clicked() {
            *open = false;
        }
        let hint = if ui.ctx().os() == egui::os::OperatingSystem::Mac { lang.tr("Cmd+Enter to run") } else { lang.tr("Ctrl+Enter to run") };
        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.label(egui::RichText::new(hint).small().color(t.text_dim));
        });
    });
    run_clicked || cmd_enter
}

fn render_output(ui: &mut egui::Ui, lang: Language, last_run: Option<&TigerScriptRun>) {
    let t = Tokens::get(ui.ctx());
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(lang.tr("Output")).strong());
        if let Some(run) = last_run {
            let (status, color) = match run {
                TigerScriptRun::Ok { changed: true, .. } => (lang.tr("Completed — workbook changed"), t.text_dim),
                TigerScriptRun::Ok { changed: false, .. } => (lang.tr("Completed — workbook unchanged"), t.text_dim),
                TigerScriptRun::Err { .. } => (lang.tr("Failed — changes rolled back"), t.danger),
            };
            ui.label(egui::RichText::new(status).small().color(color));
        }
    });
    ui.add_space(4.0);
    egui::Frame::new().fill(t.input_bg).stroke(egui::Stroke::new(1.0, t.input_border)).corner_radius(4.0).inner_margin(6.0).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        egui::ScrollArea::vertical().id_salt("tiger-script-output").max_height(150.0).auto_shrink([false, true]).show(ui, |ui| {
            render_output_body(ui, lang, last_run);
        });
    });
}

fn render_output_body(ui: &mut egui::Ui, lang: Language, last_run: Option<&TigerScriptRun>) {
    let t = Tokens::get(ui.ctx());
    let mono = code_editor::font();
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
