//! Background Tiger script execution on a copy-on-write workbook snapshot.
//!
//! Runs a Tiger script off the UI thread against an isolated single-document snapshot of the
//! active workbook so the UI remains responsive and the live [`Session`] is never mutated while
//! the script executes. Setting the cancellation flag stops the Tiger VM cooperatively and leaves
//! the live workbook untouched. On success, [`BackgroundResult::apply`] folds the resulting
//! workbook state into the live [`Session`] as one undo step.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
#[cfg(not(target_arch = "wasm32"))]
use std::thread::JoinHandle;

use gridcraft_engine::model::Workbook;
use gridcraft_engine::{DocState, Selection, Session};

use crate::{EventRunSummary, ScriptFailure, ScriptOptions, ScriptOutcome, TigerEvent, default_undo_label, run_event_handlers, run_script};

/// Handle to a Tiger script running on a background worker thread.
///
/// Dropping a `BackgroundRun` sets its cancellation flag so the worker exits promptly instead of
/// leaking an orphaned loop.
pub struct BackgroundRun {
    cancel_flag: Arc<AtomicBool>,
    rx: Receiver<WorkerOutput>,
    #[cfg(not(target_arch = "wasm32"))]
    handle: Option<JoinHandle<()>>,
}

impl fmt::Debug for BackgroundRun {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackgroundRun").field("cancelling", &self.is_cancelling()).finish()
    }
}

impl Drop for BackgroundRun {
    fn drop(&mut self) {
        self.cancel_flag.store(true, Ordering::Release);
    }
}

/// Completed outcome of a [`BackgroundRun`], ready to be applied to the live [`Session`].
#[derive(Debug)]
pub struct BackgroundResult {
    output: WorkerOutput,
    cancelled_by_caller: bool,
}

#[derive(Debug)]
struct WorkerSuccess {
    outcome: ScriptOutcome,
    result_doc: Option<DocState>,
    target_uid: u64,
    start_revision: u64,
    undo_label: String,
}

#[derive(Debug)]
enum WorkerOutput {
    Ok(Box<WorkerSuccess>),
    Err(ScriptFailure),
}

impl BackgroundRun {
    /// Starts executing `source` in the background against a copy-on-write snapshot of `session`'s
    /// active workbook.
    pub fn start(session: &Session, source: impl Into<String>, filename: impl Into<String>, options: ScriptOptions) -> Result<Self, ScriptFailure> {
        Self::start_with_wake(session, source, filename, options, None)
    }

    /// Starts executing `source` in the background and invokes `wake` (when provided) right after
    /// the worker sends its final result so a UI event loop can repaint immediately.
    pub fn start_with_wake(
        session: &Session,
        source: impl Into<String>,
        filename: impl Into<String>,
        mut options: ScriptOptions,
        wake: Option<Box<dyn FnOnce() + Send>>,
    ) -> Result<Self, ScriptFailure> {
        if options.entry.is_none() && !options.args.is_empty() {
            return Err(ScriptFailure::host("script arguments were provided without an entry function name", String::new()));
        }
        let (worker_session, target_uid, start_revision) = snapshot_active_session(session)?;
        let cancel_flag = match options.cancel_flag.clone() {
            Some(flag) => flag,
            None => {
                let flag = Arc::new(AtomicBool::new(false));
                options.cancel_flag = Some(Arc::clone(&flag));
                flag
            }
        };
        let source = source.into();
        let filename = filename.into();
        let undo_label = options.undo_label.clone().unwrap_or_else(|| default_undo_label(&filename));
        let (tx, rx) = mpsc::channel();

        #[cfg(not(target_arch = "wasm32"))]
        let handle = {
            let spawn_result = std::thread::Builder::new().name("tiger-script".to_string()).spawn(move || {
                let output = execute_worker(worker_session, &source, &filename, &options, target_uid, start_revision, undo_label);
                let _ = tx.send(output);
                if let Some(wake) = wake {
                    wake();
                }
            });
            match spawn_result {
                Ok(handle) => Some(handle),
                Err(err) => return Err(ScriptFailure::host(format!("could not start Tiger script worker thread: {err}"), String::new())),
            }
        };

        #[cfg(target_arch = "wasm32")]
        {
            let output = execute_worker(worker_session, &source, &filename, &options, target_uid, start_revision, undo_label);
            let _ = tx.send(output);
            if let Some(wake) = wake {
                wake();
            }
        }

        Ok(Self {
            cancel_flag,
            rx,
            #[cfg(not(target_arch = "wasm32"))]
            handle,
        })
    }

