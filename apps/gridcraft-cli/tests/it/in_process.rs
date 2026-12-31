//! `gridcraft_cli::run` called in-process: the same program the binary is, with its streams captured, so the whole of
//! RFC-0018's surface is covered without a subprocess per case.

fn run(args: &[&str]) -> (i32, String, String) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = gridcraft_cli::run(args.iter().copied(), &mut out, &mut err);
    (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
}

struct Dir(std::path::PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("gc-inproc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }
    fn file(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_owned()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn help_and_version_exit_0_on_stdout_and_usage_errors_exit_2_on_stderr() {
    for args in [&["--help"][..], &["-h"], &["help"], &["--version"], &["-V"], &["run", "-V"], &["check", "--help"]] {
        let (code, out, err) = run(args);
        assert_eq!((code, err.as_str()), (0, ""), "{args:?}");
        assert!(!out.is_empty(), "{args:?}");
    }
    for args in [&[][..], &["bogus"], &["info"], &["run", "--nope"], &["info", "--bogus"]] {
        let (code, out, err) = run(args);
        assert_eq!((code, out.as_str()), (2, ""), "{args:?}");
        assert!(err.contains("Usage: gridcraft-cli"), "{args:?}: {err}");
    }
}

#[test]
fn eval_info_cat_and_commands_write_results_to_stdout_and_progress_to_stderr() {
    let dir = Dir::new("flow");
    let book = dir.file("b.xlsx");
    let (code, out, err) = run(&["run", "--cmd", r#"cell.set={"cell":"A1","input":"=1+1"}"#, "--out", &book]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("cell.set") && err.contains("wrote"), "{out} / {err}");

    let (code, out, _) = run(&["eval", "=SUM(1,2,3)"]);
    assert_eq!((code, out.trim()), (0, "6"));
    let (code, out, err) = run(&["info", &book]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Sheet1"), "{out}");
    let (code, out, _) = run(&["info", "--json", &book]);
    assert_eq!(code, 0);
    assert!(serde_json::from_str::<serde_json::Value>(&out).is_ok(), "{out}");
    let (code, out, _) = run(&["cat", &book, "--csv"]);
    assert_eq!((code, out.trim()), (0, "2"));
    let (code, out, _) = run(&["cat", &book, "--formulas"]);
    assert_eq!((code, out.trim()), (0, "=1+1"));

    let csv = dir.file("b.csv");
    let (code, _, err) = run(&["convert", &book, &csv]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(std::fs::read_to_string(&csv).unwrap().trim(), "2");
    let (code, _, err) = run(&["convert", &book, &dir.file("b.nope")]);
    assert_eq!(code, 1);
    assert!(err.starts_with("error:") && err.contains("unknown output format"), "{err}");
}

#[test]
fn run_keeps_cmd_and_script_in_the_order_given() {
    let dir = Dir::new("order");
    let script = dir.file("s.jsonl");
    std::fs::write(&script, "cell.set={\"cell\":\"A1\",\"input\":\"2\"}\n").unwrap();
    // The script writes A1 = 2 after the first --cmd wrote 1 and before the last wrote 3: the last one wins.
    let (code, out, err) = run(&[
        "run",
        "--quiet",
        "--cmd",
        r#"cell.set={"cell":"A1","input":"1"}"#,
        "--script",
        &script,
        "--cmd",
        r#"cell.set={"cell":"B1","input":"=A1*10"}"#,
        "--print",
        "A1:B1",
        "--csv",
    ]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.trim(), "2,20", "{out}");

    let (code, _, err) = run(&["run", "--script", &dir.file("missing.jsonl")]);
    assert_eq!(code, 1);
    assert!(err.starts_with("error:"), "{err}");
    let (code, _, err) = run(&["run", "--cmd", "no.such.command"]);
    assert_eq!(code, 1);
    assert!(err.contains("step 1 (--cmd, no.such.command)"), "{err}");
}

#[test]
fn check_reports_and_exits_with_the_verdict() {
    let dir = Dir::new("check");
    let book = dir.file("b.xlsx");
    assert_eq!(run(&["run", "--quiet", "--cmd", r#"cell.set={"cell":"A1","input":"=1+1"}"#, "--out", &book]).0, 0);
    let (code, out, _) = run(&["check", &book]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("files: 1"), "{out}");
    let (code, out, _) = run(&["check", "--json", &book, "--tolerance", "1e-6", "--max-report", "3"]);
    assert_eq!(code, 0);
    assert!(serde_json::from_str::<serde_json::Value>(&out).is_ok(), "{out}");
    let (code, _, _) = run(&["check", &dir.file("missing.xlsx")]);
    assert_eq!(code, 1);
}

#[test]
fn sandbox_check_without_a_program_reports_on_stdout() {
    // In-process `run` is not the CLI binary, so the no-program self-test is refused. The real
    // verdict is asserted in `tests/it/sandbox.rs` through `CARGO_BIN_EXE_gridcraft-cli`.
    let (code, out, err) = run(&["sandbox-check"]);
    assert_eq!((code, out.as_str()), (1, ""), "{err}");
    assert!(err.contains("error:") && err.contains("gridcraft-cli binary"), "{err}");
}

/// A closed stdout (`gridcraft-cli commands | head`) ends the program quietly; any other write error is reported.
#[test]
fn a_closed_pipe_ends_quietly_and_another_write_error_is_an_error() {
    struct Failing(std::io::ErrorKind);
    impl std::io::Write for Failing {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(self.0.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut err = Vec::new();
    assert_eq!(gridcraft_cli::run(["commands"], &mut Failing(std::io::ErrorKind::BrokenPipe), &mut err), 0);
    assert!(err.is_empty());
    assert_eq!(gridcraft_cli::run(["commands"], &mut Failing(std::io::ErrorKind::StorageFull), &mut err), 1);
    assert!(String::from_utf8(err).unwrap().starts_with("error:"));
}

/// `convert` and `run --out` refuse to replace the input without `--overwrite`.
#[test]
fn convert_and_run_refuse_to_replace_the_input() {
    let dir = Dir::new("replace");
    let book = dir.file("book.xlsx");
    let (code, _, err) = run(&["run", "--cmd", r#"cell.set={"cell":"A1","input":"1"}"#, "--out", &book]);
    assert_eq!(code, 0, "{err}");
    let before = std::fs::read(&book).unwrap();
    let (code, out, err) = run(&["convert", &book, &book]);
    assert_eq!((code, out.as_str()), (1, ""), "{err}");
    assert!(err.contains("would replace") || err.contains("--overwrite"), "{err}");
    assert_eq!(std::fs::read(&book).unwrap(), before);
    let (code, out, err) = run(&["run", "--in", &book, "--cmd", r#"cell.set={"cell":"A1","input":"9"}"#, "--out", &book]);
    assert_eq!((code, out.as_str()), (1, ""), "{err}");
    assert!(err.contains("would replace") || err.contains("--overwrite"), "{err}");
    assert_eq!(std::fs::read(&book).unwrap(), before);
    let (code, _, err) = run(&["run", "--in", &book, "--cmd", r#"cell.set={"cell":"A1","input":"9"}"#, "--out", &book, "--overwrite"]);
    assert_eq!(code, 0, "{err}");
}

/// A StorageFull write of `--help` is reported and returns 1; a usage write failure still returns 2.
#[test]
fn help_write_failures_other_than_a_closed_pipe_return_1() {
    struct Failing(std::io::ErrorKind);
    impl std::io::Write for Failing {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(self.0.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut err = Vec::new();
    assert_eq!(gridcraft_cli::run(["--help"], &mut Failing(std::io::ErrorKind::BrokenPipe), &mut err), 0);
    assert!(err.is_empty());
    err.clear();
    assert_eq!(gridcraft_cli::run(["--help"], &mut Failing(std::io::ErrorKind::StorageFull), &mut err), 1);
    assert!(String::from_utf8(err.clone()).unwrap().starts_with("error:"));
    err.clear();
    let mut out = Vec::new();
    assert_eq!(gridcraft_cli::run(["eval"], &mut out, &mut Failing(std::io::ErrorKind::StorageFull)), 2);
}

#[test]
fn tiger_runs_script_prints_output_saves_workbook_and_invokes_entry() {
    let dir = Dir::new("tiger");
    let script = dir.file("totals.tg");
    let book = dir.file("totals.xlsx");
    std::fs::write(
        &script,
        r#"
import * as gc from "gridcraft";

gc.run("cell.set", {"cell": "A1", "input": "10"});
gc.run("cell.set", {"cell": "A2", "input": "15"});
gc.run("cell.set", {"cell": "A3", "input": "=SUM(A1:A2)"});

function add_bonus(bonus) {
    const total = gc.get_cell("A3") + bonus;
    gc.run("cell.set", {"cell": "A4", "input": str(total)});
    print("total=" + str(total));
    return {"total": total};
}
"#,
    )
    .unwrap();

    let (code, out, err) = run(&["tiger", &script, "--entry", "add_bonus", "--arg", "5", "--out", &book]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "total=30\n{\"total\":30}\n");
    assert!(err.contains("wrote"), "{err}");

    let (code, cat_out, cat_err) = run(&["cat", &book, "--range", "A1:A4", "--csv"]);
    assert_eq!(code, 0, "{cat_err}");
    assert_eq!(cat_out.trim(), "10\n15\n25\n30");

    // Re-running with --in and --out pointing at the same file refuses without --overwrite.
    let (code, _, err) = run(&["tiger", &script, "--in", &book, "--out", &book]);
    assert_eq!(code, 1);
    assert!(err.contains("would replace") || err.contains("--overwrite"), "{err}");
}

#[test]
fn tiger_reports_syntax_and_step_limit_errors_without_writing_output() {
    let dir = Dir::new("tiger-err");
    let bad_script = dir.file("bad.tg");
    let out_book = dir.file("never-written.xlsx");
    std::fs::write(&bad_script, "const x = ;\n").unwrap();

    let (code, out, err) = run(&["tiger", &bad_script, "--out", &out_book]);
    assert_eq!((code, out.as_str()), (1, ""));
    assert!(err.starts_with("error:") && err.contains("bad.tg:1:"), "{err}");
    assert!(!std::path::Path::new(&out_book).exists());

    let loop_script = dir.file("loop.tg");
    std::fs::write(&loop_script, "while (true) {}\n").unwrap();
    let (code, out, err) = run(&["tiger", &loop_script, "--max-steps", "2000", "--out", &out_book]);
    assert_eq!((code, out.as_str()), (1, ""));
    assert!(err.starts_with("error:") && err.contains("step limit"), "{err}");
    assert!(!std::path::Path::new(&out_book).exists());
}

#[test]
fn tiger_saves_lists_runs_and_deletes_stored_scripts_in_workbook() {
    let dir = Dir::new("tiger-stored");
    let script = dir.file("summarize.tg");
    let book = dir.file("with-scripts.xlsx");
    let out_book = dir.file("ran-result.xlsx");
    std::fs::write(
        &script,
        r#"
import * as gc from "gridcraft";

function scale(factor) {
    const base = gc.get_cell("A1");
    const next = base * factor;
    gc.run("cell.set", {"cell": "B1", "input": str(next)});
    print("scaled=" + str(next));
    return {"scaled": next};
}
"#,
    )
    .unwrap();

    // Seed a workbook with A1 = 12.
    let (code, _, err) = run(&["run", "--quiet", "--cmd", r#"cell.set={"cell":"A1","input":"12"}"#, "--out", &book]);
    assert_eq!(code, 0, "{err}");

    // Save the script into the workbook.
    let (code, out, err) = run(&["tiger", &script, "--in", &book, "--save-script", "Scale", "--out", &book, "--overwrite"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.trim(), "Scale");
    assert!(err.contains("saved script 'Scale'"), "{err}");

    // Saving again without --replace fails.
    let (code, _, err) = run(&["tiger", &script, "--in", &book, "--save-script", "Scale", "--out", &book, "--overwrite"]);
    assert_eq!(code, 1);
    assert!(err.contains("already exists"), "{err}");

    // Saving with --replace succeeds.
    let (code, _, err) = run(&["tiger", &script, "--in", &book, "--save-script", "Scale", "--replace", "--out", &book, "--overwrite"]);
    assert_eq!(code, 0, "{err}");

    // List scripts in plain text and JSON.
    let (code, out, err) = run(&["tiger", "--in", &book, "--list-scripts"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.trim(), "Scale\tmanual");

    let (code, out, err) = run(&["tiger", "--in", &book, "--list-scripts", "--json"]);
    assert_eq!(code, 0, "{err}");
    let listed: serde_json::Value = serde_json::from_str(&out).expect("valid JSON list");
    assert_eq!(listed[0]["name"], serde_json::json!("Scale"));
    assert_eq!(listed[0]["v"], serde_json::json!(gridcraft_script::TIGER_SCRIPT_VERSION));
    assert_eq!(listed[0]["trigger"], serde_json::json!("manual"));

    // Run stored script by name with entry + arg.
    let (code, out, err) = run(&["tiger", "--in", &book, "--script", "Scale", "--entry", "scale", "--arg", "3", "--out", &out_book]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "scaled=36\n{\"scaled\":36}\n");
    let (code, cat_out, _) = run(&["cat", &out_book, "--range", "A1:B1", "--csv"]);
    assert_eq!((code, cat_out.trim()), (0, "12,36"));

    // Missing stored script exits 1 cleanly.
    let (code, _, err) = run(&["tiger", "--in", &book, "--script", "Missing"]);
    assert_eq!(code, 1);
    assert!(err.contains("Missing"), "{err}");

    // Delete stored script and verify list is empty.
    let (code, out, err) = run(&["tiger", "--in", &book, "--delete-script", "Scale", "--out", &book, "--overwrite"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.trim(), "Scale");

    let (code, out, err) = run(&["tiger", "--in", &book, "--list-scripts"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.trim(), "");
}

#[test]
fn tiger_cli_lists_triggers_and_runs_opt_in_event_handlers() {
    let dir = Dir::new("tiger-events");
    let open_script = dir.file("on_open.tg");
    let edit_script = dir.file("on_edit.tg");
    let book = dir.file("hooks.xlsx");
    let out_open = dir.file("after-open.xlsx");
    let out_edit = dir.file("after-edit.xlsx");

    std::fs::write(
        &open_script,
        r#"
import * as gc from "gridcraft";
gc.run("cell.set", {"cell": "A1", "input": "opened"});
print("open-hook");
"#,
    )
    .unwrap();
    std::fs::write(
        &edit_script,
        r#"
import * as gc from "gridcraft";
const ev = gc.event();
gc.run("cell.set", {"cell": "C1", "input": ev["sheet"] + ":" + ev["cell"]});
print("edit-hook:" + ev["cell"]);
"#,
    )
    .unwrap();

    // Seed workbook and save open + scoped edit handlers.
    let (code, _, err) = run(&["run", "--quiet", "--cmd", r#"cell.set={"cell":"B2","input":"10"}"#, "--out", &book]);
    assert_eq!(code, 0, "{err}");

    let (code, _, err) = run(&["tiger", &open_script, "--in", &book, "--save-script", "Boot", "--trigger", "open", "--out", &book, "--overwrite"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = run(&[
        "tiger",
        &edit_script,
        "--in",
        &book,
        "--save-script",
        "WatchB",
        "--trigger",
        "edit",
        "--scope-sheet",
        "Sheet1",
        "--scope-range",
        "B1:B5",
        "--out",
        &book,
        "--overwrite",
    ]);
    assert_eq!(code, 0, "{err}");

    // Plain text and JSON --list-scripts show triggers and scope.
    let (code, out, err) = run(&["tiger", "--in", &book, "--list-scripts"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out.trim(), "Boot\topen\nWatchB\tedit (Sheet1!B1:B5)");

    let (code, out, err) = run(&["tiger", "--in", &book, "--list-scripts", "--json"]);
    assert_eq!(code, 0, "{err}");
    let listed: serde_json::Value = serde_json::from_str(&out).expect("valid JSON");
    assert_eq!(listed[0]["name"], serde_json::json!("Boot"));
    assert_eq!(listed[0]["trigger"], serde_json::json!("open"));
    assert_eq!(listed[1]["name"], serde_json::json!("WatchB"));
    assert_eq!(listed[1]["trigger"], serde_json::json!("edit"));
    assert_eq!(listed[1]["scope"], serde_json::json!({"sheet": "Sheet1", "range": "B1:B5"}));

    // Opt-in --run-handlers open runs Boot and writes A1.
    let (code, out, err) = run(&["tiger", "--in", &book, "--run-handlers", "open", "--out", &out_open]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "open-hook\n");
    assert!(err.contains("ran 1 event handler (open)"), "{err}");
    let (code, cat_out, _) = run(&["cat", &out_open, "--range", "A1:C1", "--csv"]);
    assert_eq!((code, cat_out.trim()), (0, "opened,,"));

    // Opt-in --run-handlers edit with in-scope cell B3 runs WatchB and writes C1.
    let (code, out, err) = run(&["tiger", "--in", &book, "--run-handlers", "edit", "--event-cell", "B3", "--out", &out_edit]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "edit-hook:B3\n");
    let (code, cat_out, _) = run(&["cat", &out_edit, "--range", "C1:C1", "--csv"]);
    assert_eq!((code, cat_out.trim()), (0, "Sheet1:B3"));

    // Out-of-scope cell does not trigger WatchB.
    let (code, out, err) = run(&["tiger", "--in", &book, "--run-handlers", "edit", "--event-cell", "Z9"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "");
    assert!(err.contains("ran 0 event handlers (edit)"), "{err}");
}
