//! Tiger ribbon tab and `tigerScript` popup dialog end-to-end tests through headless egui.

use egui::{Key, vec2};
use egui_kittest::kittest::Queryable as _;
use gridcraft_engine::{Session, Trust, io};
use gridcraft_script::{list_stored_scripts, load_stored_script, save_stored_script};
use gridcraft_ui_egui::SheetApp;
use gridcraft_ui_egui::dialogs::tiger_script::{DEFAULT_SOURCE, UNDO_LABEL, load_script_into_editor};
use gridcraft_ui_egui::ribbon::{RibbonOverflow, TABS};
use serde_json::json;

type Harness = egui_kittest::Harness<'static, SheetApp>;

fn app_at(width: f32, session: Session, tab: &str) -> Harness {
    let mut app = crate::common::app(session);
    app.ui.ribbon_tab = tab.into();
    let mut h = crate::common::builder().with_size(vec2(width, 750.0)).build_ui_state(
        |ui, app: &mut SheetApp| {
            app.logic(ui.ctx());
            app.ui(ui);
        },
        app,
    );
    h.run_steps(4);
    h
}

fn cell_value(h: &mut Harness, cell: &str) -> serde_json::Value {
    h.state_mut().session.execute_headless("cell.get", json!({"cell": cell})).expect("read cell")["value"].clone()
}

#[test]
fn tiger_tab_is_in_tabs_and_renders_without_overflow() {
    let automate_idx = TABS.iter().position(|t| *t == "Automate").expect("Automate tab present");
    let tiger_idx = TABS.iter().position(|t| *t == "Tiger").expect("Tiger tab present");
    assert_eq!(tiger_idx, automate_idx + 1, "Tiger tab sits right after Automate");

    for width in [1440.0, 1200.0, 700.0] {
        let mut h = app_at(width, crate::support::blank_session(), "Tiger");
        let o = RibbonOverflow::get(&h.ctx);
        assert!(o.visible_height > 0.0, "width {width}: ribbon card laid out");
        assert!(o.content_height <= o.visible_height + 0.5, "width {width}: fits card height");
        assert!(!o.overflows(), "width {width}: Tiger tab does not overflow horizontally");
        h.check_accessibility();

        h.state_mut().ui.dark = true;
        h.run_steps(3);
        h.check_accessibility();
    }
}

#[test]
fn ribbon_button_opens_tiger_script_dialog_and_preserves_source_across_close() {
    let mut h = app_at(1200.0, crate::support::blank_session(), "Tiger");
    h.get_by_label("Run Script").click();
    h.run_steps(4);

    let dialog = h.state().dialog.as_ref().expect("tigerScript dialog opened");
    assert_eq!(dialog.name(), "tigerScript");
    assert_eq!(dialog.title, "Tiger Script");
    h.check_accessibility();

    let custom_source = "print(\"persisted\");\n";
    h.state_mut().tiger_script.source = custom_source.into();
    h.run_steps(2);

    h.get_by_label("Close").click();
    h.run_steps(4);
    assert!(h.state().dialog.is_none(), "Close button closes the dialog");

    h.get_by_label("Run Script").click();
    h.run_steps(4);
    assert_eq!(h.state().dialog.as_ref().map(|d| d.name()), Some("tigerScript"));
    assert_eq!(h.state().tiger_script.source, custom_source, "edited source is preserved in the session");

    h.key_press(Key::Escape);
    h.run_steps(4);
    assert!(h.state().dialog.is_none(), "Escape closes the dialog");
}

