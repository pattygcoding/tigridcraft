//! Integration tests for `gridcraft-script`: command execution, read helpers,
//! error handling, undo/rollback, step limits, cross-thread cancellation,
//! persistent `load`+`call` runtimes, syntax diagnostics, and output capture.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gridcraft_engine::Session;
use gridcraft_script::{ScriptOptions, TigerRuntime, run_script};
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
