//! Integration tests for `gridcraft-script`: command execution, read helpers,
//! error handling, undo/rollback, step limits, cross-thread cancellation,
//! persistent `load`+`call` runtimes, syntax diagnostics, and output capture.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gridcraft_engine::{Session, Trust, io};
use gridcraft_script::{
    BackgroundEventRun, BackgroundRun, EventTrustDecision, EventTrustState, MAX_TIGER_SCRIPT_CHARS, MAX_TIGER_SCRIPTS, ScriptOptions,
    TIGER_SCRIPT_VERSION, TigerEvent, TigerRuntime, TigerTrigger, TigerTriggerScope, delete_stored_script, evaluate_event_trust, list_stored_scripts,
    load_stored_script, run_event_handlers, run_script, run_stored_script, save_stored_script, save_stored_script_with_trigger,
};
use serde_json::json;

fn blank_session() -> Session {
    let mut session = Session::new();
    session.new_workbook();
    session
}

#[test]
fn runs_commands_writes_cells_and_reads_them_back() {
    let mut session = blank_session();
    let script = r#"
import * as gc from "gridcraft";

gc.run("cell.set", {"cell": "A1", "input": "12"});
gc.run("cell.set", {"cell": "A2", "input": "30"});
gc.run("cell.set", {"cell": "A3", "input": "=A1+A2"});
gc.run("cell.set", {"cell": "B1", "input": "hello"});

print(gc.get_cell("A1"));
print(gc.get_cell("A3"));
print(gc.get_cell("B1"));
print(gc.get_cell("C9"));
"#;

    let outcome = run_script(&mut session, script, "cells.tg", &ScriptOptions::default()).expect("script succeeds");
    assert!(outcome.changed);
    assert_eq!(outcome.return_value, None);
    assert_eq!(outcome.output, "12\n42\nhello\nnull\n");

    let a3 = session.execute_headless("cell.get", json!({"cell": "A3"})).expect("read A3");
    assert_eq!(a3["value"], json!(42.0));
    let b1 = session.execute_headless("cell.get", json!({"cell": "B1"})).expect("read B1");
    assert_eq!(b1["value"], json!("hello"));

    // All mutations collapse into one undo step.
    let history = session.execute_headless("history.list", json!({})).expect("history");
    assert_eq!(history["undo"], json!(["Run Tiger Script: cells.tg"]));
    session.execute_headless("edit.undo", json!({})).expect("undo");
    let a3_after_undo = session.execute_headless("cell.get", json!({"cell": "A3"})).expect("read A3 after undo");
    assert_eq!(a3_after_undo["value"], json!(null));
}

#[test]
fn reads_ranges_and_sheet_metadata() {
    let mut session = blank_session();
    let script = r#"
import * as gc from "gridcraft";

gc.run("range.setValues", {
    "range": "A1:B2",
    "values": [[1, 2], [3, 4]],
});
gc.run("home.insertSheet", {"name": "Summary"});
gc.run("cell.set", {"cell": "A1", "input": "ok", "sheet": "Summary"});

function inspect() {
    return {
        "active": gc.active_sheet(),
        "sheets": gc.sheet_names(),
        "block": gc.get_range("A1:B2", "Sheet1"),
        "summary_a1": gc.get_cell("Summary!A1"),
        "used": gc.get_range(null, "Sheet1"),
    };
}
"#;
    let opts = ScriptOptions::default().with_entry("inspect");
    let outcome = run_script(&mut session, script, "ranges.tg", &opts).expect("script succeeds");
    assert!(outcome.changed);
    let ret = outcome.return_value.expect("return value");
    assert_eq!(ret["active"], json!("Summary"));
    assert_eq!(ret["sheets"], json!(["Sheet1", "Summary"]));
    assert_eq!(ret["block"], json!([[1, 2], [3, 4]]));
    assert_eq!(ret["summary_a1"], json!("ok"));
    assert_eq!(ret["used"], json!([[1, 2], [3, 4]]));
}