    /// Requests cooperative cancellation of the running script.
    pub fn cancel(&self) {
        self.cancel_flag.store(true, Ordering::Release);
    }

    /// Reports whether cancellation has been requested.
    pub fn is_cancelling(&self) -> bool {
        self.cancel_flag.load(Ordering::Acquire)
    }

    /// Returns a handle to the shared cancellation flag.
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel_flag)
    }

    /// Non-blocking poll for completion. Returns `Some(result)` once the worker has finished.
    pub fn try_finish(&mut self) -> Option<BackgroundResult> {
        match self.rx.try_recv() {
            Ok(output) => {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    // Detach the already-finishing thread so the UI never blocks on join.
                    self.handle = None;
                }
                Some(BackgroundResult { output, cancelled_by_caller: self.is_cancelling() })
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    self.handle = None;
                }
                Some(BackgroundResult {
                    output: WorkerOutput::Err(ScriptFailure::host("Tiger script worker stopped unexpectedly", String::new())),
                    cancelled_by_caller: self.is_cancelling(),
                })
            }
        }
    }

    /// Blocks until the background run finishes and returns its result.
    pub fn wait(mut self) -> BackgroundResult {
        let output = match self.rx.recv() {
            Ok(output) => output,
            Err(_) => WorkerOutput::Err(ScriptFailure::host("Tiger script worker stopped unexpectedly", String::new())),
        };
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        BackgroundResult { output, cancelled_by_caller: self.is_cancelling() }
    }
}

impl BackgroundResult {
    /// Reports whether the run ended because cancellation was requested.
    pub fn is_cancelled(&self) -> bool {
        match &self.output {
            WorkerOutput::Err(failure) => failure.kind == "interrupted" || self.cancelled_by_caller,
            WorkerOutput::Ok(_) => self.cancelled_by_caller,
        }
    }

    /// Applies a successful background run to `session` as one undo step, or returns the script
    /// failure without mutating `session`.
    pub fn apply(self, session: &mut Session) -> Result<ScriptOutcome, ScriptFailure> {
        match self.output {
            WorkerOutput::Err(mut failure) => {
                if self.cancelled_by_caller && failure.kind != "interrupted" {
                    failure.kind = "interrupted".to_string();
                    failure.message = "execution interrupted".to_string();
                }
                Err(failure)
            }
            WorkerOutput::Ok(success) => {
                if self.cancelled_by_caller {
                    return Err(ScriptFailure {
                        message: "execution interrupted".to_string(),
                        kind: "interrupted".to_string(),
                        origin: String::new(),
                        value: None,
                        output: success.outcome.output,
                    });
                }
                adopt_success(session, *success)
            }
        }
    }
}

