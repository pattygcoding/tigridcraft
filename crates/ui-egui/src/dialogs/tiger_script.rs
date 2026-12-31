//! Tiger Script dialog (`tigerScript`): edit and run in-process Tiger scripts against the active
//! workbook through `gridcraft-script`.

use egui::{Key, vec2};
use gridcraft_script::{ScriptOptions, run_script};
use serde_json::Value as Json;

use super::{Dialog, SheetApp};
use crate::code_editor::{self, FieldOptions, Lang};
use crate::i18n::Language;
use crate::theme::Tokens;

/// Virtual filename passed to `gridcraft_script::run_script` for diagnostics.
pub const SCRIPT_FILENAME: &str = "tiger-script.tg";

/// Undo history label recorded for edits performed by the dialog.
pub const UNDO_LABEL: &str = "Run Tiger Script";

/// Default sample script shown when the dialog is first opened in a session.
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

/// Session-scoped Tiger script dialog state kept on [`SheetApp`].
#[derive(Clone, Debug)]
pub struct TigerScriptState {
    pub source: String,
    pub last_run: Option<TigerScriptRun>,
}

impl Default for TigerScriptState {
    fn default() -> Self {
        Self { source: DEFAULT_SOURCE.to_string(), last_run: None }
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

/// Runs the script currently stored in `app.tiger_script.source` against `app.session`.
pub fn execute_active_script(app: &mut SheetApp) {
    let lang = app.ui.language;
    if app.session.active().is_none() {
        app.tiger_script.last_run = Some(TigerScriptRun::Err {
            kind: "host error".to_string(),
            origin: String::new(),
            message: lang.tr("No active workbook is open.").to_string(),
            output: String::new(),
        });
        return;
    }
    let options = ScriptOptions::default().with_undo_label(UNDO_LABEL);
    let source = app.tiger_script.source.clone();
    let result = run_script(&mut app.session, &source, SCRIPT_FILENAME, &options);
    app.after_engine();
    app.tiger_script.last_run = Some(match result {
        Ok(outcome) => TigerScriptRun::Ok { output: outcome.output, return_value: outcome.return_value, changed: outcome.changed },
        Err(failure) => TigerScriptRun::Err { kind: failure.kind, origin: failure.origin, message: failure.message, output: failure.output },
    });
}

/// Renders the `tigerScript` dialog body.
pub(super) fn tiger_script(app: &mut SheetApp, ui: &mut egui::Ui, d: &mut Dialog, open: &mut bool) {
    let lang = app.ui.language;
    let t = Tokens::get(ui.ctx());

    if let Some((notice, blocking)) = workbook_notice(&app.session, lang) {
        let color = if blocking { t.danger } else { t.text_dim };
        ui.add(egui::Label::new(egui::RichText::new(notice).color(color)).wrap());
        ui.add_space(4.0);
    }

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
}