#[test]
fn run_defaults_params_to_empty_object() {
    let mut session = blank_session();
    let script = r#"
import * as gc from "gridcraft";

function check() {
    const info = gc.run("document.inspect");
    return info["activeCell"];
}
"#;
    let outcome = run_script(&mut session, script, "defaults.tg", &ScriptOptions::default().with_entry("check")).expect("script succeeds");
    assert!(!outcome.changed);
    assert_eq!(outcome.return_value, Some(json!("A1")));
}

#[test]
fn command_errors_are_catchable_in_tiger_and_surface_as_failure_when_uncaught() {
    let mut session = blank_session();
    let caught_script = r#"
import * as gc from "gridcraft";

var caught = null;
try {
    gc.run("no.such.command");
} catch (err) {
    caught = err["message"];
}
print(caught);
"#;
    let outcome = run_script(&mut session, caught_script, "catch.tg", &ScriptOptions::default()).expect("caught error succeeds");
    assert!(!outcome.changed);
    assert!(outcome.output.contains("unknown command"), "unexpected output: {:?}", outcome.output);

    let uncaught_script = r#"
import * as gc from "gridcraft";

gc.run("no.such.command");
"#;
    let failure = run_script(&mut session, uncaught_script, "uncaught.tg", &ScriptOptions::default()).expect_err("uncaught error fails");
    assert_eq!(failure.kind, "runtime error");
    assert!(failure.message.contains("unknown command"), "{failure}");
    assert!(failure.origin.starts_with("uncaught.tg:"), "origin: {}", failure.origin);
}

#[test]
fn rolls_back_workbook_changes_when_script_throws_partway() {
    let mut session = blank_session();
    session.execute_headless("cell.set", json!({"cell": "A1", "input": "original"})).expect("seed A1");
    let undo_before = session.execute_headless("history.list", json!({})).expect("history")["undo"].clone();

    let script = r#"
import * as gc from "gridcraft";

print("before write");
gc.run("cell.set", {"cell": "A1", "input": "mutated"});
gc.run("cell.set", {"cell": "B1", "input": "99"});
throw "abort now";
"#;
    let failure = run_script(&mut session, script, "rollback.tg", &ScriptOptions::default()).expect_err("script throws");
    assert_eq!(failure.kind, "throw");
    assert_eq!(failure.value(), Some(&json!("abort now")));
    assert_eq!(failure.output, "before write\n");
    assert!(failure.to_string().contains("abort now"), "{failure}");

    // Both A1 and B1 must be back to their pre-script values, and undo history untouched.
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "A1"})).expect("A1")["value"], json!("original"));
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "B1"})).expect("B1")["value"], json!(null));
    let undo_after = session.execute_headless("history.list", json!({})).expect("history")["undo"].clone();
    assert_eq!(undo_after, undo_before);
}

#[test]
fn step_limit_stops_infinite_loop_and_rolls_back() {
    let mut session = blank_session();
    let script = r#"
import * as gc from "gridcraft";

gc.run("cell.set", {"cell": "A1", "input": "temp"});
while (true) {}
"#;
    let opts = ScriptOptions::default().with_max_steps(5_000);
    let failure = run_script(&mut session, script, "loop.tg", &opts).expect_err("hits step limit");
    assert_eq!(failure.kind, "step limit");
    assert!(failure.message.contains("step limit"), "{failure}");
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "A1"})).expect("A1 rolled back")["value"], json!(null));
}

#[test]
fn cancel_flag_stops_running_script_from_another_thread_and_rolls_back() {
    let mut session = blank_session();
    let cancel = Arc::new(AtomicBool::new(false));
    let trip = Arc::clone(&cancel);
    let trigger_thread = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(30));
        trip.store(true, Ordering::Relaxed);
    });

    let script = r#"
import * as gc from "gridcraft";

