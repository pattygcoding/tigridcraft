//! Tiger ribbon tab and `tigerScript` popup dialog end-to-end tests through headless egui.

use std::time::Duration;

use egui::{Key, vec2};
use egui_kittest::kittest::{NodeT as _, Queryable as _};
use gridcraft_engine::{Session, Trust, io};
use gridcraft_script::{
    TigerTrigger, TigerTriggerScope, list_stored_scripts, load_stored_script, save_stored_script, save_stored_script_with_trigger,
};
use gridcraft_ui_egui::dialogs::tiger_script::{DEFAULT_SOURCE, UNDO_LABEL, load_script_into_editor};
use gridcraft_ui_egui::ribbon::{RibbonOverflow, TABS};
use gridcraft_ui_egui::{SheetApp, monotonic_ms};
use serde_json::json;

type Harness = egui_kittest::Harness<'static, SheetApp>;

fn wait_until_script_idle(h: &mut Harness) {
    let deadline_ms = monotonic_ms() + 10_000.0;
    while h.state().tiger_script.is_running() {
        assert!(monotonic_ms() < deadline_ms, "background Tiger script did not finish in time");
        h.run_steps(1);
        std::thread::sleep(Duration::from_millis(2));
    }
    h.run_steps(3);
}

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
    h.run_steps(2);
    wait_until_script_idle(&mut h);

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
    assert!(h.query_by_label_contains("Run a script to see output.").is_some(), "Clear resets the output pane");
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
    h.run_steps(2);
    wait_until_script_idle(&mut h);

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
    h.run_steps(2);
    wait_until_script_idle(&mut h);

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

#[test]
fn stopping_long_running_script_cancels_promptly_and_leaves_workbook_unchanged() {
    let mut session = crate::support::blank_session();
    session.execute("cell.set", json!({"cell": "A1", "input": "keep"})).expect("seed A1");
    let undo_before = session.execute_headless("history.list", json!({})).expect("history")["undo"].clone();

    let mut h = app_at(1200.0, session, "Tiger");
    h.get_by_label("Run Script").click();
    h.run_steps(4);

    // A looping script touching cells runs for seconds if left alone (well below the 1M-step cap)
    // so it stays in the running state until Stop is clicked.
    let long_source = r#"import * as gridcraft from "gridcraft";

print("loop started");
var i = 0;
while (i < 50000) {
    gridcraft.run("cell.set", {"cell": "A1", "input": str(i)});
    i += 1;
}
"#;
    h.state_mut().tiger_script.source = long_source.into();
    h.run_steps(2);

    h.get_by_label("Run").click();
    h.run_steps(2);

    assert!(h.state().tiger_script.is_running(), "dialog entered running state");
    assert!(h.query_by_label("Stop").is_some(), "Stop button is shown while running");
    assert!(h.query_by_label("Run").is_none(), "Run button is hidden while running");
    assert!(h.query_by_label_contains("Running script…").is_some(), "running status is shown");
    assert_eq!(cell_value(&mut h, "A1"), json!("keep"), "live workbook stays untouched while worker runs");
    h.check_accessibility();

    // Save, Delete, Close, and the editor are disabled while running; typing or pressing Escape
    // does not mutate the script or close the dialog.
    let source_snapshot = h.state().tiger_script.source.clone();
    assert!(h.get_by_label("Save").accesskit_node().is_disabled(), "Save is disabled while running");
    assert!(h.get_by_label("Delete").accesskit_node().is_disabled(), "Delete is disabled while running");
    assert!(h.get_by_label("Close").accesskit_node().is_disabled(), "Close is disabled while running");
    h.key_press(Key::A);
    h.run_steps(2);
    assert!(h.state().dialog.is_some(), "dialog stays open mid-run");
    assert_eq!(h.state().tiger_script.source, source_snapshot, "editor source is unchanged while running");

    // Pressing Escape while running does not close the dialog or orphan the worker.
    h.key_press(Key::Escape);
    h.run_steps(2);
    assert!(h.state().dialog.is_some(), "Escape does not close dialog mid-run");
    assert!(h.state().tiger_script.is_running(), "worker is still active until Stop is clicked");
    assert!(h.query_by_label_contains("click Stop to cancel").is_some(), "blocked-close guidance is shown");

    // Clicking Stop cancels the worker promptly without mutating the workbook.
    h.get_by_label("Stop").click();
    h.run_steps(1);
    wait_until_script_idle(&mut h);

    assert!(!h.state().tiger_script.is_running(), "script stopped cleanly");
    assert!(h.query_by_label("Run").is_some(), "Run button returns after stop");
    assert!(h.query_by_label("Stop").is_none(), "Stop button disappears after stop");
    assert_eq!(cell_value(&mut h, "A1"), json!("keep"), "cancelled run leaves workbook unchanged");
    assert_eq!(
        h.state_mut().session.execute_headless("history.list", json!({})).expect("history")["undo"],
        undo_before,
        "cancelled run adds no undo entry"
    );
    assert!(h.query_by_label_contains("Stopped — no changes applied").is_some(), "stopped status is shown");
    assert!(h.query_by_label_contains("loop started").is_some(), "captured output before stop is preserved");
    h.check_accessibility();

    // Once stopped, dark theme accessibility still passes and Escape closes the dialog.
    h.state_mut().ui.dark = true;
    h.run_steps(3);
    h.check_accessibility();

    h.key_press(Key::Escape);
    h.run_steps(4);
    assert!(h.state().dialog.is_none(), "Escape closes dialog once script is idle");
}

