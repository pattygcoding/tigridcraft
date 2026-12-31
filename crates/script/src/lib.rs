//! In-process Tiger scripting runtime for GridCraft.
//!
//! Scripts import the native `"gridcraft"` host module (`import * as gc from "gridcraft";`)
//! and drive the workbook through the existing [`gridcraft_engine::Session`] command registry.
//!
//! ## Undo grouping, rollback, and sandboxing
//!
//! - Every top-level run ([`run_script`], [`TigerRuntime::load`], [`TigerRuntime::call`])
//!   wraps workbook mutations in a single [`Session::group_begin`] / [`Session::group_end`]
//!   undo step. If the script fails (syntax error, uncaught runtime error or `throw`,
//!   step limit, or cancellation), the undo group is rolled back via
//!   [`Session::group_rollback`] so the workbook stays unchanged.
//! - Engine commands run inside [`gridcraft_engine::io::ScriptSandbox`], so GridCraft
//!   commands cannot read or write host files on disk during a script run.
//! - Tiger's own standard library is left at its default embedding posture: no extra
//!   filesystem or network capabilities are added by this crate. For untrusted code that
//!   requires OS-level confinement (Tier 2), pair execution with `gridcraft-sandbox`
//!   (Landlock + seccomp on Linux, `sandbox-exec` on macOS).
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
#![forbid(unsafe_code)]

mod bridge;
mod convert;
mod events;
mod runner;
mod storage;

use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use gridcraft_engine::Session;
use serde::Serialize;
use serde_json::Value as Json;
use tiger_evaluator::{Embedder, ScriptError as TigerScriptError};

pub use bridge::MAX_OUTPUT_BYTES;
pub use convert::{MAX_VALUE_DEPTH, json_to_tiger, tiger_to_json};
pub use events::{
    EventRunSummary, EventTrustDecision, EventTrustState, HandlerRunReport, MAX_EVENT_DEPTH, current_event_depth, evaluate_event_trust,
    is_event_handler_active, run_event_handlers,
};
pub use runner::{BackgroundEventResult, BackgroundEventRun, BackgroundResult, BackgroundRun};
pub use storage::{
    MAX_TIGER_SCOPE_SHEET, MAX_TIGER_SCRIPT_CHARS, MAX_TIGER_SCRIPT_NAME, MAX_TIGER_SCRIPTS, StoredTigerScript, StoredTigerScriptSummary,
    TIGER_SCRIPT_VERSION, TigerEvent, TigerTrigger, TigerTriggerScope, check_script_name, check_script_source, check_trigger_scope,
    delete_stored_script, event_handler_counts, format_trigger_summary, has_event_handlers, list_stored_scripts, load_stored_script,
    matching_scripts, run_stored_script, save_stored_script, save_stored_script_with_trigger, stored_script_filename,
};
pub use tiger_evaluator::{Keyword, Keywords, Value as TigerValue, keywords};

use bridge::{OutputBuffer, SessionGuard, SessionSlot, register_gridcraft_module};
use convert::tiger_to_json_lossy;

/// Default per-invocation Tiger VM step limit.
///
/// Mirrors Tiger's built-in default (1,000,000 VM instructions per `load` or `call`),
/// stopping runaway loops in milliseconds while allowing scripts to iterate over
/// thousands of spreadsheet cells. Set `max_steps` to `0` for unlimited execution.
pub const DEFAULT_MAX_STEPS: u64 = 1_000_000;

/// Configuration for running a Tiger script against a GridCraft [`Session`].
#[derive(Clone, Debug)]
pub struct ScriptOptions {
    /// Maximum Tiger VM steps per `load` or `call` invocation (`0` disables the limit).
    pub max_steps: u64,
    /// Optional cooperative cancellation flag checked from another thread.
    pub cancel_flag: Option<Arc<AtomicBool>>,
    /// Optional entry function name to invoke after top-level `load` completes.
    pub entry: Option<String>,
    /// Positional JSON arguments passed to `entry` when `entry` is `Some(_)`.
    pub args: Vec<Json>,
    /// Optional label recorded on the single undo step when the workbook changes.
    pub undo_label: Option<String>,
}