gc.run("cell.set", {"cell": "A1", "input": "partial"});
while (true) {}
"#;
    let opts = ScriptOptions::default().with_max_steps(0).with_cancel_flag(cancel);
    let failure = run_script(&mut session, script, "cancel.tg", &opts).expect_err("interrupted by cancel flag");
    trigger_thread.join().expect("join trigger thread");

    assert_eq!(failure.kind, "interrupted");
    assert!(failure.message.contains("interrupted"), "{failure}");
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "A1"})).expect("A1 rolled back")["value"], json!(null));
}

#[test]
fn entry_function_receives_arguments_and_returns_value_and_runtime_persists() {
    let mut session = blank_session();
    let script = r#"
import * as gc from "gridcraft";

function scale_and_store(cell, factor) {
    const current = gc.get_cell(cell);
    const next = current * factor;
    gc.run("cell.set", {"cell": cell, "input": str(next)});
    print("scaled " + cell + " to " + str(next));
    return {"cell": cell, "value": next};
}
"#;
    session.execute_headless("cell.set", json!({"cell": "A1", "input": "7"})).expect("seed A1");

    let mut runtime = TigerRuntime::new(&ScriptOptions::default()).expect("create runtime");
    let loaded = runtime.load(&mut session, script, "scale.tg").expect("load");
    assert!(!loaded.changed);
    assert!(runtime.has_function("scale_and_store"));
    assert!(!runtime.has_function("missing_fn"));

    let first = runtime.call(&mut session, "scale_and_store", &[json!("A1"), json!(3)]).expect("first call");
    assert!(first.changed);
    assert_eq!(first.output, "scaled A1 to 21\n");
    assert_eq!(first.return_value, Some(json!({"cell": "A1", "value": 21})));

    let second = runtime.call(&mut session, "scale_and_store", &[json!("A1"), json!(2)]).expect("second call");
    assert_eq!(second.return_value, Some(json!({"cell": "A1", "value": 42})));
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "A1"})).expect("A1")["value"], json!(42.0));

    runtime.reset();
    assert!(!runtime.has_function("scale_and_store"));
}

#[test]
fn syntax_error_reports_file_line_and_column() {
    let mut session = blank_session();
    let bad_source = "const x = 1;\nconst y = ;\n";
    let failure = run_script(&mut session, bad_source, "broken.tg", &ScriptOptions::default()).expect_err("syntax error");
    assert_eq!(failure.kind, "syntax error");
    assert!(failure.origin.starts_with("broken.tg:2:"), "expected file:line:col origin, got {:?}", failure.origin);
    assert!(failure.to_string().starts_with("broken.tg:2:"), "{failure}");
    assert_eq!(failure.value(), None);
}

#[test]
fn engine_file_sandbox_blocks_file_commands_inside_scripts() {
    let mut session = blank_session();
    let script = r#"
import * as gc from "gridcraft";

gc.run("file.open", {"path": "/etc/passwd"});
"#;
    let failure = run_script(&mut session, script, "sandbox.tg", &ScriptOptions::default()).expect_err("file.open blocked");
    assert_eq!(failure.kind, "runtime error");
    assert!(failure.message.contains("can't read or write files"), "{failure}");
}

#[test]
fn denied_group_control_commands_cannot_abort_script_transaction() {
    let mut session = blank_session();
    let script = r#"
import * as gc from "gridcraft";

gc.run("automate.stopAction");
"#;
    let failure = run_script(&mut session, script, "stop_action.tg", &ScriptOptions::default()).expect_err("stopAction blocked");
    assert_eq!(failure.kind, "runtime error");
    assert!(failure.message.contains("cannot run inside a Tiger script"), "{failure}");
}

