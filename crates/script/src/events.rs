//! Event-handler execution, recursion/re-entrancy guarding, and trust-gate policy for stored
//! Tiger workbook scripts (`open` and `edit` triggers).

use std::cell::Cell;
use std::sync::atomic::Ordering;

use gridcraft_engine::{Session, Trust};
use serde::Serialize;

use crate::bridge::EventContextGuard;
use crate::{ScriptFailure, ScriptOptions, ScriptOutcome, TigerEvent, TigerTrigger, matching_scripts, run_script, stored_script_filename};

/// Maximum nested event-handler execution depth allowed on a thread (`1` = no re-entrant hook
/// invocation while another event handler is executing).
pub const MAX_EVENT_DEPTH: u32 = 1;

thread_local! {
    static EVENT_DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// RAII depth guard ensuring event-handler execution cannot re-enter recursively (including across
/// panics).
pub(crate) struct EventDepthGuard {
    active: bool,
}

impl EventDepthGuard {
    pub(crate) fn try_enter() -> Option<Self> {
        EVENT_DEPTH.with(|depth| {
            let current = depth.get();
            if current >= MAX_EVENT_DEPTH {
                return None;
            }
            depth.set(current + 1);
            Some(Self { active: true })
        })
    }
}

impl Drop for EventDepthGuard {
    fn drop(&mut self) {
        if self.active {
            EVENT_DEPTH.with(|depth| {
                depth.set(depth.get().saturating_sub(1));
            });
        }
    }
}

/// Reports whether a Tiger event handler is currently executing on this thread.
pub fn is_event_handler_active() -> bool {
    EVENT_DEPTH.with(|depth| depth.get() > 0)
}

/// Returns the current nested Tiger event-handler depth on this thread (`0` when idle).
pub fn current_event_depth() -> u32 {
    EVENT_DEPTH.with(Cell::get)
}

/// Per-document session consent for automatic Tiger event handlers (`open` / `edit`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventTrustState {
    /// Opened from a file containing event scripts and not yet decided this session.
    Pending,
    /// Explicitly allowed by the user for this session (or created locally in this session).
    Allowed,
    /// Declined by the user for this session; automatic handlers stay disabled.
    Denied,
}

/// Policy decision returned by [`evaluate_event_trust`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventTrustDecision {
    /// No matching stored event handlers exist in the workbook.
    NoHandlers,
    /// Automatic handlers are allowed for this document and may run.
    Run,
    /// Workbook is untrusted and undecided; ask the user before running any handlers.
    Prompt,
    /// User declined automatic handlers for this document for this session.
    Disabled,
}

/// Decides whether automatic Tiger event handlers may run for a document given its provenance
/// (`doc_trust`), any session-scoped user decision (`session_state`), and whether matching
/// handlers exist.
///
/// Policy:
/// - If there are no matching handlers, returns [`EventTrustDecision::NoHandlers`].
/// - An explicit session decision (`Allowed`, `Denied`, `Pending`) always governs.
/// - Without an explicit session override, workbooks created locally in this session
///   ([`Trust::Local`]) return [`EventTrustDecision::Run`], while workbooks opened from files
///   ([`Trust::FromFile`]) return [`EventTrustDecision::Prompt`] so untrusted files never execute
///   code silently.
pub fn evaluate_event_trust(doc_trust: Trust, session_state: Option<EventTrustState>, has_matching_handlers: bool) -> EventTrustDecision {
    if !has_matching_handlers {
        return EventTrustDecision::NoHandlers;
    }
    match session_state {
        Some(EventTrustState::Allowed) => EventTrustDecision::Run,
        Some(EventTrustState::Denied) => EventTrustDecision::Disabled,
        Some(EventTrustState::Pending) => EventTrustDecision::Prompt,
        None => {
            if doc_trust.allows_code() {
                EventTrustDecision::Run
            } else {
                EventTrustDecision::Prompt
            }
        }
    }
}

/// Result of running one matching stored Tiger event handler.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HandlerRunReport {
    pub name: String,
    pub trigger: TigerTrigger,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<ScriptOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<ScriptFailure>,
}

/// Aggregate result of running all stored Tiger scripts matching a [`TigerEvent`].
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventRunSummary {
    /// Per-handler reports in execution order.
    pub reports: Vec<HandlerRunReport>,
    /// Whether at least one handler modified the workbook.
    pub any_changed: bool,
    /// Whether execution stopped early because the cancellation flag was set.
    pub cancelled: bool,
    /// Whether execution was skipped by the re-entrancy/recursion guard.
    pub skipped_reentrant: bool,
}

impl EventRunSummary {
    /// Total handlers that executed (or attempted execution before cancel).
    pub fn matched(&self) -> usize {
        self.reports.len()
    }

    /// Number of handlers that completed without error.
    pub fn succeeded(&self) -> usize {
        self.reports.iter().filter(|r| r.outcome.is_some()).count()
    }

    /// Number of handlers that failed (including an interrupted handler if cancelled mid-run).
    pub fn failed(&self) -> usize {
        self.reports.iter().filter(|r| r.failure.is_some()).count()
    }

    /// Iterator over `(script_name, failure)` for every failed handler.
    pub fn failures(&self) -> impl Iterator<Item = (&str, &ScriptFailure)> {
        self.reports.iter().filter_map(|r| r.failure.as_ref().map(|f| (r.name.as_str(), f)))
    }