fn snapshot_active_session(live: &Session) -> Result<(Session, u64, u64), ScriptFailure> {
    let Some(doc) = live.active() else {
        return Err(ScriptFailure::host("No active workbook is open.", String::new()));
    };
    if live.in_group(doc.uid) {
        return Err(ScriptFailure::host("Cannot run a Tiger script while another action is in progress on this workbook.", String::new()));
    }

    let target_uid = doc.uid;
    let start_revision = doc.revision;

    // Clone the Workbook wrapper so the worker gets its own ActiveSheet atomics while sharing
    // every Arc<Sheet> and copy-on-write CellStore band until mutated. Undo and redo stacks are
    // intentionally omitted so memory stays bounded.
    let snap_wb = Arc::new((*doc.wb).clone());
    let snap_doc = DocState {
        wb: snap_wb,
        calc: doc.calc.clone(),
        selection: doc.selection.clone(),
        undo: Vec::new(),
        redo: Vec::new(),
        path: doc.path.clone(),
        saved: Arc::clone(&doc.saved),
        revision: doc.revision,
        uid: doc.uid,
        title: doc.title.clone(),
        sheet_selections: doc.sheet_selections.clone(),
        unlocked_ranges: doc.unlocked_ranges.clone(),
        content_kind: doc.content_kind,
        read_only_source: doc.read_only_source.clone(),
        scripts_trusted: doc.scripts_trusted,
        trust: doc.trust,
        touched: None,
        edits: None,
        go_to_recent: doc.go_to_recent.clone(),
        distinct_disclosed: doc.distinct_disclosed.clone(),
    };

    let mut worker = Session::new();
    worker.prefs = live.prefs.clone();
    worker.set_region_override(live.region());
    worker.clipboard = live.clipboard.clone();
    // Keep text_width unset so the worker never contends with UI font locks.
    worker.add_document(snap_doc);

    Ok((worker, target_uid, start_revision))
}

fn execute_worker(
    mut worker: Session,
    source: &str,
    filename: &str,
    options: &ScriptOptions,
    target_uid: u64,
    start_revision: u64,
    undo_label: String,
) -> WorkerOutput {
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_script(&mut worker, source, filename, options)));
    match run {
        Ok(Ok(outcome)) => {
            let result_doc = worker.document_index(target_uid).and_then(|idx| {
                // Take the updated document without carrying worker-side history snapshots back.
                let mut doc = worker.documents().get(idx)?.clone();
                doc.undo.clear();
                doc.redo.clear();
                Some(doc)
            });
            WorkerOutput::Ok(Box::new(WorkerSuccess { outcome, result_doc, target_uid, start_revision, undo_label }))
        }
        Ok(Err(failure)) => WorkerOutput::Err(failure),
        Err(payload) => {
            let detail = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "panic".to_string());
            WorkerOutput::Err(ScriptFailure::host(format!("Tiger script worker panicked: {detail}"), String::new()))
        }
    }
}

fn adopt_success(session: &mut Session, success: WorkerSuccess) -> Result<ScriptOutcome, ScriptFailure> {
    let WorkerSuccess { outcome, result_doc, target_uid, start_revision, undo_label } = success;
    let Some(doc_idx) = session.document_index(target_uid) else {
        return Err(ScriptFailure::host("The workbook was closed while the script was running; no changes were applied.", outcome.output));
    };
    let Some(live_doc) = session.documents().get(doc_idx) else {
        return Err(ScriptFailure::host("The workbook was closed while the script was running; no changes were applied.", outcome.output));
    };
    if live_doc.revision != start_revision {
        return Err(ScriptFailure::host("The workbook changed while the script was running; no changes were applied.", outcome.output));
    }
    if session.in_group(target_uid) {
        return Err(ScriptFailure::host("Another action is in progress on this workbook; no changes were applied.", outcome.output));
    }
    let Some(result_doc) = result_doc else {
        return Err(ScriptFailure::host("The script closed its workbook; background runs cannot close open workbooks.", outcome.output));
    };

    let prev_window = session.active_window();
    let switched = if session.active().map(|d| d.uid) != Some(target_uid) {
        let Some(target_win) = session.doc_window(target_uid) else {
            return Err(ScriptFailure::host("The workbook has no open window; no changes were applied.", outcome.output));
        };
        session.show_window(target_win);
        true
    } else {
        false
    };

    let apply_result = if outcome.changed {
        apply_mutated_doc(session, result_doc, &undo_label, &outcome.output)
    } else {
        apply_view_only(session, result_doc);
        Ok(false)
    };

    if switched && let Some(prev) = prev_window {
        session.show_window(prev);
    }

    let changed = apply_result?;
    Ok(ScriptOutcome { output: outcome.output, return_value: outcome.return_value, changed })
}