#[test]
fn stored_scripts_round_trip_through_xlsx_and_xlsm_and_run_by_name() {
    let mut session = blank_session();
    let script = r#"
import * as gc from "gridcraft";

function apply_tax(rate) {
    const amount = gc.get_cell("A1");
    const total = amount * (1 + rate);
    gc.run("cell.set", {"cell": "B1", "input": str(total)});
    print("total=" + str(total));
    return {"total": total};
}
"#;

    let saved = save_stored_script(&mut session, "Apply Tax", script, false).expect("save script");
    assert_eq!(saved.name, "Apply Tax");
    assert_eq!(saved.v, TIGER_SCRIPT_VERSION);
    assert!(saved.lines > 0);
    assert!(saved.bytes == script.len());

    // Saving again without replace fails.
    assert!(save_stored_script(&mut session, "apply tax", "print(1);", false).is_err());

    // Round-trip through .xlsx and .xlsm.
    session.execute_headless("cell.set", json!({"cell": "A1", "input": "100"})).expect("seed A1");
    for ext in ["book.xlsx", "book.xlsm"] {
        let bytes = io::save_bytes(&session.doc().unwrap().wb, ext).expect("save bytes");
        let (reopened, warnings) = io::open_bytes(ext, &bytes).expect("open bytes");
        assert!(warnings.is_empty(), "{ext}: {warnings:?}");

        let mut reopened_session = Session::new();
        reopened_session.add_document(gridcraft_engine::DocState::from_saved(reopened, None, ext.to_string(), gridcraft_engine::Trust::FromFile));

        let listed = list_stored_scripts(&mut reopened_session).expect("list stored scripts");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "Apply Tax");

        let loaded = load_stored_script(&mut reopened_session, "apply tax").expect("load script");
        assert_eq!(loaded.source, script);

        let opts = ScriptOptions::default().with_entry("apply_tax").with_args(vec![json!(0.25)]);
        let outcome = run_stored_script(&mut reopened_session, "Apply Tax", &opts).expect("run stored script");
        assert!(outcome.changed);
        assert_eq!(outcome.output, "total=125\n");
        assert_eq!(outcome.return_value.as_ref().and_then(|v| v["total"].as_f64()), Some(125.0));
        let cell = reopened_session.execute_headless("cell.get", json!({"cell": "B1"})).unwrap();
        assert_eq!(cell["value"].as_f64(), Some(125.0));
    }

    // Delete and undo restore.
    let deleted = delete_stored_script(&mut session, "Apply Tax").expect("delete stored script");
    assert_eq!(deleted, "Apply Tax");
    assert!(list_stored_scripts(&mut session).expect("list empty").is_empty());

    session.execute_headless("edit.undo", json!({})).expect("undo delete");
    assert_eq!(list_stored_scripts(&mut session).expect("restored").len(), 1);
}

#[test]
fn stored_script_helpers_enforce_limits_and_report_missing_scripts() {
    let mut session = blank_session();
    let missing = run_stored_script(&mut session, "NoSuchScript", &ScriptOptions::default()).expect_err("missing script");
    assert_eq!(missing.kind, "host error");
    assert!(missing.message.contains("NoSuchScript"), "{missing}");

    let huge = "a".repeat(MAX_TIGER_SCRIPT_CHARS + 1);
    assert!(save_stored_script(&mut session, "Huge", &huge, false).is_err());
    for i in 0..MAX_TIGER_SCRIPTS {
        save_stored_script(&mut session, &format!("S{i}"), "print(1);", false).expect("fill to limit");
    }
    let over = save_stored_script(&mut session, "Overflow", "print(1);", false);
    assert!(over.is_err(), "script count limit");
}