impl Default for ScriptOptions {
    fn default() -> Self {
        Self { max_steps: DEFAULT_MAX_STEPS, cancel_flag: None, entry: None, args: Vec::new(), undo_label: None }
    }
}

impl ScriptOptions {
    /// Sets the per-invocation step limit (`0` = unlimited).
    pub fn with_max_steps(mut self, max_steps: u64) -> Self {
        self.max_steps = max_steps;
        self
    }

    /// Attaches a cross-thread cancellation flag.
    pub fn with_cancel_flag(mut self, flag: Arc<AtomicBool>) -> Self {
        self.cancel_flag = Some(flag);
        self
    }

    /// Names a global Tiger function to invoke after loading the script.
    pub fn with_entry(mut self, name: impl Into<String>) -> Self {
        self.entry = Some(name.into());
        self
    }

    /// Sets positional JSON arguments passed to the entry function.
    pub fn with_args(mut self, args: Vec<Json>) -> Self {
        self.args = args;
        self
    }

    /// Overrides the undo-history label for this run.
    pub fn with_undo_label(mut self, label: impl Into<String>) -> Self {
        self.undo_label = Some(label.into());
        self
    }
}

/// The successful outcome of a Tiger script run.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptOutcome {
    /// Captured standard output written by Tiger `print(...)` calls.
    pub output: String,
    /// Return value of the invoked entry function (`None` for top-level-only runs).
    pub return_value: Option<Json>,
    /// Whether the script modified the active workbook.
    pub changed: bool,
}

/// A structured failure from loading or running a Tiger script.
///
/// Mirrors [`tiger_evaluator::ScriptError`] (`message`, `kind`, `origin`, `value`)
/// while remaining `Send + Sync + Serialize` for CLI, automation, and UI callers.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ScriptFailure {
    /// Bare diagnostic text.
    pub message: String,
    /// Tiger error category (`"syntax error"`, `"throw"`, `"step limit"`, `"interrupted"`,
    /// `"undefined name"`, `"runtime error"`, etc.) or `"host error"` for host-side failures.
    pub kind: String,
    /// Source location (`file:line:column`) when available.
    pub origin: String,
    /// Thrown value (or exit status) converted to JSON when present.
    pub value: Option<Box<Json>>,
    /// Captured `print` output produced before the failure occurred.
    pub output: String,
}

impl ScriptFailure {
    fn from_tiger(error: TigerScriptError, output: String) -> Self {
        let value = error.value.as_ref().map(|v| Box::new(tiger_to_json_lossy(v)));
        Self { message: error.message, kind: error.kind, origin: error.origin, value, output }
    }

    pub(crate) fn host(message: impl Into<String>, output: String) -> Self {
        Self { message: message.into(), kind: "host error".to_string(), origin: String::new(), value: None, output }
    }

    /// Returns the thrown value (or exit status) as a JSON reference, when present.
    pub fn value(&self) -> Option<&Json> {
        self.value.as_deref()
    }
}

impl fmt::Display for ScriptFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.origin.is_empty() { write!(f, "{}", self.message) } else { write!(f, "{}: {}", self.origin, self.message) }
    }
}

impl std::error::Error for ScriptFailure {}

/// Persistent single-threaded Tiger runtime bridged to GridCraft.
///
/// Create once, [`load`](Self::load) one or more scripts, and invoke exported
/// Tiger functions repeatedly with [`call`](Self::call) or [`call_tiger`](Self::call_tiger).
/// Each invocation borrows `&mut Session` only for the duration of the call and
/// groups workbook edits into one rollback-safe undo step.
pub struct TigerRuntime {
    embedder: Embedder,
    session_slot: SessionSlot,
    output: OutputBuffer,
}