#[test]
fn completed_background_run_lands_as_one_undo_step_and_restores_dialog_controls() {
    let mut session = crate::support::blank_session();
    let doc1_uid = session.doc().unwrap().uid;
    session.execute("cell.set", json!({"cell": "A1", "input": "keep-seed"})).expect("seed doc1");
    session.new_workbook();
    let doc2_uid = session.doc().unwrap().uid;
    session.execute("cell.set", json!({"cell": "C3", "input": "doc2-cell"})).expect("seed doc2");
    let doc1_idx = session.document_index(doc1_uid).expect("doc1 index");
    session.set_active(doc1_idx);

    let mut h = app_at(1200.0, session, "Tiger");
    h.get_by_label("Run Script").click();
    h.run_steps(4);

    h.state_mut().tiger_script.source = r#"import * as gridcraft from "gridcraft";

gridcraft.run("cell.set", {"cell": "A2", "input": "15"});
gridcraft.run("cell.set", {"cell": "A3", "input": "=A2*2"});
gridcraft.run("home.bold", {"range": "A2:A3"});
print("result=" + str(gridcraft.get_cell("A3")));
"#
    .into();
    h.run_steps(2);

    h.get_by_label("Run").click();
    h.run_steps(2);
    wait_until_script_idle(&mut h);

    assert_eq!(cell_value(&mut h, "A1"), json!("keep-seed"));
    assert_eq!(cell_value(&mut h, "A2"), json!(15.0));
    assert_eq!(cell_value(&mut h, "A3"), json!(30.0));
    assert!(h.query_by_label_contains("result=30").is_some(), "output shown after background completion");
    assert!(h.query_by_label_contains("Completed — workbook changed").is_some(), "completed status shown");

    let history = h.state_mut().session.execute_headless("history.list", json!({})).expect("history");
    let undo_entries = history["undo"].as_array().expect("undo array");
    assert_eq!(undo_entries.len(), 2, "single Tiger Script undo step + seed edit: {undo_entries:?}");
    assert_eq!(undo_entries[0], json!(UNDO_LABEL));

    // Undoing once reverts the entire background run while preserving the earlier edit.
    h.state_mut().run("edit.undo", json!({})).expect("undo background run");
    assert_eq!(cell_value(&mut h, "A1"), json!("keep-seed"));
    assert_eq!(cell_value(&mut h, "A2"), json!(null));
    assert_eq!(cell_value(&mut h, "A3"), json!(null));

    // Other open document stayed intact.
    let doc2_idx = h.state().session.document_index(doc2_uid).expect("doc2 still open");
    h.state_mut().session.set_active(doc2_idx);
    assert_eq!(cell_value(&mut h, "C3"), json!("doc2-cell"));

    // Dialog controls are interactive again and Close works.
    h.get_by_label("Close").click();
    h.run_steps(4);
    assert!(h.state().dialog.is_none(), "Close button closes dialog after completion");
}