#[test]
fn background_run_applies_mutations_as_one_undo_step_and_preserves_other_docs() {
    let mut session = blank_session();
    let doc1_uid = session.doc().unwrap().uid;
    session.execute_headless("cell.set", json!({"cell": "A1", "input": "seed"})).expect("seed doc1");

    // Open a second workbook and keep a distinct value there, then switch back to doc1.
    session.new_workbook();
    let doc2_uid = session.doc().unwrap().uid;
    session.execute_headless("cell.set", json!({"cell": "B2", "input": "other-doc"})).expect("seed doc2");
    let doc1_idx = session.document_index(doc1_uid).expect("doc1 index");
    session.set_active(doc1_idx);

    let script = r#"
import * as gc from "gridcraft";

gc.run("cell.set", {"cell": "A2", "input": "10"});
gc.run("cell.set", {"cell": "A3", "input": "=A2*3"});
print("done=" + str(gc.get_cell("A3")));
"#;

    let run = BackgroundRun::start(&session, script, "bg.tg", ScriptOptions::default()).expect("start background run");
    let finished = run.wait();
    assert!(!finished.is_cancelled());
    let outcome = finished.apply(&mut session).expect("apply background result");
    assert!(outcome.changed);
    assert_eq!(outcome.output, "done=30\n");

    assert_eq!(session.execute_headless("cell.get", json!({"cell": "A1"})).unwrap()["value"], json!("seed"));
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "A3"})).unwrap()["value"], json!(30.0));

    let history = session.execute_headless("history.list", json!({})).unwrap()["undo"].clone();
    let undo_list = history.as_array().expect("undo array");
    assert_eq!(undo_list.len(), 2, "single script step + prior step: {undo_list:?}");
    assert_eq!(undo_list[0], json!("Run Tiger Script: bg.tg"));

    // One undo reverts both A2 and A3 while keeping A1.
    session.execute_headless("edit.undo", json!({})).expect("undo script");
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "A1"})).unwrap()["value"], json!("seed"));
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "A2"})).unwrap()["value"], json!(null));
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "A3"})).unwrap()["value"], json!(null));

    // Other open document is preserved untouched.
    let doc2_idx = session.document_index(doc2_uid).expect("doc2 still open");
    session.set_active(doc2_idx);
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "B2"})).unwrap()["value"], json!("other-doc"));
}

#[test]
fn background_run_cancel_stops_tight_loop_and_leaves_workbook_unchanged() {
    let mut session = blank_session();
    session.execute_headless("cell.set", json!({"cell": "A1", "input": "keep"})).expect("seed A1");
    let undo_before = session.execute_headless("history.list", json!({})).unwrap()["undo"].clone();

    let script = r#"
import * as gc from "gridcraft";

print("before tight loop");
gc.run("cell.set", {"cell": "A1", "input": "mutated"});
try {
    while (true) {}
} catch (err) {
    print("must not catch interrupt");
}
"#;

    // Disable the step cap so only cooperative cancellation terminates the loop.
    let opts = ScriptOptions::default().with_max_steps(0);
    let run = BackgroundRun::start(&session, script, "tight.tg", opts).expect("start background run");
    // Give the worker a moment to enter the loop, then cancel.
    std::thread::sleep(std::time::Duration::from_millis(20));
    run.cancel();

    let finished = run.wait();
    assert!(finished.is_cancelled());
    let failure = finished.apply(&mut session).expect_err("cancelled run returns interrupted failure");
    assert_eq!(failure.kind, "interrupted");
    assert!(!failure.output.contains("must not catch interrupt"));

    assert_eq!(session.execute_headless("cell.get", json!({"cell": "A1"})).unwrap()["value"], json!("keep"));
    assert_eq!(session.execute_headless("history.list", json!({})).unwrap()["undo"], undo_before);
}

#[test]
fn background_run_refuses_stale_adoption_after_concurrent_workbook_edit() {
    let mut session = blank_session();
    let script = r#"
import * as gc from "gridcraft";

gc.run("cell.set", {"cell": "A1", "input": "from-script"});
"#;
    let run = BackgroundRun::start(&session, script, "stale.tg", ScriptOptions::default()).expect("start background run");
    let finished = run.wait();

    // Mutate the live workbook before applying the snapshot result.
    session.execute_headless("cell.set", json!({"cell": "A1", "input": "live-edit"})).expect("live edit");
    let err = finished.apply(&mut session).expect_err("stale adoption rejected");
    assert_eq!(err.kind, "host error");
    assert!(err.message.contains("changed while the script was running"), "{err}");
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "A1"})).unwrap()["value"], json!("live-edit"));
}