fn apply_mutated_doc(session: &mut Session, result_doc: DocState, undo_label: &str, output: &str) -> Result<bool, ScriptFailure> {
    let token = session.group_begin(undo_label).map_err(|e| ScriptFailure::host(e.to_string(), output.to_string()))?;
    if let Some(doc) = session.active_mut() {
        doc.wb = result_doc.wb;
        doc.calc = result_doc.calc;
        doc.selection = result_doc.selection;
        doc.sheet_selections = result_doc.sheet_selections;
        doc.unlocked_ranges = result_doc.unlocked_ranges;
        doc.go_to_recent = result_doc.go_to_recent;
        doc.distinct_disclosed = result_doc.distinct_disclosed;
    }
    session.group_end(token).map_err(|e| ScriptFailure::host(e.to_string(), output.to_string()))
}

fn apply_view_only(session: &mut Session, result_doc: DocState) {
    if let Some(doc) = session.active_mut() {
        let target_sheet = result_doc.wb.active_sheet();
        if target_sheet < doc.wb.sheets.len() {
            doc.wb.set_active_sheet(target_sheet);
        }
        doc.selection = result_doc.selection;
        doc.sheet_selections = result_doc.sheet_selections;
        doc.go_to_recent = result_doc.go_to_recent;
    }
}

/// Handle to one or more Tiger event handlers running on a background worker thread.
///
/// Mirrors [`BackgroundRun`]: executes matching handlers against a copy-on-write snapshot of the
/// active workbook so the UI stays responsive, supports cooperative cancellation via
/// [`Self::cancel`], and adopts each mutating handler into the live [`Session`] as its own undo
/// step when [`BackgroundEventResult::apply`] is called.
pub struct BackgroundEventRun {
    cancel_flag: Arc<AtomicBool>,
    rx: Receiver<EventWorkerOutput>,
    #[cfg(not(target_arch = "wasm32"))]
    handle: Option<JoinHandle<()>>,
}

impl fmt::Debug for BackgroundEventRun {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackgroundEventRun").field("cancelling", &self.is_cancelling()).finish()
    }
}

impl Drop for BackgroundEventRun {
    fn drop(&mut self) {
        self.cancel_flag.store(true, Ordering::Release);
    }
}

/// Completed outcome of a [`BackgroundEventRun`], ready to be applied to the live [`Session`].
#[derive(Debug)]
pub struct BackgroundEventResult {
    output: EventWorkerOutput,
    cancelled_by_caller: bool,
}

#[derive(Debug)]
struct HandlerUndoStep {
    label: String,
    wb_after: Arc<Workbook>,
    selection_after: Selection,
}

#[derive(Debug)]
struct EventWorkerSuccess {
    summary: EventRunSummary,
    result_doc: Option<DocState>,
    undo_steps: Vec<HandlerUndoStep>,
    target_uid: u64,
    start_revision: u64,
}

#[derive(Debug)]
enum EventWorkerOutput {
    Ok(Box<EventWorkerSuccess>),
    Err(ScriptFailure),
}

impl BackgroundEventRun {
    /// Starts executing stored Tiger handlers matching `event` on a background worker thread.
    pub fn start(session: &Session, event: TigerEvent, options: ScriptOptions) -> Result<Self, ScriptFailure> {
        Self::start_with_wake(session, event, options, None)
    }