#[test]
fn running_script_from_dialog_writes_cells_and_shows_output() {
    let mut h = app_at(1200.0, crate::support::blank_session(), "Tiger");
    h.get_by_label("Run Script").click();
    h.run_steps(4);

    h.get_by_label("Run").click();
    h.run_steps(4);

    assert_eq!(cell_value(&mut h, "A1"), json!("Hello from Tiger"));
    assert_eq!(cell_value(&mut h, "A2"), json!(42.0));
    assert!(h.query_by_label_contains("Wrote A1 and A2 on Sheet1: 42").is_some(), "captured print output is shown");
    assert!(h.query_by_label_contains("Completed — workbook changed").is_some(), "changed state is shown");

    let history = h.state_mut().session.execute_headless("history.list", json!({})).expect("history");
    assert_eq!(history["undo"], json!([UNDO_LABEL]));

    h.state_mut().run("edit.undo", json!({})).expect("undo script run");
    assert_eq!(cell_value(&mut h, "A1"), json!(null));
    assert_eq!(cell_value(&mut h, "A2"), json!(null));

    h.get_by_label("Clear").click();
    h.run_steps(3);
    assert!(h.query_by_label_contains("Run the script to see output.").is_some(), "Clear resets the output pane");
}

#[test]
fn failing_script_rolls_back_workbook_and_surfaces_error() {
    let mut session = crate::support::blank_session();
    session.execute("cell.set", json!({"cell": "A1", "input": "keep"})).expect("seed A1");
    let mut h = app_at(1200.0, session, "Tiger");

    h.get_by_label("Run Script").click();
    h.run_steps(4);

    h.state_mut().tiger_script.source = r#"import * as gridcraft from "gridcraft";
gridcraft.run("cell.set", {"cell": "A1", "input": "should rollback"});
print("partial stdout trace");
gridcraft.run("no.such.command");
"#
    .into();
    h.run_steps(2);

    h.get_by_label("Run").click();
    h.run_steps(4);

    assert_eq!(cell_value(&mut h, "A1"), json!("keep"), "failed script rolls back workbook edits");
    assert!(h.query_by_label_contains("Failed — changes rolled back").is_some(), "failure status is shown");
    assert!(h.query_by_label_contains("tiger-script.tg").is_some(), "failure origin is shown");
    assert!(h.query_by_label_contains("unknown command").is_some(), "failure message is shown");
    assert!(h.query_by_label_contains("partial stdout trace").is_some(), "captured output prior to failure is preserved");
}

#[test]
fn protected_sheet_reports_notice_and_rolls_back_blocked_edits() {
    let mut session = crate::support::blank_session();
    session.execute("review.protectSheet", json!({})).expect("protect sheet");
    let mut h = app_at(1200.0, session, "Tiger");

    h.get_by_label("Run Script").click();
    h.run_steps(4);

    assert!(h.query_by_label_contains("active sheet is protected").is_some(), "protection notice is shown");

    h.get_by_label("Run").click();
    h.run_steps(4);

    assert_eq!(cell_value(&mut h, "A1"), json!(null), "blocked write leaves cell unchanged");
    assert!(h.query_by_label_contains("Failed — changes rolled back").is_some(), "protection failure is surfaced");
}