#[test]
fn event_handlers_run_for_open_and_scoped_edit_and_expose_event_context() {
    let mut session = blank_session();
    session.execute_headless("home.insertSheet", json!({"name": "Log"})).expect("add Log sheet");
    session.execute_headless("sheet.activate", json!({"sheet": "Sheet1"})).expect("back to Sheet1");

    save_stored_script(
        &mut session,
        "ManualOnly",
        "import * as gc from \"gridcraft\"; gc.run(\"cell.set\", {\"cell\": \"Z1\", \"input\": \"manual\"});",
        false,
    )
    .expect("save manual");
    save_stored_script_with_trigger(
        &mut session,
        "InitOpen",
        r#"
import * as gc from "gridcraft";
const ev = gc.event();
gc.run("cell.set", {"cell": "A1", "input": "opened:" + ev["type"]});
print("open-ran");
"#,
        TigerTrigger::Open,
        None,
        false,
    )
    .expect("save open");
    save_stored_script_with_trigger(
        &mut session,
        "WatchB",
        r#"
import * as gc from "gridcraft";
const ev = gc.event();
gc.run("cell.set", {"cell": "C1", "input": ev["sheet"] + "!" + ev["cell"]});
print("edit-ran:" + ev["cell"]);
"#,
        TigerTrigger::Edit,
        Some(TigerTriggerScope { sheet: Some("Sheet1".into()), range: Some("B1:B5".into()) }),
        false,
    )
    .expect("save edit");

    // Open event runs only InitOpen, not ManualOnly or WatchB.
    let open_summary = run_event_handlers(&mut session, &TigerEvent::Open, &ScriptOptions::default());
    assert!(open_summary.is_ok());
    assert!(open_summary.any_changed);
    assert_eq!(open_summary.matched(), 1);
    assert_eq!(open_summary.combined_output(), "open-ran\n");
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "A1"})).unwrap()["value"], json!("opened:open"));
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "Z1"})).unwrap()["value"], json!(null));

    // Edit outside scope matches nothing.
    let miss_range = run_event_handlers(&mut session, &TigerEvent::edit_a1("Sheet1", "A2").unwrap(), &ScriptOptions::default());
    assert_eq!(miss_range.matched(), 0);
    assert!(!miss_range.any_changed);

    let miss_sheet = run_event_handlers(&mut session, &TigerEvent::edit_a1("Log", "B2").unwrap(), &ScriptOptions::default());
    assert_eq!(miss_sheet.matched(), 0);

    // Edit inside scope runs WatchB and writes C1.
    let hit = run_event_handlers(&mut session, &TigerEvent::edit_a1("Sheet1", "B3").unwrap(), &ScriptOptions::default());
    assert!(hit.is_ok());
    assert!(hit.any_changed);
    assert_eq!(hit.matched(), 1);
    assert_eq!(hit.combined_output(), "edit-ran:B3\n");
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "C1"})).unwrap()["value"], json!("Sheet1!B3"));

    // Undo labels follow existing "Run Tiger Script: <name>.tg" convention.
    let undo = session.execute_headless("history.list", json!({})).unwrap()["undo"].clone();
    assert_eq!(undo[0], json!("Run Tiger Script: WatchB.tg"));
    assert_eq!(undo[1], json!("Run Tiger Script: InitOpen.tg"));
}