    /// Starts executing stored Tiger handlers matching `event` on a background worker thread and
    /// invokes `wake` right after the worker posts its result.
    pub fn start_with_wake(
        session: &Session,
        event: TigerEvent,
        mut options: ScriptOptions,
        wake: Option<Box<dyn FnOnce() + Send>>,
    ) -> Result<Self, ScriptFailure> {
        let (worker_session, target_uid, start_revision) = snapshot_active_session(session)?;
        let cancel_flag = match options.cancel_flag.clone() {
            Some(flag) => flag,
            None => {
                let flag = Arc::new(AtomicBool::new(false));
                options.cancel_flag = Some(Arc::clone(&flag));
                flag
            }
        };
        let (tx, rx) = mpsc::channel();

        #[cfg(not(target_arch = "wasm32"))]
        let handle = {
            let spawn_result = std::thread::Builder::new().name("tiger-event".to_string()).spawn(move || {
                let output = execute_event_worker(worker_session, &event, &options, target_uid, start_revision);
                let _ = tx.send(output);
                if let Some(wake) = wake {
                    wake();
                }
            });
            match spawn_result {
                Ok(handle) => Some(handle),
                Err(err) => return Err(ScriptFailure::host(format!("could not start Tiger event worker thread: {err}"), String::new())),
            }
        };

        #[cfg(target_arch = "wasm32")]
        {
            let output = execute_event_worker(worker_session, &event, &options, target_uid, start_revision);
            let _ = tx.send(output);
            if let Some(wake) = wake {
                wake();
            }
        }

        Ok(Self {
            cancel_flag,
            rx,
            #[cfg(not(target_arch = "wasm32"))]
            handle,
        })
    }

    /// Requests cooperative cancellation of the running event handlers.
    pub fn cancel(&self) {
        self.cancel_flag.store(true, Ordering::Release);
    }

    /// Reports whether cancellation has been requested.
    pub fn is_cancelling(&self) -> bool {
        self.cancel_flag.load(Ordering::Acquire)
    }

    /// Returns a handle to the shared cancellation flag.
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel_flag)
    }

    /// Non-blocking poll for completion.
    pub fn try_finish(&mut self) -> Option<BackgroundEventResult> {
        match self.rx.try_recv() {
            Ok(output) => {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    self.handle = None;
                }
                Some(BackgroundEventResult { output, cancelled_by_caller: self.is_cancelling() })
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    self.handle = None;
                }
                Some(BackgroundEventResult {
                    output: EventWorkerOutput::Err(ScriptFailure::host("Tiger event worker stopped unexpectedly", String::new())),
                    cancelled_by_caller: self.is_cancelling(),
                })
            }
        }
    }

    /// Blocks until the background event run finishes.
    pub fn wait(mut self) -> BackgroundEventResult {
        let output = match self.rx.recv() {
            Ok(output) => output,
            Err(_) => EventWorkerOutput::Err(ScriptFailure::host("Tiger event worker stopped unexpectedly", String::new())),
        };
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        BackgroundEventResult { output, cancelled_by_caller: self.is_cancelling() }
    }
}

impl BackgroundEventResult {
    /// Reports whether the event run ended due to cancellation.
    pub fn is_cancelled(&self) -> bool {
        match &self.output {
            EventWorkerOutput::Ok(success) => success.summary.cancelled || self.cancelled_by_caller,
            EventWorkerOutput::Err(failure) => failure.kind == "interrupted" || self.cancelled_by_caller,
        }
    }

    /// Adopts each mutating handler from a completed event run into `session` as its own undo
    /// step. Cancelled runs leave the live workbook completely unchanged.
    pub fn apply(self, session: &mut Session) -> Result<EventRunSummary, ScriptFailure> {
        match self.output {
            EventWorkerOutput::Err(mut failure) => {
                if self.cancelled_by_caller && failure.kind != "interrupted" {
                    failure.kind = "interrupted".to_string();
                    failure.message = "execution interrupted".to_string();
                }
                Err(failure)
            }
            EventWorkerOutput::Ok(mut success) => {
                if self.cancelled_by_caller || success.summary.cancelled {
                    success.summary.cancelled = true;
                    success.summary.any_changed = false;
                    return Ok(success.summary);
                }
                adopt_event_success(session, *success)
            }
        }
    }
}