#[test]
fn dialog_runs_on_picker_and_scope_fields_save_load_and_round_trip() {
    let mut h = app_at(1200.0, crate::support::blank_session(), "Tiger");
    h.get_by_label("Run Script").click();
    h.run_steps(4);

    // Initially Manual: Sheet/Range scope fields are hidden.
    assert_eq!(h.state().tiger_script.trigger, TigerTrigger::Manual);
    assert!(h.query_by_label("Runs on").is_some(), "Runs on picker is present");
    assert!(h.query_by_label("Sheet:").is_none(), "Sheet scope hidden for Manual trigger");
    assert!(h.query_by_label("Range:").is_none(), "Range scope hidden for Manual trigger");

    // Save a new script with After cell edit trigger + sheet and range scope.
    let hook_src = r#"import * as gc from "gridcraft";
const ev = gc.event();
gc.run("cell.set", {"cell": "D1", "input": "edited:" + ev["cell"]});
"#;
    h.state_mut().tiger_script.script_name = "WatchSales".into();
    h.state_mut().tiger_script.source = hook_src.into();
    h.state_mut().tiger_script.trigger = TigerTrigger::Edit;
    h.state_mut().tiger_script.scope_sheet = "Sheet1".into();
    h.state_mut().tiger_script.scope_range = "b2:c5".into();
    h.run_steps(3);

    // With After cell edit chosen, Sheet and Range scope fields are rendered and accessible.
    assert!(h.query_by_label("Sheet:").is_some(), "Sheet scope shown for After cell edit");
    assert!(h.query_by_label("Range:").is_some(), "Range scope shown for After cell edit");
    h.check_accessibility();

    h.get_by_label("Save").click();
    h.run_steps(4);
    assert!(h.query_by_label_contains("Saved script “WatchSales” (edit (Sheet1!B2:C5))").is_some(), "status reflects trigger and canonical scope");
    assert_eq!(h.state().tiger_script.scope_range, "B2:C5", "range normalized on save");

    let saved = load_stored_script(&mut h.state_mut().session, "WatchSales").expect("load saved");
    assert_eq!(saved.trigger, TigerTrigger::Edit);
    assert_eq!(saved.scope, Some(TigerTriggerScope { sheet: Some("Sheet1".into()), range: Some("B2:C5".into()) }));

    // Changing the trigger on an existing script via the Runs on combo box saves it immediately.
    h.get_by_label("Runs on").click();
    h.run_steps(3);
    h.get_by_label("Workbook open").click();
    h.run_steps(4);
    assert_eq!(h.state().tiger_script.trigger, TigerTrigger::Open);
    assert!(h.state().tiger_script.scope_sheet.is_empty());
    assert!(h.state().tiger_script.scope_range.is_empty());
    let updated = load_stored_script(&mut h.state_mut().session, "WatchSales").expect("load updated");
    assert_eq!(updated.trigger, TigerTrigger::Open);
    assert_eq!(updated.scope, None);

    // Switch back to After cell edit with scope, save, round-trip through .xlsx, and reload in a fresh harness.
    h.state_mut().tiger_script.trigger = TigerTrigger::Edit;
    h.state_mut().tiger_script.scope_sheet = "Sheet1".into();
    h.state_mut().tiger_script.scope_range = "A1:B4".into();
    h.run_steps(2);
    h.get_by_label("Save").click();
    h.run_steps(4);

    // Dark theme accessibility check with scope controls visible.
    h.state_mut().ui.dark = true;
    h.run_steps(3);
    h.check_accessibility();

    let bytes = io::save_bytes(&h.state().session.doc().unwrap().wb, "triggers.xlsx").expect("save xlsx");
    let (reopened_wb, warnings) = io::open_bytes("triggers.xlsx", &bytes).expect("open xlsx");
    assert!(warnings.is_empty(), "{warnings:?}");

    let mut reopened_session = Session::new();
    reopened_session.add_document(gridcraft_engine::DocState::from_saved(reopened_wb, None, "triggers.xlsx".into(), Trust::FromFile));
    let mut h2 = app_at(1200.0, reopened_session, "Tiger");
    h2.get_by_label("Run Script").click();
    h2.run_steps(4);

    assert_eq!(h2.state().tiger_script.selected_script.as_deref(), Some("WatchSales"));
    assert_eq!(h2.state().tiger_script.trigger, TigerTrigger::Edit);
    assert_eq!(h2.state().tiger_script.scope_sheet, "Sheet1");
    assert_eq!(h2.state().tiger_script.scope_range, "A1:B4");
    h2.check_accessibility();
}

