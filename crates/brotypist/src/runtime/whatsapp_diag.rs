//! Content-free WhatsApp runtime diagnostics extracted from the main engine.
use super::{ContextPreparationDiagnostic, Engine, Lease, authority_matches};
use crate::{core::Snapshot, system};
use anyhow::Result;
use serde_json::Value;
use std::{collections::VecDeque, time::Duration};

pub(super) const WHATSAPP_APP_ID: &str = "net.whatsapp.WhatsApp";

#[derive(Clone, Copy, Default, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum DiagnosticMode {
    #[default]
    None,
    Completion,
    Alternatives,
    Synonyms,
    Emoji,
    Correction,
    Unknown,
}
impl DiagnosticMode {
    pub(super) fn from_mode(mode: &str) -> Self {
        match mode {
            "completion" => Self::Completion,
            "alternatives" => Self::Alternatives,
            "synonyms" => Self::Synonyms,
            "emoji" => Self::Emoji,
            "correction" => Self::Correction,
            _ => Self::Unknown,
        }
    }
}
#[derive(Clone, Copy, Default, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum DiagnosticStage {
    #[default]
    Unobserved,
    Captured,
    Scheduled,
    PreparationQueued,
    Prepared,
    Submitted,
    Ready,
    Proceeded,
    Result,
    Offered,
    Presented,
    PresentationRejected,
    Cleared,
    Revoked,
    SubmissionError,
    WorkerError,
}
#[derive(Clone, Copy, Default, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum DiagnosticRevocation {
    #[default]
    None,
    Epoch,
    UserRevision,
    CaptureUnavailable,
    SnapshotIdentity,
    Geometry,
}
#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum DiagnosticNativeEditOutcome {
    Applied,
    Dispatched,
    Indeterminate,
    Rejected,
    ReadbackMismatch,
    Error,
}
#[derive(Clone, Copy, Default, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum DiagnosticWorkerState {
    #[default]
    Unknown,
    Idle,
    Loading,
    AwaitingProceed,
    Evaluating,
    Ready,
    Error,
    Terminating,
    Stopped,
}
#[derive(serde::Serialize)]
pub(super) struct DiagnosticInferenceSummary {
    pub(super) submitted_requests: Option<u64>,
    pub(super) finished_requests: Option<u64>,
    pub(super) no_offer_requests: Option<u64>,
    pub(super) failed_requests: Option<u64>,
    pub(super) cancelled_requests: Option<u64>,
}
#[derive(serde::Serialize)]
pub(super) struct DiagnosticTerminalSummary {
    pub(super) request_id: u64,
    pub(super) no_offer: Option<bool>,
    pub(super) cancelled: bool,
    pub(super) failed: bool,
    pub(super) reason: crate::diagnostics::TerminalReason,
}
#[derive(Default, serde::Serialize)]
pub(super) struct DiagnosticWorker {
    pub(super) state: DiagnosticWorkerState,
    pub(super) worker_pid: Option<u64>,
    pub(super) model_loaded: Option<bool>,
    pub(super) initializing: Option<bool>,
    pub(super) awaiting_proceed: Option<bool>,
    pub(super) evaluating: Option<bool>,
    pub(super) terminating: Option<bool>,
    pub(super) release_complete: Option<bool>,
    pub(super) session_inference: Option<DiagnosticInferenceSummary>,
}
impl DiagnosticWorker {
    pub(super) fn from_status(status: &Value) -> Self {
        Self {
            state: match status
                .get("lifecycle")
                .or_else(|| status.get("state"))
                .and_then(Value::as_str)
            {
                Some("idle") => DiagnosticWorkerState::Idle,
                Some("loading") => DiagnosticWorkerState::Loading,
                Some("awaiting_proceed") => DiagnosticWorkerState::AwaitingProceed,
                Some("evaluating") => DiagnosticWorkerState::Evaluating,
                Some("ready") => DiagnosticWorkerState::Ready,
                Some("error") => DiagnosticWorkerState::Error,
                Some("terminating") => DiagnosticWorkerState::Terminating,
                Some("stopped") => DiagnosticWorkerState::Stopped,
                _ => DiagnosticWorkerState::Unknown,
            },
            worker_pid: status.get("worker_pid").and_then(Value::as_u64),
            model_loaded: status.get("model_loaded").and_then(Value::as_bool),
            initializing: status.get("initializing").and_then(Value::as_bool),
            awaiting_proceed: status.get("awaiting_proceed").and_then(Value::as_bool),
            evaluating: status.get("evaluating").and_then(Value::as_bool),
            terminating: status.get("terminating").and_then(Value::as_bool),
            release_complete: status.get("release_complete").and_then(Value::as_bool),
            session_inference: status
                .get("inference")
                .filter(|value| value.is_object())
                .map(|inference| DiagnosticInferenceSummary {
                    submitted_requests: inference.get("submitted_requests").and_then(Value::as_u64),
                    finished_requests: inference.get("finished_requests").and_then(Value::as_u64),
                    no_offer_requests: inference.get("no_offer_requests").and_then(Value::as_u64),
                    failed_requests: inference.get("failed_requests").and_then(Value::as_u64),
                    cancelled_requests: inference.get("cancelled_requests").and_then(Value::as_u64),
                }),
        }
    }
}
#[derive(Default, serde::Serialize)]
pub(super) struct WhatsAppCounters {
    pub(super) captures: u64,
    pub(super) inline_safe_captures: u64,
    pub(super) scheduled: u64,
    pub(super) preparation_queued: u64,
    pub(super) prepared: u64,
    pub(super) submitted: u64,
    pub(super) ready: u64,
    pub(super) proceeded: u64,
    pub(super) results: u64,
    pub(super) offered: u64,
    pub(super) presentation_acks: u64,
    pub(super) rendered_acks: u64,
    pub(super) rejected_acks: u64,
    pub(super) clears: u64,
    pub(super) cancellation_calls: u64,
    pub(super) inflight_cancellations: u64,
    pub(super) revoked_epochs: u64,
    pub(super) revoked_native_evidence: u64,
    pub(super) stale_worker_events: u64,
    pub(super) submission_errors: u64,
    pub(super) worker_errors: u64,
    pub(super) confirmed_completion_edits: u64,
}
#[derive(Default, serde::Serialize)]
pub(super) struct DiagnosticLease {
    pub(super) present: bool,
    pub(super) mode: DiagnosticMode,
    pub(super) id: u64,
    pub(super) epoch_current: bool,
    pub(super) user_revision_current: bool,
    pub(super) snapshot_current: bool,
    pub(super) authority_current: bool,
}
#[derive(Default, serde::Serialize)]
pub(super) struct WhatsAppRuntimeState {
    pub(super) foreground_whatsapp: bool,
    pub(super) active: bool,
    pub(super) native_ready: bool,
    pub(super) secure_input_clear: bool,
    pub(super) app_allowed: bool,
    pub(super) on_battery: bool,
    pub(super) battery_on_demand: bool,
    pub(super) candidate_present: bool,
    pub(super) inline_safe: bool,
    pub(super) prefix_meets_minimum: bool,
    pub(super) on_demand_only: bool,
    pub(super) selection_present: bool,
    pub(super) has_anchor: bool,
    pub(super) screen_context_enabled: bool,
    pub(super) screenshot_context_enabled: bool,
    pub(super) clipboard_context_enabled: bool,
    pub(super) context_read_ready: bool,
    pub(super) field_paused: bool,
    pub(super) pending_edit: bool,
    pub(super) uncertain_provenance_present: bool,
    pub(super) uncertain_provenance_blocks_candidate: bool,
    pub(super) attempted_completion: bool,
    pub(super) debounce_elapsed: bool,
    pub(super) inside_text_allowed: bool,
    pub(super) typo_filtering: bool,
    pub(super) preparing: DiagnosticLease,
    pub(super) preparation_native_pending: bool,
    pub(super) request: DiagnosticLease,
    pub(super) request_proceeded: bool,
    pub(super) request_pending_text: bool,
    pub(super) request_final: bool,
    pub(super) request_reference_expired: bool,
    pub(super) suggestion_present: bool,
    pub(super) choice_mode: DiagnosticMode,
    pub(super) choice_count: usize,
    pub(super) claim_count: usize,
}
#[derive(Default, serde::Serialize)]
pub(super) struct WhatsAppRuntimeDiagnostic {
    pub(super) observed: bool,
    pub(super) last_stage: DiagnosticStage,
    pub(super) last_revocation: DiagnosticRevocation,
    pub(super) last_schedule_eligible: Option<bool>,
    pub(super) last_spelling_pending: bool,
    pub(super) last_spelling_suspected: Option<bool>,
    pub(super) last_context_attached: Option<bool>,
    pub(super) last_context_read_ready: Option<bool>,
    pub(super) last_context_preparation: Option<ContextPreparationDiagnostic>,
    pub(super) last_request_id: Option<u64>,
    pub(super) last_request_terminal: Option<DiagnosticTerminalSummary>,
    pub(super) last_screen_ticket_available: Option<bool>,
    pub(super) last_authorization_ticket_available: Option<bool>,
    pub(super) last_submission_mode: DiagnosticMode,
    pub(super) last_ack_mode: DiagnosticMode,
    pub(super) last_ack_visible: bool,
    pub(super) last_ack_current: bool,
    pub(super) last_ack_accepted: bool,
    pub(super) last_completion_native_outcome: Option<DiagnosticNativeEditOutcome>,
    pub(super) planned_completion_whitespace_only: Option<bool>,
    pub(super) planned_completion_contains_tab: Option<bool>,
    /// Content-free source lines of recent clears and Tab-acceptance steps.
    pub(super) recent_steps: VecDeque<(&'static str, u32)>,
    pub(super) counters: WhatsAppCounters,
    pub(super) state: WhatsAppRuntimeState,
    pub(super) worker: DiagnosticWorker,
}

impl Engine {
    pub(super) fn whatsapp_relevant(&self) -> bool {
        self.app == WHATSAPP_APP_ID
            || self
                .candidate
                .as_ref()
                .is_some_and(|s| s.app_id == WHATSAPP_APP_ID)
            || self
                .preparing
                .as_ref()
                .is_some_and(|p| p.lease.snapshot.app_id == WHATSAPP_APP_ID)
            || self
                .request
                .as_ref()
                .is_some_and(|r| r.lease.snapshot.app_id == WHATSAPP_APP_ID)
            || self
                .suggestion
                .snapshot
                .as_ref()
                .is_some_and(|s| s.app_id == WHATSAPP_APP_ID)
            || self
                .choices
                .as_ref()
                .is_some_and(|c| c.snapshot.app_id == WHATSAPP_APP_ID)
            || self
                .correction
                .as_ref()
                .is_some_and(|(s, _)| s.app_id == WHATSAPP_APP_ID)
            || self
                .pending_edit
                .as_ref()
                .is_some_and(|p| p.before.app_id == WHATSAPP_APP_ID)
    }
    pub(super) fn whatsapp_stage(&mut self, stage: DiagnosticStage) {
        if !self.whatsapp_relevant() {
            return;
        }
        let diagnostic = &mut self.whatsapp_diagnostic;
        diagnostic.observed = true;
        let counters = &mut diagnostic.counters;
        let count = match stage {
            DiagnosticStage::Captured => Some(&mut counters.captures),
            DiagnosticStage::Scheduled => Some(&mut counters.scheduled),
            DiagnosticStage::PreparationQueued => Some(&mut counters.preparation_queued),
            DiagnosticStage::Prepared => Some(&mut counters.prepared),
            DiagnosticStage::Submitted => Some(&mut counters.submitted),
            DiagnosticStage::Ready => Some(&mut counters.ready),
            DiagnosticStage::Proceeded => Some(&mut counters.proceeded),
            DiagnosticStage::Result => Some(&mut counters.results),
            DiagnosticStage::Offered => Some(&mut counters.offered),
            DiagnosticStage::Presented => Some(&mut counters.rendered_acks),
            DiagnosticStage::PresentationRejected => Some(&mut counters.rejected_acks),
            DiagnosticStage::Cleared => Some(&mut counters.clears),
            DiagnosticStage::SubmissionError => Some(&mut counters.submission_errors),
            DiagnosticStage::WorkerError => Some(&mut counters.worker_errors),
            _ => None,
        };
        if let Some(count) = count {
            *count = count.saturating_add(1);
        }
        // Routine captures must not obscure the last request/render boundary.
        if !matches!(stage, DiagnosticStage::Captured) || counters.scheduled == 0 {
            diagnostic.last_stage = stage;
        }
    }
    pub(super) fn whatsapp_worker(&mut self) {
        if self.whatsapp_relevant() {
            self.whatsapp_diagnostic.worker = DiagnosticWorker::from_status(&self.worker.status());
        }
    }
    pub(super) fn whatsapp_lease(&self, lease: &Lease, id: u64, mode: &str) -> DiagnosticLease {
        DiagnosticLease {
            present: true,
            mode: DiagnosticMode::from_mode(mode),
            id,
            epoch_current: lease.epoch == self.current_epoch(),
            user_revision_current: Some(lease.revision) == self.user_revision(),
            snapshot_current: self
                .candidate
                .as_ref()
                .is_some_and(|s| lease.snapshot.same_key(s)),
            authority_current: self
                .candidate
                .as_ref()
                .is_some_and(|s| lease.snapshot.same_authority(s)),
        }
    }
    pub(super) fn whatsapp_state(&mut self) {
        if !self.whatsapp_relevant() && !self.whatsapp_diagnostic.state.foreground_whatsapp {
            return;
        }
        let foreground = self.app == WHATSAPP_APP_ID;
        if !foreground {
            let state = &mut self.whatsapp_diagnostic.state;
            state.foreground_whatsapp = false;
            state.candidate_present = false;
            state.uncertain_provenance_present = false;
            state.uncertain_provenance_blocks_candidate = false;
            state.preparing = DiagnosticLease::default();
            state.request = DiagnosticLease::default();
            state.preparation_native_pending = false;
            state.request_proceeded = false;
            state.request_pending_text = false;
            state.request_final = false;
            state.request_reference_expired = false;
            state.suggestion_present = false;
            state.choice_mode = DiagnosticMode::None;
            state.choice_count = 0;
            state.claim_count = 0;
            return;
        }
        let candidate = self
            .candidate
            .as_ref()
            .filter(|s| foreground && s.app_id == WHATSAPP_APP_ID);
        let preparing = self
            .preparing
            .as_ref()
            .filter(|p| p.lease.snapshot.app_id == WHATSAPP_APP_ID);
        let request = self
            .request
            .as_ref()
            .filter(|r| r.lease.snapshot.app_id == WHATSAPP_APP_ID);
        let choices = self
            .choices
            .as_ref()
            .filter(|c| c.snapshot.app_id == WHATSAPP_APP_ID);
        let state = WhatsAppRuntimeState {
            foreground_whatsapp: foreground,
            active: self.active(),
            native_ready: self.native_ready,
            secure_input_clear: self.secure_input() == Some(false),
            app_allowed: self.whatsapp_diagnostic.state.app_allowed,
            on_battery: self.on_battery,
            battery_on_demand: self.config.battery_on_demand,
            candidate_present: candidate.is_some(),
            inline_safe: candidate.is_some_and(Snapshot::inline_safe),
            prefix_meets_minimum: candidate
                .is_some_and(|s| s.eligible(self.config.min_chars as usize)),
            on_demand_only: candidate.is_some_and(|s| s.on_demand_only),
            selection_present: candidate.is_some_and(|s| s.selection_length != 0),
            has_anchor: candidate.is_some_and(Snapshot::has_anchor),
            field_paused: candidate.is_some_and(|s| self.field_paused(s)),
            pending_edit: self
                .pending_edit
                .as_ref()
                .is_some_and(|p| p.before.app_id == WHATSAPP_APP_ID),
            uncertain_provenance_present: self
                .uncertain_provenance
                .as_ref()
                .is_some_and(|(authority, _)| authority.app_id == WHATSAPP_APP_ID),
            uncertain_provenance_blocks_candidate: candidate.is_some_and(|s| {
                self.uncertain_provenance
                    .as_ref()
                    .is_some_and(|(authority, revision)| {
                        authority_matches(authority, s) && Some(*revision) == self.user_revision()
                    })
            }),
            attempted_completion: candidate.is_some_and(|s| {
                self.attempted
                    .as_ref()
                    .is_some_and(|(key, authority, mode)| {
                        mode == "completion" && key.matches(s) && authority_matches(authority, s)
                    })
            }),
            debounce_elapsed: self.now().saturating_duration_since(self.candidate_since)
                >= Duration::from_millis(self.config.debounce_ms.into()),
            inside_text_allowed: candidate.is_some_and(|s| {
                self.config.complete_inside_text || s.line_suffix().trim().is_empty()
            }),
            typo_filtering: self.config.typo_suppression || self.config.typo_fixes,
            screen_context_enabled: self.config.screen_context,
            screenshot_context_enabled: self.config.screenshot_context,
            clipboard_context_enabled: self.config.clipboard_context,
            context_read_ready: self.context_status == "ready",
            preparing: preparing.map_or_else(DiagnosticLease::default, |p| {
                self.whatsapp_lease(&p.lease, p.token, &p.mode)
            }),
            preparation_native_pending: preparing.is_some_and(|p| p.native_pending),
            request: request.map_or_else(DiagnosticLease::default, |r| {
                self.whatsapp_lease(&r.lease, r.id, &r.mode)
            }),
            request_proceeded: request.is_some_and(|r| r.proceeded),
            request_pending_text: request.is_some_and(|r| r.pending_text.is_some()),
            request_final: request.is_some_and(|r| r.final_),
            request_reference_expired: request
                .is_some_and(|r| r.reference_expires.is_some_and(|at| self.now() > at)),
            suggestion_present: self
                .suggestion
                .snapshot
                .as_ref()
                .is_some_and(|s| s.app_id == WHATSAPP_APP_ID)
                && !self.suggestion.text.is_empty(),
            choice_mode: choices
                .map_or(DiagnosticMode::None, |c| DiagnosticMode::from_mode(&c.mode)),
            choice_count: choices.map_or(0, |c| c.values.len()),
            claim_count: self
                .claims
                .iter()
                .filter(|c| c.key.app_id == WHATSAPP_APP_ID)
                .count(),
        };
        self.whatsapp_diagnostic.observed = true;
        self.whatsapp_diagnostic.state = state;
    }
    pub(super) fn whatsapp_revocation(&mut self, lease: &Lease, current: Option<&Snapshot>) {
        if lease.snapshot.app_id != WHATSAPP_APP_ID {
            return;
        }
        let reason = if lease.epoch != self.current_epoch() {
            DiagnosticRevocation::Epoch
        } else if Some(lease.revision) != self.user_revision() {
            DiagnosticRevocation::UserRevision
        } else if let Some(current) = current {
            if !lease.snapshot.same_key(current) || !lease.snapshot.same_authority(current) {
                DiagnosticRevocation::SnapshotIdentity
            } else {
                DiagnosticRevocation::Geometry
            }
        } else {
            DiagnosticRevocation::CaptureUnavailable
        };
        self.whatsapp_diagnostic.last_revocation = reason;
        self.whatsapp_diagnostic.last_stage = DiagnosticStage::Revoked;
        let count = if matches!(reason, DiagnosticRevocation::Epoch) {
            &mut self.whatsapp_diagnostic.counters.revoked_epochs
        } else {
            &mut self.whatsapp_diagnostic.counters.revoked_native_evidence
        };
        *count = count.saturating_add(1);
    }
    pub(super) fn export_whatsapp_diagnostic(&mut self) -> Result<()> {
        if self.app == WHATSAPP_APP_ID {
            self.whatsapp_state();
            self.whatsapp_worker();
        }
        #[derive(serde::Serialize)]
        struct Export<'a> {
            schema: &'static str,
            version: &'static str,
            app_id: &'static str,
            runtime: &'a WhatsAppRuntimeDiagnostic,
        }
        system::export_whatsapp_runtime_diagnostic(&Export {
            schema: "brotypist-whatsapp-runtime-diagnostic/1",
            version: env!("CARGO_PKG_VERSION"),
            app_id: WHATSAPP_APP_ID,
            runtime: &self.whatsapp_diagnostic,
        })
    }
}