#[test]
fn dialog_saves_loads_overwrites_deletes_and_undoes_scripts_across_xlsx_round_trip() {
    let mut h = app_at(1200.0, crate::support::blank_session(), "Tiger");
    h.get_by_label("Run Script").click();
    h.run_steps(4);
    h.check_accessibility();

    // Blank workbook with no stored scripts starts with the starter script.
    assert_eq!(h.state().tiger_script.source, DEFAULT_SOURCE);

    // Save first script through the dialog.
    let alpha_src = "import * as gc from \"gridcraft\";\ngc.run(\"cell.set\", {\"cell\": \"A1\", \"input\": \"alpha\"});\n";
    h.state_mut().tiger_script.script_name = "Alpha".into();
    h.state_mut().tiger_script.source = alpha_src.into();
    h.run_steps(2);
    h.get_by_label("Save").click();
    h.run_steps(4);

    assert!(h.query_by_label_contains("Saved script “Alpha”").is_some(), "save status shown");
    assert_eq!(h.state().tiger_script.selected_script.as_deref(), Some("Alpha"));

    // Save a second script under a new name.
    let beta_src = "print(\"beta\");\n";
    h.state_mut().tiger_script.selected_script = None;
    h.state_mut().tiger_script.script_name = "Beta".into();
    h.state_mut().tiger_script.source = beta_src.into();
    h.run_steps(2);
    h.get_by_label("Save").click();
    h.run_steps(4);

    assert!(h.query_by_label_contains("Saved script “Beta”").is_some(), "second save status shown");

    // Trying to save over Alpha while Beta is selected triggers inline overwrite confirmation.
    let updated_alpha = "print(\"alpha v2\");\n";
    h.state_mut().tiger_script.script_name = "Alpha".into();
    h.state_mut().tiger_script.source = updated_alpha.into();
    h.run_steps(2);
    h.get_by_label("Save").click();
    h.run_steps(4);

    assert!(h.query_by_label_contains("already exists. Replace it?").is_some(), "overwrite confirm shown");
    h.get_by_label("Replace").click();
    h.run_steps(4);

    assert!(h.query_by_label_contains("Saved script “Alpha”").is_some(), "replace succeeded");
    assert_eq!(load_stored_script(&mut h.state_mut().session, "Alpha").unwrap().source, updated_alpha);

    // Load Beta back into the editor and verify source switches.
    load_script_into_editor(h.state_mut(), "Beta");
    h.run_steps(3);
    assert_eq!(h.state().tiger_script.source, beta_src);
    assert!(h.query_by_label_contains("Loaded script “Beta”").is_some(), "load status shown");

    // Delete Beta and restore it via the inline Undo action.
    h.get_by_label("Delete").click();
    h.run_steps(4);
    assert!(h.query_by_label_contains("Deleted script “Beta”").is_some(), "delete status shown");
    assert_eq!(list_stored_scripts(&mut h.state_mut().session).unwrap().len(), 1);

    h.get_by_label("Restore deleted").click();
    h.run_steps(4);
    assert!(h.query_by_label_contains("Restored script “Beta”").is_some(), "undo restore status shown");
    assert_eq!(list_stored_scripts(&mut h.state_mut().session).unwrap().len(), 2);

    // Dark theme accessibility check with manager row & status visible.
    h.state_mut().ui.dark = true;
    h.run_steps(3);
    h.check_accessibility();

    // Save workbook to .xlsx, reopen in a fresh app, and verify the dialog loads the stored script instead of starter.
    let bytes = io::save_bytes(&h.state().session.doc().unwrap().wb, "scripts.xlsx").expect("save xlsx");
    let (reopened_wb, warnings) = io::open_bytes("scripts.xlsx", &bytes).expect("open xlsx");
    assert!(warnings.is_empty(), "{warnings:?}");

    let mut reopened_session = Session::new();
    reopened_session.add_document(gridcraft_engine::DocState::from_saved(reopened_wb, None, "scripts.xlsx".into(), Trust::FromFile));
    let mut h2 = app_at(1200.0, reopened_session, "Tiger");
    h2.get_by_label("Run Script").click();
    h2.run_steps(4);

    assert_eq!(h2.state().tiger_script.selected_script.as_deref(), Some("Alpha"));
    assert_eq!(h2.state().tiger_script.source, updated_alpha, "reopened workbook loads stored script, not starter");
    assert_ne!(h2.state().tiger_script.source, DEFAULT_SOURCE);
    h2.check_accessibility();
}

#[test]
fn starter_script_is_not_shown_when_workbook_already_has_stored_scripts() {
    let mut session = crate::support::blank_session();
    save_stored_script(&mut session, "Existing", "print(\"from file\");\n", false).expect("seed script");
    let mut h = app_at(1200.0, session, "Tiger");
    h.get_by_label("Run Script").click();
    h.run_steps(4);

    assert_eq!(h.state().tiger_script.selected_script.as_deref(), Some("Existing"));
    assert_eq!(h.state().tiger_script.source, "print(\"from file\");\n");
}