/// Scripted harness flow covering: untrusted workbook trust gate (`Run` / `Don't run`), status bar
/// disabled indicator, on-open execution once allowed, and after-cell-edit trigger execution via
/// `SheetApp::run("cell.set", ...)` (model-level edit command through the harness).
#[test]
fn untrusted_workbook_gates_open_and_edit_hooks_until_user_clicks_run() {
    let mut seed = crate::support::blank_session();
    save_stored_script_with_trigger(
        &mut seed,
        "OnOpenInit",
        r#"import * as gc from "gridcraft";
gc.run("cell.set", {"cell": "A1", "input": "opened"});
"#,
        TigerTrigger::Open,
        None,
        false,
    )
    .expect("save open hook");
    save_stored_script_with_trigger(
        &mut seed,
        "OnEditWatch",
        r#"import * as gc from "gridcraft";
const ev = gc.event();
const val = gc.get_cell(ev["cell"]);
gc.run("cell.set", {"cell": "C1", "input": str(val) + ":" + ev["cell"]});
"#,
        TigerTrigger::Edit,
        Some(TigerTriggerScope { sheet: Some("Sheet1".into()), range: Some("B1:B5".into()) }),
        false,
    )
    .expect("save edit hook");

    let bytes = io::save_bytes(&seed.doc().unwrap().wb, "untrusted-hooks.xlsx").expect("save xlsx");
    let (wb, warnings) = io::open_bytes("untrusted-hooks.xlsx", &bytes).expect("open xlsx");
    assert!(warnings.is_empty(), "{warnings:?}");

    // Open as untrusted file: trust notice bar appears, disabled indicator is shown, and no hook runs.
    let mut untrusted_session = Session::new();
    untrusted_session.add_document(gridcraft_engine::DocState::from_saved(wb.clone(), None, "untrusted-hooks.xlsx".into(), Trust::FromFile));
    let mut h = app_at(1200.0, untrusted_session, "Home");

    assert!(h.query_by_label_contains("automatic Tiger scripts").is_some(), "trust prompt notice bar shown");
    assert!(h.query_by_label("Run").is_some(), "Run trust button present");
    assert!(h.query_by_label("Don't run").is_some(), "Don't run trust button present");
    assert!(h.query_by_label("Tiger event scripts disabled").is_some(), "status bar disabled indicator shown");
    assert_eq!(cell_value(&mut h, "A1"), json!(null), "on-open hook must not run before approval");
    h.check_accessibility();

    // Edits before approval must NOT fire after-edit hooks.
    h.state_mut().run("cell.set", json!({"cell": "B2", "input": "before"})).expect("edit B2");
    h.run_steps(4);
    wait_until_script_idle(&mut h);
    assert_eq!(cell_value(&mut h, "C1"), json!(null), "edit hook blocked while trust is pending");

    // Clicking Don't run dismisses the notice bar, keeps scripts disabled, and blocks edits.
    h.get_by_label("Don't run").click();
    h.run_steps(4);
    assert!(h.query_by_label_contains("automatic Tiger scripts").is_none(), "prompt dismissed after Don't run");
    assert!(h.query_by_label("Tiger event scripts disabled").is_some(), "disabled indicator stays visible");
    h.state_mut().run("cell.set", json!({"cell": "B2", "input": "still-blocked"})).expect("edit B2 again");
    h.run_steps(4);
    wait_until_script_idle(&mut h);
    assert_eq!(cell_value(&mut h, "C1"), json!(null), "edit hook stays blocked after Don't run");

    // Clicking the status bar indicator re-opens the prompt; clicking Run approves for the session
    // and executes the on-open handler immediately.
    h.get_by_label("Tiger event scripts disabled").click();
    h.run_steps(4);
    assert!(h.query_by_label("Run").is_some(), "trust prompt re-opened from status bar indicator");

    h.get_by_label("Run").click();
    h.run_steps(2);
    wait_until_script_idle(&mut h);
    assert_eq!(cell_value(&mut h, "A1"), json!("opened"), "on-open handler ran after clicking Run");
    assert!(h.query_by_label("Tiger event scripts disabled").is_none(), "disabled indicator clears once allowed");

    // Now editing an in-scope cell (B3) fires OnEditWatch through the background runner.
    h.state_mut().run("cell.set", json!({"cell": "B3", "input": "42"})).expect("edit B3");
    h.run_steps(2);
    wait_until_script_idle(&mut h);
    assert_eq!(cell_value(&mut h, "C1"), json!("42:B3"), "after-edit hook ran for in-scope cell B3");

    // Editing an out-of-scope cell (E1) does NOT fire OnEditWatch.
    h.state_mut().run("cell.set", json!({"cell": "E1", "input": "ignored"})).expect("edit E1");
    h.run_steps(4);
    wait_until_script_idle(&mut h);
    assert_eq!(cell_value(&mut h, "C1"), json!("42:B3"), "out-of-scope edit does not trigger hook");
}