#[test]
fn edit_hook_modifying_its_own_watched_range_does_not_recurse_and_view_only_pushes_no_undo() {
    let mut session = blank_session();
    session.execute_headless("cell.set", json!({"cell": "A1", "input": "1"})).expect("seed A1");

    // Hook reads A1, increments A1 (inside its own watched range A1:A5!), and writes back.
    save_stored_script_with_trigger(
        &mut session,
        "SelfEdit",
        r#"
import * as gc from "gridcraft";
const v = gc.get_cell("A1");
gc.run("cell.set", {"cell": "A1", "input": str(v + 1)});
"#,
        TigerTrigger::Edit,
        Some(TigerTriggerScope { sheet: None, range: Some("A1:A5".into()) }),
        false,
    )
    .expect("save self edit");

    // View-only hook prints without mutating the workbook.
    save_stored_script_with_trigger(
        &mut session,
        "ViewOnly",
        r#"
import * as gc from "gridcraft";
print("saw=" + str(gc.get_cell("A1")));
"#,
        TigerTrigger::Edit,
        Some(TigerTriggerScope { sheet: None, range: Some("A1:A5".into()) }),
        false,
    )
    .expect("save view only");

    let undo_before = session.execute_headless("history.list", json!({})).unwrap()["undo"].as_array().unwrap().len();
    let summary = run_event_handlers(&mut session, &TigerEvent::edit_a1("Sheet1", "A1").unwrap(), &ScriptOptions::default());
    assert!(summary.is_ok());
    assert!(!summary.skipped_reentrant);
    assert_eq!(summary.matched(), 2);
    // SelfEdit ran exactly once (1 -> 2), never looped.
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "A1"})).unwrap()["value"], json!(2.0));
    assert_eq!(summary.combined_output(), "saw=2\n");

    // Only SelfEdit pushed an undo step; ViewOnly pushed none.
    let undo_after = session.execute_headless("history.list", json!({})).unwrap()["undo"].as_array().unwrap().clone();
    assert_eq!(undo_after.len(), undo_before + 1, "view-only hook must not push undo: {undo_after:?}");
    assert_eq!(undo_after[0], json!("Run Tiger Script: SelfEdit.tg"));
}

#[test]
fn failing_hook_rolls_back_only_its_own_changes_while_later_hooks_still_run() {
    let mut session = blank_session();
    session.execute_headless("cell.set", json!({"cell": "B1", "input": "keep"})).expect("seed B1");

    save_stored_script_with_trigger(
        &mut session,
        "FirstOk",
        "import * as gc from \"gridcraft\"; gc.run(\"cell.set\", {\"cell\": \"A1\", \"input\": \"first\"});",
        TigerTrigger::Open,
        None,
        false,
    )
    .expect("save first");
    save_stored_script_with_trigger(
        &mut session,
        "MiddleBoom",
        r#"
import * as gc from "gridcraft";
gc.run("cell.set", {"cell": "B1", "input": "corrupted"});
print("middle-before-boom");
throw "middle failed";
"#,
        TigerTrigger::Open,
        None,
        false,
    )
    .expect("save middle");
    save_stored_script_with_trigger(
        &mut session,
        "LastOk",
        "import * as gc from \"gridcraft\"; gc.run(\"cell.set\", {\"cell\": \"C1\", \"input\": \"last\"});",
        TigerTrigger::Open,
        None,
        false,
    )
    .expect("save last");

    let summary = run_event_handlers(&mut session, &TigerEvent::Open, &ScriptOptions::default());
    assert!(!summary.is_ok());
    assert!(!summary.cancelled);
    assert!(summary.any_changed);
    assert_eq!(summary.matched(), 3);
    assert_eq!(summary.succeeded(), 2);
    assert_eq!(summary.failed(), 1);
    let failures: Vec<_> = summary.failures().collect();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].0, "MiddleBoom");
    assert_eq!(failures[0].1.kind, "throw");

    // FirstOk and LastOk committed; MiddleBoom rolled back B1 cleanly.
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "A1"})).unwrap()["value"], json!("first"));
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "B1"})).unwrap()["value"], json!("keep"));
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "C1"})).unwrap()["value"], json!("last"));

    // Undo steps exist for LastOk then FirstOk, with nothing from MiddleBoom.
    let undo = session.execute_headless("history.list", json!({})).unwrap()["undo"].clone();
    assert_eq!(undo[0], json!("Run Tiger Script: LastOk.tg"));
    assert_eq!(undo[1], json!("Run Tiger Script: FirstOk.tg"));
}