impl TigerRuntime {
    /// Builds a runtime configured from `options` with the `"gridcraft"` host module registered.
    pub fn new(options: &ScriptOptions) -> Result<Self, ScriptFailure> {
        let output = OutputBuffer::default();
        let mut embedder = Embedder::new(output.writer());
        embedder.set_max_steps(options.max_steps);
        if let Some(flag) = &options.cancel_flag {
            embedder.set_cancel_flag(Arc::clone(flag));
        }
        let session_slot: SessionSlot = Rc::new(RefCell::new(None));
        register_gridcraft_module(&mut embedder, &session_slot).map_err(|msg| ScriptFailure::host(msg, String::new()))?;
        Ok(Self { embedder, session_slot, output })
    }

    /// Parses and runs top-level Tiger source in the persistent global scope.
    pub fn load(&mut self, session: &mut Session, source: &str, filename: &str) -> Result<ScriptOutcome, ScriptFailure> {
        let label = default_undo_label(filename);
        self.run_transaction(session, &label, |embedder| {
            embedder.load(source, filename)?;
            Ok(None)
        })
    }

    /// Invokes a global Tiger function with JSON arguments.
    pub fn call(&mut self, session: &mut Session, name: &str, args: &[Json]) -> Result<ScriptOutcome, ScriptFailure> {
        let tiger_args: Vec<TigerValue> = args.iter().map(json_to_tiger).collect();
        self.call_tiger(session, name, &tiger_args, &[])
    }

    /// Invokes a global Tiger function with native Tiger positional and keyword arguments.
    pub fn call_tiger(
        &mut self,
        session: &mut Session,
        name: &str,
        args: &[TigerValue],
        keywords: &[Keyword],
    ) -> Result<ScriptOutcome, ScriptFailure> {
        let label = format!("Run Tiger Function: {name}");
        self.run_transaction(session, &label, |embedder| {
            let value = embedder.call_with_keywords(name, args, keywords)?;
            Ok(Some(tiger_to_json_lossy(&value)))
        })
    }

    /// Loads `source` and, when `options.entry` is set, invokes that entry function
    /// inside one shared undo group so an error during either phase rolls back everything.
    pub fn load_and_call(
        &mut self,
        session: &mut Session,
        source: &str,
        filename: &str,
        options: &ScriptOptions,
    ) -> Result<ScriptOutcome, ScriptFailure> {
        if options.entry.is_none() && !options.args.is_empty() {
            return Err(ScriptFailure::host("script arguments were provided without an entry function name", String::new()));
        }
        let label = options.undo_label.clone().unwrap_or_else(|| default_undo_label(filename));
        let tiger_args: Vec<TigerValue> = options.args.iter().map(json_to_tiger).collect();
        let entry = options.entry.as_deref();
        self.run_transaction(session, &label, |embedder| {
            embedder.load(source, filename)?;
            match entry {
                Some(func_name) => {
                    let value = embedder.call(func_name, &tiger_args)?;
                    Ok(Some(tiger_to_json_lossy(&value)))
                }
                None => Ok(None),
            }
        })
    }

    /// Reports whether `name` is bound in the script or host scope to a callable function.
    pub fn has_function(&self, name: &str) -> bool {
        self.embedder.has_function(name)
    }

    /// Reads a global or host binding by name, if present.
    pub fn get(&self, name: &str) -> Option<TigerValue> {
        self.embedder.get(name)
    }

    /// Clears user-defined globals, functions, classes, and cached modules while
    /// keeping the `"gridcraft"` host module registered.
    pub fn reset(&mut self) {
        self.embedder.reset();
    }

    /// Updates the per-invocation step limit (`0` disables the limit).
    pub fn set_max_steps(&mut self, max_steps: u64) {
        self.embedder.set_max_steps(max_steps);
    }