    /// Concatenates captured `print` output from all handlers in execution order.
    pub fn combined_output(&self) -> String {
        let mut out = String::new();
        for report in &self.reports {
            if let Some(outcome) = &report.outcome {
                out.push_str(&outcome.output);
            } else if let Some(failure) = &report.failure {
                out.push_str(&failure.output);
            }
        }
        out
    }

    /// Returns `true` when no handler failed and execution was not cancelled.
    pub fn is_ok(&self) -> bool {
        !self.cancelled && self.failed() == 0
    }
}

/// Runs every stored Tiger script in `session`'s active workbook whose trigger and scope match
/// `event`.
///
/// Semantics:
/// - **Re-entrancy / recursion guard**: if an event handler is already executing on this thread
///   (`depth >= MAX_EVENT_DEPTH`), returns immediately with `skipped_reentrant: true`.
/// - **Per-handler undo group**: each matching script runs in its own undo group using the
///   existing label style (`Run Tiger Script: <name>.tg`). View-only handlers (`changed == false`)
///   push no undo entry.
/// - **Error isolation**: if a handler fails (syntax error, runtime error, uncaught throw, step
///   limit), its own edits roll back atomically, the failure is recorded in the summary, and
///   remaining matching handlers still run.
/// - **Cancellation**: checking `options.cancel_flag` before each handler and inside the Tiger VM
///   stops remaining handlers immediately and marks `summary.cancelled = true`.
pub fn run_event_handlers(session: &mut Session, event: &TigerEvent, options: &ScriptOptions) -> EventRunSummary {
    let Some(_depth_guard) = EventDepthGuard::try_enter() else {
        return EventRunSummary { skipped_reentrant: true, ..EventRunSummary::default() };
    };
    let Some(doc) = session.active() else {
        return EventRunSummary::default();
    };
    let scripts = matching_scripts(&doc.wb, event);
    if scripts.is_empty() {
        return EventRunSummary::default();
    }

    let _event_guard = EventContextGuard::enter(event.clone());
    let mut summary = EventRunSummary::default();

    for script in scripts {
        if options.cancel_flag.as_ref().is_some_and(|flag| flag.load(Ordering::Acquire)) {
            summary.cancelled = true;
            break;
        }
        let filename = stored_script_filename(&script.name);
        let mut handler_opts = ScriptOptions::default().with_max_steps(options.max_steps);
        if let Some(flag) = &options.cancel_flag {
            handler_opts = handler_opts.with_cancel_flag(std::sync::Arc::clone(flag));
        }
        match run_script(session, &script.source, &filename, &handler_opts) {
            Ok(outcome) => {
                if outcome.changed {
                    summary.any_changed = true;
                }
                summary.reports.push(HandlerRunReport { name: script.name, trigger: script.trigger, outcome: Some(outcome), failure: None });
            }
            Err(failure) => {
                let interrupted = failure.kind == "interrupted" || options.cancel_flag.as_ref().is_some_and(|flag| flag.load(Ordering::Acquire));
                summary.reports.push(HandlerRunReport { name: script.name, trigger: script.trigger, outcome: None, failure: Some(failure) });
                if interrupted {
                    summary.cancelled = true;
                    break;
                }
            }
        }
    }

    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_policy_blocks_untrusted_files_until_allowed_and_respects_denial() {
        // No handlers -> always NoHandlers regardless of trust.
        assert_eq!(evaluate_event_trust(Trust::FromFile, None, false), EventTrustDecision::NoHandlers);
        assert_eq!(evaluate_event_trust(Trust::Local, None, false), EventTrustDecision::NoHandlers);
        assert_eq!(evaluate_event_trust(Trust::FromFile, Some(EventTrustState::Denied), false), EventTrustDecision::NoHandlers);

        // Local workbooks created in this session run without prompting unless explicitly overridden.
        assert_eq!(evaluate_event_trust(Trust::Local, None, true), EventTrustDecision::Run);
        assert_eq!(evaluate_event_trust(Trust::Local, Some(EventTrustState::Denied), true), EventTrustDecision::Disabled);

        // Workbooks opened from a file must prompt by default and never run silently.
        assert_eq!(evaluate_event_trust(Trust::FromFile, None, true), EventTrustDecision::Prompt);
        assert_eq!(evaluate_event_trust(Trust::FromFile, Some(EventTrustState::Pending), true), EventTrustDecision::Prompt);
        assert_eq!(evaluate_event_trust(Trust::FromFile, Some(EventTrustState::Allowed), true), EventTrustDecision::Run);
        assert_eq!(evaluate_event_trust(Trust::FromFile, Some(EventTrustState::Denied), true), EventTrustDecision::Disabled);
    }

    #[test]
    fn recursion_guard_skips_nested_event_dispatch_and_resets_on_drop() {
        assert!(!is_event_handler_active());
        assert_eq!(current_event_depth(), 0);
        {
            let _guard = EventDepthGuard::try_enter().expect("outer guard enters");
            assert!(is_event_handler_active());
            assert_eq!(current_event_depth(), 1);
            assert!(EventDepthGuard::try_enter().is_none(), "second guard refused at depth limit");

            let mut session = Session::new();
            session.new_workbook();
            let summary = run_event_handlers(&mut session, &TigerEvent::Open, &ScriptOptions::default());
            assert!(summary.skipped_reentrant);
            assert_eq!(summary.matched(), 0);
        }
        assert!(!is_event_handler_active());
        assert_eq!(current_event_depth(), 0);
    }
}