fn app_at_size(size: egui::Vec2, session: Session, tab: &str, dark: bool, wgpu: bool) -> Harness {
    let mut app = crate::common::app(session);
    app.ui.ribbon_tab = tab.into();
    app.ui.dark = dark;
    let builder = crate::common::builder().with_size(size);
    let builder = if wgpu { builder.wgpu() } else { builder };
    let mut h = builder.build_ui_state(
        |ui, app: &mut SheetApp| {
            app.logic(ui.ctx());
            app.ui(ui);
        },
        app,
    );
    h.run_steps(4);
    h
}

fn assert_rect_inside(outer: egui::Rect, inner: egui::Rect, label: &str) {
    assert!(
        inner.left() >= outer.left() - 0.5
            && inner.top() >= outer.top() - 0.5
            && inner.right() <= outer.right() + 0.5
            && inner.bottom() <= outer.bottom() + 0.5,
        "{label} ({inner:?}) overflows viewport ({outer:?})"
    );
}

#[test]
fn dialog_exposes_new_controls_load_example_and_fits_standard_and_compact_viewports() {
    for (size, dark) in [(vec2(1200.0, 750.0), false), (vec2(1200.0, 750.0), true), (vec2(760.0, 600.0), false), (vec2(760.0, 600.0), true)] {
        let mut h = app_at_size(size, crate::support::blank_session(), "Tiger", dark, false);
        assert!(h.query_by_label_contains("Write and run Tiger scripts saved in this workbook.").is_some(), "Tiger ribbon description shown");
        h.get_by_label("Run Script").click();
        h.run_steps(4);

        assert!(h.query_by_label_contains("Run Tiger scripts through the workbook command registry.").is_some(), "header subtitle is visible");
        assert!(h.query_by_label("Trigger: Manual").is_some(), "active trigger summary is visible");
        assert!(h.query_by_label("Load example").is_some(), "Load example button is visible");
        assert!(h.query_by_label("Run a script to see output.").is_some(), "empty output state is visible");

        let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
        for label in ["Close", "Saved scripts", "Save", "Delete", "Runs on", "Load example", "Clear", "Run", "Output"] {
            let rect = h.get_by_label(label).rect();
            assert_rect_inside(viewport, rect, label);
        }
        h.check_accessibility();

        // Editing source and clicking Load example restores DEFAULT_SOURCE.
        h.state_mut().tiger_script.source = "print(\"custom\");\n".into();
        h.run_steps(2);
        h.get_by_label("Load example").click();
        h.run_steps(3);
        assert_eq!(h.state().tiger_script.source, DEFAULT_SOURCE, "Load example restores starter script");
        assert!(h.query_by_label_contains("Loaded example script.").is_some(), "Load example updates status line");
    }
}

fn park_pointer(h: &mut Harness) {
    h.input_mut().events.push(egui::Event::PointerMoved(egui::pos2(4.0, 4.0)));
    h.run_steps(1);
}

