# Tiger scripting

GridCraft embeds the Tiger programming language in-process through the `gridcraft-script` crate (`crates/script`, Layer 5). Tiger scripts drive workbooks using the same command registry as the ribbon, CLI, and MCP server.

## The `gridcraft` module

Scripts import the native host module with any Tiger import form:

```tiger
import * as gc from "gridcraft";
```

The module exposes six host functions:

| Function | Signature | Behavior |
| --- | --- | --- |
| `run` | `run(command_id, params?)` | Executes any registered GridCraft command (`cell.set`, `range.setValues`, `home.bold`, `sheet.rename`, and so on). `params` defaults to `{}` when omitted or `null`. Returns the command's JSON result converted to a Tiger value. |
| `get_cell` | `get_cell(address, sheet?)` | Reads a cell value through `cell.get` and returns the cell's value (`null`, number, string, bool, `{"error": "#DIV/0!"}`, or 2D list for an array). Accepts sheet-qualified addresses such as `"Sheet2!B3"` or an optional sheet name/index. |
| `get_range` | `get_range(address?, sheet?)` | Reads a range through `sheet.read` and returns a 2D list of cell values. Omitting `address` (or passing `null`) reads the sheet's used range. |
| `active_sheet` | `active_sheet()` | Returns the active sheet's name as a string. |
| `sheet_names` | `sheet_names()` | Returns the workbook's sheet names in tab order as a list of strings. |
| `event` | `event()` | Returns metadata for the active event handler: `{"type": "open"}` during a workbook-open hook, `{"type": "edit", "sheet": "<name>", "cell": "<A1>"}` during an after-cell-edit hook, or `null` during a manual run. |

### Value marshalling and errors

Parameters passed to `gridcraft.run` convert between Tiger values and `serde_json::Value`:

- `null`, `bool`, finite numbers, strings, lists, tuples, and string-keyed dictionaries convert cleanly in both directions. Whole finite numbers in `i64` range serialize as JSON integers so commands expecting integer indices or counts accept them.
- Non-finite numbers (`NaN`, `Infinity`), dictionaries with non-string keys, non-JSON Tiger objects (functions, classes, files), and containers nested past 64 levels (including cyclic lists or dictionaries) are rejected with a runtime error.
- Engine command errors are returned as catchable Tiger runtime errors (`try { gc.run(...); } catch (err) { print(err["message"]); }`). An uncaught error stops the script, rolls back the workbook, and returns a `ScriptFailure`.

## Entry points

`gridcraft-script` supports four execution models:

1. **One-shot (`run_script`)**: parses and runs top-level code in a fresh runtime, then optionally invokes a named entry function with positional JSON arguments (`ScriptOptions::with_entry` and `ScriptOptions::with_args`).
2. **Persistent (`TigerRuntime`)**: keeps the Tiger global environment alive across calls so a host can `load` a script once, inspect exports with `has_function` or `get`, invoke functions repeatedly with `call` or `call_tiger`, and clear script state with `reset` while keeping the `"gridcraft"` module registered.
3. **Background (`BackgroundRun` and `BackgroundEventRun`)**: snapshots the active workbook copy-on-write and executes a manual script or matching event handlers on a worker thread with a shared cancellation flag (`cancel`). Polling with `try_finish` (or `wait`) yields a result whose `apply` method adopts successful edits into the live `Session` (one undo step per mutating script) while leaving cancelled or failed runs free of side effects. (On `wasm32`, background runs fall back to synchronous execution.)
4. **Event dispatch (`run_event_handlers`)**: runs every stored script matching `TigerEvent::Open` or `TigerEvent::Edit { sheet, cell }` against a `Session`, returning an `EventRunSummary` with per-handler outcomes, failures, captured output, cancellation state, and re-entrancy status.

Top-level-only runs return `ScriptOutcome { output, return_value: None, changed }`. Invoking an entry function returns `return_value: Some(json_value)`.

## Undo grouping, rollback, and limits

Every run mirrors the macro engine's transaction model (`Session::group_begin`, `group_end`, and `group_rollback`):