fn execute_event_worker(mut worker: Session, event: &TigerEvent, options: &ScriptOptions, target_uid: u64, start_revision: u64) -> EventWorkerOutput {
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_event_handlers(&mut worker, event, options)));
    match run {
        Ok(summary) => {
            let mut undo_steps = Vec::new();
            let result_doc = worker.document_index(target_uid).and_then(|idx| {
                let mut doc = worker.documents().get(idx)?.clone();
                let worker_undo = std::mem::take(&mut doc.undo);
                doc.redo.clear();
                for i in 0..worker_undo.len() {
                    let label = worker_undo[i].label.clone();
                    let (wb_after, selection_after) = if i + 1 < worker_undo.len() {
                        (Arc::clone(&worker_undo[i + 1].wb), worker_undo[i + 1].selection.clone())
                    } else {
                        (Arc::clone(&doc.wb), doc.selection.clone())
                    };
                    undo_steps.push(HandlerUndoStep { label, wb_after, selection_after });
                }
                Some(doc)
            });
            EventWorkerOutput::Ok(Box::new(EventWorkerSuccess { summary, result_doc, undo_steps, target_uid, start_revision }))
        }
        Err(payload) => {
            let detail = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "panic".to_string());
            EventWorkerOutput::Err(ScriptFailure::host(format!("Tiger event worker panicked: {detail}"), String::new()))
        }
    }
}

fn adopt_event_success(session: &mut Session, success: EventWorkerSuccess) -> Result<EventRunSummary, ScriptFailure> {
    let EventWorkerSuccess { mut summary, result_doc, undo_steps, target_uid, start_revision } = success;
    let combined_output = summary.combined_output();
    let Some(doc_idx) = session.document_index(target_uid) else {
        return Err(ScriptFailure::host(
            "The workbook was closed while the Tiger event script was running; no changes were applied.",
            combined_output,
        ));
    };
    let Some(live_doc) = session.documents().get(doc_idx) else {
        return Err(ScriptFailure::host(
            "The workbook was closed while the Tiger event script was running; no changes were applied.",
            combined_output,
        ));
    };
    if live_doc.revision != start_revision {
        return Err(ScriptFailure::host("The workbook changed while the Tiger event script was running; no changes were applied.", combined_output));
    }
    if session.in_group(target_uid) {
        return Err(ScriptFailure::host("Another action is in progress on this workbook; no changes were applied.", combined_output));
    }
    let Some(result_doc) = result_doc else {
        return Err(ScriptFailure::host("The Tiger event script closed its workbook; background runs cannot close open workbooks.", combined_output));
    };

    let prev_window = session.active_window();
    let switched = if session.active().map(|d| d.uid) != Some(target_uid) {
        let Some(target_win) = session.doc_window(target_uid) else {
            return Err(ScriptFailure::host("The workbook has no open window; no changes were applied.", combined_output));
        };
        session.show_window(target_win);
        true
    } else {
        false
    };

    let apply_result = if summary.any_changed && !undo_steps.is_empty() {
        apply_event_steps(session, result_doc, undo_steps, &combined_output)
    } else {
        apply_view_only(session, result_doc);
        Ok(false)
    };

    if switched && let Some(prev) = prev_window {
        session.show_window(prev);
    }

    summary.any_changed = apply_result?;
    Ok(summary)
}

fn apply_event_steps(session: &mut Session, result_doc: DocState, undo_steps: Vec<HandlerUndoStep>, output: &str) -> Result<bool, ScriptFailure> {
    let total = undo_steps.len();
    let mut any_changed = false;
    for (idx, step) in undo_steps.into_iter().enumerate() {
        let is_last = idx + 1 == total;
        let token = session.group_begin(&step.label).map_err(|e| ScriptFailure::host(e.to_string(), output.to_string()))?;
        if let Some(doc) = session.active_mut() {
            if is_last {
                doc.wb = result_doc.wb.clone();
                doc.calc = result_doc.calc.clone();
                doc.selection = result_doc.selection.clone();
                doc.sheet_selections = result_doc.sheet_selections.clone();
                doc.unlocked_ranges = result_doc.unlocked_ranges.clone();
                doc.go_to_recent = result_doc.go_to_recent.clone();
                doc.distinct_disclosed = result_doc.distinct_disclosed.clone();
            } else {
                doc.wb = step.wb_after;
                doc.selection = step.selection_after;
            }
        }
        let changed = session.group_end(token).map_err(|e| ScriptFailure::host(e.to_string(), output.to_string()))?;
        any_changed |= changed;
    }
    Ok(any_changed)
}