#[test]
fn tiger_dialog_snapshots_render_when_env_is_set() {
    let Ok(dir_raw) = std::env::var("GRIDCRAFT_TIGER_DIALOG_SNAPSHOT") else {
        return;
    };
    let out_dir = std::path::PathBuf::from(dir_raw);
    std::fs::create_dir_all(&out_dir).expect("create snapshot output directory");

    // (a) Dark theme: default example script after a successful run showing output.
    {
        let mut h = app_at_size(vec2(1200.0, 750.0), crate::support::blank_session(), "Tiger", true, true);
        h.get_by_label("Run Script").click();
        h.run_steps(4);
        h.get_by_label("Run").click();
        h.run_steps(2);
        wait_until_script_idle(&mut h);
        park_pointer(&mut h);
        h.check_accessibility();
        h.render().expect("render dark dialog").save(out_dir.join("tig_dialog_dark.png")).expect("save dark png");
    }

    // (b) Light theme: default example script after a successful run showing output.
    {
        let mut h = app_at_size(vec2(1200.0, 750.0), crate::support::blank_session(), "Tiger", false, true);
        h.get_by_label("Run Script").click();
        h.run_steps(4);
        h.get_by_label("Run").click();
        h.run_steps(2);
        wait_until_script_idle(&mut h);
        park_pointer(&mut h);
        h.check_accessibility();
        h.render().expect("render light dialog").save(out_dir.join("tig_dialog_light.png")).expect("save light png");
    }

    // (c) Running state showing the Stop button, then stopped cleanly so the test finishes.
    {
        let mut h = app_at_size(vec2(1200.0, 750.0), crate::support::blank_session(), "Tiger", true, true);
        h.get_by_label("Run Script").click();
        h.run_steps(4);
        h.state_mut().tiger_script.source = r#"import * as gridcraft from "gridcraft";

print("Starting batch calculation...");
var i = 0;
while (i < 50000) {
    gridcraft.run("cell.set", {"cell": "A1", "input": str(i)});
    i += 1;
}
"#
        .into();
        h.run_steps(2);
        h.get_by_label("Run").click();
        h.run_steps(2);
        park_pointer(&mut h);
        assert!(h.state().tiger_script.is_running(), "expected running state for snapshot");
        h.check_accessibility();
        h.render().expect("render running dialog").save(out_dir.join("tig_dialog_running.png")).expect("save running png");

        h.get_by_label("Stop").click();
        h.run_steps(1);
        wait_until_script_idle(&mut h);
    }

    // (d) Overwrite-confirm state (and scoped trigger controls visible).
    {
        let mut session = crate::support::blank_session();
        save_stored_script_with_trigger(
            &mut session,
            "QuarterlySummary",
            DEFAULT_SOURCE,
            TigerTrigger::Edit,
            Some(TigerTriggerScope { sheet: Some("Sheet1".into()), range: Some("B2:D12".into()) }),
            false,
        )
        .expect("seed QuarterlySummary");
        save_stored_script(&mut session, "Cleanup", "print(\"clean\");\n", false).expect("seed Cleanup");

        let mut h = app_at_size(vec2(1200.0, 750.0), session, "Tiger", true, true);
        h.get_by_label("Run Script").click();
        h.run_steps(4);
        h.state_mut().tiger_script.script_name = "Cleanup".into();
        h.run_steps(2);
        h.get_by_label("Save").click();
        h.run_steps(4);
        park_pointer(&mut h);
        assert!(h.query_by_label_contains("already exists. Replace it?").is_some(), "overwrite confirm visible");
        h.check_accessibility();
        h.render().expect("render confirm dialog").save(out_dir.join("tig_dialog_confirm.png")).expect("save confirm png");
    }

    // (e) Compact 760x600 viewport check to visually inspect zero clipping at tight dimensions.
    {
        let mut h = app_at_size(vec2(760.0, 600.0), crate::support::blank_session(), "Tiger", true, true);
        h.get_by_label("Run Script").click();
        h.run_steps(4);
        h.get_by_label("Run").click();
        h.run_steps(2);
        wait_until_script_idle(&mut h);
        park_pointer(&mut h);
        h.check_accessibility();
        h.render().expect("render compact dialog").save(out_dir.join("tig_dialog_compact.png")).expect("save compact png");
    }
}