    /// Returns the configured per-invocation step limit.
    pub fn max_steps(&self) -> u64 {
        self.embedder.max_steps()
    }

    /// Installs a cross-thread cooperative cancellation flag.
    pub fn set_cancel_flag(&mut self, flag: Arc<AtomicBool>) {
        self.embedder.set_cancel_flag(flag);
    }

    /// Removes any installed cancellation flag.
    pub fn clear_cancel_flag(&mut self) {
        self.embedder.clear_cancel_flag();
    }

    fn run_transaction(
        &mut self,
        session: &mut Session,
        undo_label: &str,
        op: impl FnOnce(&mut Embedder) -> Result<Option<Json>, TigerScriptError>,
    ) -> Result<ScriptOutcome, ScriptFailure> {
        let tx = begin_transaction(session, undo_label)?;
        self.output.clear();
        let outcome = {
            let _sandbox = gridcraft_engine::io::ScriptSandbox::enter();
            let _guard = SessionGuard::attach(session, &self.session_slot);
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| op(&mut self.embedder)))
        };
        let output = self.output.take_string();
        match outcome {
            Ok(Ok(return_value)) => {
                let changed = commit_transaction(session, tx, &output)?;
                Ok(ScriptOutcome { output, return_value, changed })
            }
            Ok(Err(error)) => {
                rollback_transaction(session, tx);
                Err(ScriptFailure::from_tiger(error, output))
            }
            Err(panic_payload) => {
                rollback_transaction(session, tx);
                std::panic::resume_unwind(panic_payload);
            }
        }
    }
}

/// Loads and runs a Tiger script once against `session` using a fresh [`TigerRuntime`].
///
/// Top-level statements execute immediately. When `options.entry` is `Some(name)`,
/// that function is then called with `options.args`. All workbook changes collapse
/// into one undo step, and any error rolls the workbook back to its starting state.
pub fn run_script(session: &mut Session, source: &str, filename: &str, options: &ScriptOptions) -> Result<ScriptOutcome, ScriptFailure> {
    if options.entry.is_none() && !options.args.is_empty() {
        return Err(ScriptFailure::host("script arguments were provided without an entry function name", String::new()));
    }
    let mut runtime = TigerRuntime::new(options)?;
    runtime.load_and_call(session, source, filename, options)
}

pub(crate) fn default_undo_label(filename: &str) -> String {
    if filename.is_empty() { "Run Tiger Script".to_string() } else { format!("Run Tiger Script: {filename}") }
}

struct Transaction {
    token: gridcraft_engine::GroupToken,
    doc_uid: u64,
    was_clean: bool,
}

fn begin_transaction(session: &mut Session, label: &str) -> Result<Option<Transaction>, ScriptFailure> {
    let Some(doc) = session.active() else {
        return Ok(None);
    };
    let doc_uid = doc.uid;
    let was_clean = !doc.is_dirty();
    let token = session.group_begin(label).map_err(|e| ScriptFailure::host(e.to_string(), String::new()))?;
    Ok(Some(Transaction { token, doc_uid, was_clean }))
}

fn commit_transaction(session: &mut Session, tx: Option<Transaction>, output: &str) -> Result<bool, ScriptFailure> {
    let Some(tx) = tx else {
        return Ok(false);
    };
    match session.group_end(tx.token) {
        Ok(changed) => Ok(changed),
        Err(_) if !session.documents().iter().any(|d| d.uid == tx.doc_uid) => Ok(true),
        Err(e) => Err(ScriptFailure::host(e.to_string(), output.to_string())),
    }
}

fn rollback_transaction(session: &mut Session, tx: Option<Transaction>) {
    let Some(tx) = tx else {
        return;
    };
    let _ = session.group_rollback(tx.token);
    if tx.was_clean
        && let Some(doc) = session.active_mut().filter(|d| d.uid == tx.doc_uid)
    {
        doc.saved = Arc::clone(&doc.wb);
    }
}