- **Single undo step**: all workbook mutations made during a `run_script` (both top-level `load` and the optional entry call), or during one `TigerRuntime::load` or `TigerRuntime::call`, collapse into one undo step (`Run Tiger Script: <filename>`). View-only scripts (`changed == false`) do not push undo entries.
- **Atomic rollback**: any syntax error, uncaught runtime error, uncaught `throw`, step-limit breach, cancellation, or panic rolls back the undo group so the workbook, selection, dependency graph, and undo/redo stacks return to their starting state.
- **Step limit**: `ScriptOptions.max_steps` defaults to `DEFAULT_MAX_STEPS` (`1_000_000` Tiger VM instructions per `load` or `call`). Set `max_steps` to `0` to disable the step cap.
- **Cooperative cancellation**: pass an `Arc<AtomicBool>` via `ScriptOptions::with_cancel_flag` or `TigerRuntime::set_cancel_flag`. Setting the flag to `true` from another thread stops execution with `ScriptFailure.kind == "interrupted"` even when `max_steps` is `0`.
- **Output cap**: captured `print` output is capped at `MAX_OUTPUT_BYTES` (16 MiB per invocation). Output written before a failure is preserved on `ScriptFailure.output`.
- **Group-control commands denied**: `automate.stopAction` and `macro.debug` are refused inside Tiger scripts so a script cannot abort or replace its own undo group.

## File I/O and sandboxing

- **GridCraft engine commands**: every script invocation enters `gridcraft_engine::io::ScriptSandbox`, the same thread-local guard used by Automate scripts and non-permitted macro steps. Engine commands that call `io::read_file` or `io::write_file` (such as `file.open`, `file.save`, `file.exportCsv` with a `path`, or `data.fromTextCsv` with a `path`) are refused.
- **Tiger standard library**: `gridcraft-script` adds no host filesystem or network functions beyond Tiger's default embedding standard library (`tiger_evaluator::Embedder`). Because `Embedder` runs in-process on the host thread, Tiger's own `open` file built-ins and native `api` module keep Tiger's default behavior unless a caller isolates the process.
- **Tier 2 OS confinement (`crates/sandbox`)**: `crates/sandbox` confines untrusted helper processes using Landlock and seccomp on Linux and `sandbox-exec` on macOS (see [sandbox.md](sandbox.md)). In-process `gridcraft-script` runs directly inside the host process (Tier 1 limits: VM step budget, cancel flag, output cap, undo rollback, and `ScriptSandbox` for engine commands). Untrusted workbook scripts that require OS-level filesystem, process, and network isolation should be executed in a confined helper process launched through `gridcraft-sandbox`.

## Stored workbook scripts

Tiger scripts persist inside the workbook itself through GridCraft's hidden workbook-scope defined-name storage (`crates/engine/src/cmd/stash.rs`), reusing the same chunked string-literal mechanism as GridCraft macros (`_gc_tiger_<n>_<k>`).

- **Format**: each script is stored as versioned JSON (`v: 2`):
  `{"v": 2, "name": "...", "source": "...", "trigger": "manual"|"open"|"edit", "scope": {"sheet": "...", "range": "A1:C10"}}`, split into Excel-safe 255-character string literals and 8,192-character defined-name formulas with `hidden="1"`.