#[test]
fn cancel_stops_remaining_event_handlers_in_sync_and_background_runs() {
    let mut session = blank_session();
    save_stored_script_with_trigger(
        &mut session,
        "LoopHook",
        r#"
import * as gc from "gridcraft";
gc.run("cell.set", {"cell": "A1", "input": "mutated"});
while (true) {}
"#,
        TigerTrigger::Open,
        None,
        false,
    )
    .expect("save loop hook");
    save_stored_script_with_trigger(
        &mut session,
        "NeverRuns",
        "import * as gc from \"gridcraft\"; gc.run(\"cell.set\", {\"cell\": \"B1\", \"input\": \"should-not-run\"});",
        TigerTrigger::Open,
        None,
        false,
    )
    .expect("save second hook");

    // Synchronous cancel stops LoopHook and never starts NeverRuns.
    let cancel = Arc::new(AtomicBool::new(false));
    let trip = Arc::clone(&cancel);
    let waiter = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(25));
        trip.store(true, Ordering::Release);
    });
    let summary = run_event_handlers(&mut session, &TigerEvent::Open, &ScriptOptions::default().with_max_steps(0).with_cancel_flag(cancel));
    waiter.join().expect("join");
    assert!(summary.cancelled);
    assert_eq!(summary.matched(), 1, "remaining hook must not run after cancel");
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "A1"})).unwrap()["value"], json!(null));
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "B1"})).unwrap()["value"], json!(null));

    // BackgroundEventRun cancel also leaves live workbook untouched.
    let bg = BackgroundEventRun::start(&session, TigerEvent::Open, ScriptOptions::default().with_max_steps(0)).expect("start bg event");
    std::thread::sleep(std::time::Duration::from_millis(25));
    bg.cancel();
    let res = bg.wait();
    assert!(res.is_cancelled());
    let bg_summary = res.apply(&mut session).expect("apply cancelled bg event");
    assert!(bg_summary.cancelled);
    assert!(!bg_summary.any_changed);
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "A1"})).unwrap()["value"], json!(null));
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "B1"})).unwrap()["value"], json!(null));
}

#[test]
fn background_event_run_adopts_per_handler_undo_steps_and_trust_helper_gates_untrusted_files() {
    let mut session = blank_session();
    save_stored_script_with_trigger(
        &mut session,
        "HookOne",
        "import * as gc from \"gridcraft\"; gc.run(\"cell.set\", {\"cell\": \"A1\", \"input\": \"10\"});",
        TigerTrigger::Open,
        None,
        false,
    )
    .expect("save hook 1");
    save_stored_script_with_trigger(
        &mut session,
        "HookTwo",
        "import * as gc from \"gridcraft\"; gc.run(\"cell.set\", {\"cell\": \"A2\", \"input\": \"=A1*5\"});",
        TigerTrigger::Open,
        None,
        false,
    )
    .expect("save hook 2");

    let bg = BackgroundEventRun::start(&session, TigerEvent::Open, ScriptOptions::default()).expect("start bg");
    let summary = bg.wait().apply(&mut session).expect("apply bg");
    assert!(summary.is_ok());
    assert!(summary.any_changed);
    assert_eq!(summary.matched(), 2);
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "A2"})).unwrap()["value"], json!(50.0));

    // Each mutating handler became its own undo step.
    let undo = session.execute_headless("history.list", json!({})).unwrap()["undo"].clone();
    assert_eq!(undo[0], json!("Run Tiger Script: HookTwo.tg"));
    assert_eq!(undo[1], json!("Run Tiger Script: HookOne.tg"));

    // Undo once removes only HookTwo, leaving HookOne intact.
    session.execute_headless("edit.undo", json!({})).expect("undo hook 2");
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "A1"})).unwrap()["value"], json!(10.0));
    assert_eq!(session.execute_headless("cell.get", json!({"cell": "A2"})).unwrap()["value"], json!(null));

    // Trust gating decision helper checks.
    assert_eq!(evaluate_event_trust(Trust::FromFile, None, true), EventTrustDecision::Prompt);
    assert_eq!(evaluate_event_trust(Trust::FromFile, Some(EventTrustState::Denied), true), EventTrustDecision::Disabled);
    assert_eq!(evaluate_event_trust(Trust::FromFile, Some(EventTrustState::Allowed), true), EventTrustDecision::Run);
    assert_eq!(evaluate_event_trust(Trust::Local, None, true), EventTrustDecision::Run);
}