- **v1 migration**: existing `v: 1` records (`{"v": 1, "name": "...", "source": "..."}`) read cleanly as `trigger: "manual"` with `scope: None`. Saving updates the record to `v: 2`.
- **Compatibility**: stored scripts survive `.xlsx`, `.xlsm`, `.xltx`, `.xltm`, and GridCraft JSON save/reopen round trips, stay invisible in Name Manager, and remain intact when a workbook passes through applications that preserve unknown hidden defined names. VBA projects in `.xlsm` files are left untouched and are never executed.
- **Limits**: up to `100` Tiger scripts per workbook (`MAX_TIGER_SCRIPTS`), names up to `255` characters with no control characters or path separators (`/` or `\`), sheet scopes up to `255` characters with no control characters, and source up to `262,144` characters (`MAX_TIGER_SCRIPT_CHARS`, 256 KiB). Scripts written with a newer format version (`v > 2`) are kept unread with their names reserved so older builds never overwrite them.
- **Engine commands**:
  - `tiger.listScripts {}` → `[{name, v, bytes, lines, trigger, scope?}]`
  - `tiger.getScript {name}` → `{v, name, source, trigger, scope?}`
  - `tiger.saveScript {name, source, replace?, trigger?, scope?: {sheet?, range?}}` → `{name, v, bytes, lines, replaced, trigger, scope?}` (undoable; refuses overwriting an existing name unless `replace: true`; rejects unknown triggers, invalid A1 ranges, or scopes on non-`edit` triggers)
  - `tiger.deleteScript {name}` → `{name, deleted}` (undoable)
- **Rust helpers (`gridcraft-script`)**: `list_stored_scripts`, `load_stored_script`, `save_stored_script`, `save_stored_script_with_trigger`, `delete_stored_script`, `run_stored_script`, `run_event_handlers`, `evaluate_event_trust`, `has_event_handlers`, and `matching_scripts`.

## Event hooks (`open` and `edit`)

Stored scripts support three trigger modes:

- `manual` (default): runs only when invoked explicitly from the dialog, CLI, or Rust API.
- `open` (**Workbook open**): runs when a trusted workbook opens, or right after the user clicks **Run** on the open-time trust notice bar.
- `edit` (**After cell edit**): runs after a committed user cell edit matches the optional scope, once event handlers are allowed for that workbook.

### Scope matching rules

An `edit` hook accepts an optional `scope` with `sheet` and/or `range`:

- `sheet` matches the edited sheet name ASCII case-insensitively. Omitting `sheet` (or leaving it blank) matches any sheet.
- `range` accepts any A1 cell or range without a sheet prefix (`A1`, `B2:D10`, `$B$2:$D$10`, `A:C`, `2:5`) and is canonicalized on save. An edit matches when the edited cell falls inside the parsed `RangeRef`. Omitting `range` matches any cell on the sheet.
- Omitting both `sheet` and `range` matches any cell edit on any sheet.
- Supplying a scope for `manual` or `open` triggers is rejected with a validation error.
- For single-cell edits (in-cell entry, formula bar, `cell.set`), the event's `cell` is the edited cell. For multi-cell commands (`range.setValues`, fill, paste, clear), the event's `cell` is the top-left cell of the edited range (or active cell).

### Trust gate

Opening a workbook from disk (`Trust::FromFile`) never runs event scripts silently:

- If an opened workbook contains any `open` or `edit` script, its session trust starts as `Pending` (handlers blocked by default). A warning notice bar under the ribbon reports how many automatic scripts the workbook contains and offers **Run** and **Don't run** (dismissing the bar defaults to **Don't run**).
- While event scripts are pending or denied for a workbook, the status bar displays **Tiger event scripts disabled** (clicking it re-opens the prompt if you previously chose **Don't run**) and the Tiger Script dialog displays an inline notice with **Allow for session**.
- Neither `open` nor `edit` handlers run until you click **Run** for that document. Clicking **Run** remembers consent for that open document for the current session only and runs any `open` handlers immediately.
- Workbooks created locally in the current session (`Trust::Local`, such as **File → New** or samples) allow event scripts without a prompt. Workbooks opened from disk with no stored event scripts show no prompt on open; if you author and save an event script into that workbook during the session, it is allowed for the session (saving a script never overrides an explicit **Don't run** choice).
- VBA projects in `.xlsm` workbooks are never executed under any trust state.

### Recursion, undo, failure isolation, and coalescing

- **Recursion / re-entrancy guard**: `run_event_handlers` enforces `MAX_EVENT_DEPTH = 1`. Edits made by a hook (including writes inside its own watched range) run directly against the session and never re-trigger edit hooks.
- **Undo/redo rule**: `edit.undo` and `edit.redo` never fire `edit` hooks, so undoing a manual edit or a hook's edit does not re-trigger scripts. Formatting-only commands and saving/deleting scripts also do not fire `edit` hooks.
- **Per-handler undo groups**: each mutating handler runs in its own undo group (`Run Tiger Script: <name>.tg`). View-only handlers (`changed == false`) push no undo entry.
- **Failure isolation**: if one matching handler fails (syntax error, uncaught throw, runtime error, or step limit), its own edits roll back atomically while remaining matching handlers still execute. Callers receive every outcome and failure in `EventRunSummary`. In the desktop UI, a non-blocking warning notice bar reports the failure and offers **Undo** and **Open Script**.
- **Cancellation**: setting the cancel flag stops the current handler, rolls back its changes, and skips any remaining handlers.
- **Burst coalescing**: rapid user edits in the desktop UI (such as during a drag or multi-step sequence) coalesce while the UI is busy and fire the latest settled edit once idle, running off the UI thread through `BackgroundEventRun`.

### Runnable event-hook example

Save a scoped after-edit hook that stamps the edited cell into `D1`, then trigger it headlessly from the CLI:

```tiger
// watch_sales.tg
import * as gc from "gridcraft";

const ev = gc.event();
const value = gc.get_cell(ev["cell"], ev["sheet"]);
gc.run("cell.set", {"cell": "D1", "input": ev["sheet"] + "!" + ev["cell"] + "=" + str(value)});
print("Updated D1 after edit at " + ev["cell"]);
```

```sh
gridcraft-cli run --quiet --cmd 'cell.set={"cell":"B2","input":"150"}' --out sales.xlsx
gridcraft-cli tiger watch_sales.tg --in sales.xlsx --save-script WatchSales --trigger edit --scope-sheet Sheet1 --scope-range B1:B10 --out sales.xlsx --overwrite
gridcraft-cli tiger --in sales.xlsx --list-scripts
gridcraft-cli tiger --in sales.xlsx --run-handlers edit --event-cell B2 --out sales-out.xlsx --print A1:D2
```

## Desktop dialog

The desktop UI exposes Tiger scripting on the **Tiger** ribbon tab, placed right after **Automate** (`File / Home / ... / Automate / Tiger`).

- Clicking **Run Script** opens the **Tiger Script** popup dialog (`tigerScript`).
- A compact script manager row at the top of the dialog provides a **Saved** script picker (showing `[On open]` or `[After edit: ...]` tags beside automatic scripts), a **Name** field, **Save**, and **Delete**:
  - Selecting a saved script loads its source, trigger, and scope into the editor.
  - Below the manager row, a **Runs on** picker selects **Manual**, **Workbook open**, or **After cell edit**. Choosing **After cell edit** reveals optional **Sheet** and **Range** scope fields. Changing **Runs on** for an existing saved script saves the new trigger immediately.
  - Saving under a new name or updating the currently loaded script writes directly into the active workbook; targeting a different existing script prompts for inline overwrite confirmation before replacing it.
  - Deleting a saved script removes it immediately and offers a one-click **Restore deleted** action to restore the script together with its trigger and scope.
  - When a workbook has no stored scripts and the dialog opens empty, the editor is pre-filled with a starter script that imports `"gridcraft"`, writes `A1` and `A2`, and prints a summary. When a workbook already contains stored scripts, the first stored script loads automatically instead of the starter script.
- Clicking **Run** (or pressing `Ctrl+Enter` / `Cmd+Enter`) executes the editor source on a background worker thread against a copy-on-write snapshot of the active workbook through `gridcraft_script::BackgroundRun` with the default `1,000,000`-step VM limit (`DEFAULT_MAX_STEPS`), keeping the UI responsive. On completion, all workbook mutations adopt into the live session as one undoable step (`Run Tiger Script`) with existing undo history and other open workbooks intact.
- While a script or event batch is running, **Run** becomes **Stop**, the editor and script-manager controls (**Saved**, **Name**, **Save**, **Delete**, **Runs on**, **Sheet**, **Range**, **Clear**, and **Close**) are disabled, and closing the dialog (via **Close**, the title-bar close button, or `Escape`) is blocked until the run finishes or is stopped so no worker thread is orphaned.
- Clicking **Stop** (in the dialog or in the event-running notice bar) sets the cooperative cancellation flag so the Tiger VM stops promptly without waiting for the step limit. A stopped run leaves the live workbook unchanged, reports **Stopped — no changes applied**, and preserves any `print` output captured before the stop.
- Captured `print` output, any return value, and whether the workbook changed appear in the output pane below the editor, and a status line reports running, stopped, and completed runs as well as script saves and deletes. On error, all edits roll back atomically (the live workbook is never mutated) and the failure kind, source location, message, and any output captured before the error are shown in the dialog. Protected sheets, read-only opens, concurrent workbook edits during a run, and missing active workbooks are reported inline.

## CLI usage

Run a `.tg` script file, manage scripts stored inside a workbook, or opt in to running stored event handlers headlessly with `gridcraft-cli tiger`:

```sh
gridcraft-cli tiger summary.tg --in sales.xlsx --out sales-summary.xlsx --print A1:D5
gridcraft-cli tiger summary.tg --in sales.xlsx --save-script Summary --out sales.xlsx --overwrite
gridcraft-cli tiger on_open.tg --in sales.xlsx --save-script Boot --trigger open --out sales.xlsx --overwrite
gridcraft-cli tiger watch.tg --in sales.xlsx --save-script Watch --trigger edit --scope-sheet Sheet1 --scope-range B2:D20 --out sales.xlsx --overwrite
gridcraft-cli tiger --in sales.xlsx --list-scripts
gridcraft-cli tiger --in sales.xlsx --run-handlers open --out sales-initialized.xlsx
gridcraft-cli tiger --in sales.xlsx --run-handlers edit --event-cell B3 --out sales-updated.xlsx
gridcraft-cli tiger --in sales.xlsx --script Summary --entry summarize --arg 0.08 --out sales-summary.xlsx
gridcraft-cli tiger --in sales.xlsx --delete-script Summary --out sales.xlsx --overwrite
```

### Example script (`summary.tg`)

```tiger
import * as gc from "gridcraft";

function summarize(tax_rate) {
    gc.run("range.setValues", {
        "range": "A1:B3",
        "values": [
            ["Item", "Amount"],
            ["Widgets", 120],
            ["Gadgets", 80],
        ],
    });
    gc.run("cell.set", {"cell": "A4", "input": "Subtotal"});
    gc.run("cell.set", {"cell": "B4", "input": "=SUM(B2:B3)"});
    const subtotal = gc.get_cell("B4");
    const total = subtotal * (1 + tax_rate);
    gc.run("cell.set", {"cell": "A5", "input": "Total"});
    gc.run("cell.set", {"cell": "B5", "input": str(total)});
    gc.run("home.bold", {"range": "A1:B1"});
    gc.run("home.bold", {"range": "A5:B5"});
    print("sheet=" + gc.active_sheet() + " total=" + str(total));
    return {"subtotal": subtotal, "total": total};
}
```

Run it against a blank workbook and print the result:

```sh
gridcraft-cli tiger summary.tg --entry summarize --arg 0.08 --out summary.xlsx --print A1:B5
```

Flags supported by `gridcraft-cli tiger`:

- `--in FILE` or `--sample NAME`: starting workbook (defaults to a blank workbook).
- `--list-scripts` and `--json`: list Tiger scripts stored inside the workbook (plain `NAME\tTRIGGER` lines or JSON metadata including `trigger` and optional `scope`).
- `--script NAME`: run a stored Tiger script by name from the input workbook instead of a `.tg` file on disk.
- `--save-script NAME`, `--replace`, `--trigger manual|open|edit`, `--scope-sheet SHEET`, and `--scope-range RANGE`: save the given `.tg` file into the workbook under `NAME` without running it (`--replace` required to overwrite an existing name; `--scope-*` require `--trigger edit`).
- `--delete-script NAME`: remove a stored Tiger script from the workbook.
- `--run-handlers open|edit`, `--event-cell CELL`, and `--event-sheet SHEET`: opt-in flag (off by default) to execute matching stored event handlers headlessly before any explicit script (or standalone). `--event-cell` (default `A1`, accepts `Sheet!A1`) and `--event-sheet` (default active sheet) require `--run-handlers edit`.
- `--region TAG`: formatting and date-text region (defaults to `en-US`).
- `--entry FUNC` and repeatable `--arg JSON`: invoke a global Tiger function after top-level execution (requires a script file or `--script`).
- `--max-steps N`: override the VM step limit (`0` for unlimited).
- `--out FILE` and `--overwrite`: save the workbook when the command succeeds (`--overwrite` required to replace `--in`).
- `--print RANGE` (repeatable), `--sheet S`, `--formulas`, `--csv`: print ranges after the script succeeds.
- `--quiet`: omit the entry function's JSON return value (or saved/deleted script name) from stdout (captured `print` output still writes to stdout).

Exit codes follow [cli.md](cli.md): `0` on success, `1` on script, handler, or command failure (with `error: <origin>: <message>` on stderr and nothing saved to `--out`), and `2` on usage errors.
