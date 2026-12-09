use super::{Engine, Lease, PendingEdit, Request, confirmed_edit, edit_snapshot, valid_rect};
use crate::{
    core::{Authority, Rect, Snapshot, SnapshotKey},
    grammar::{self, ReviewEdit},
    platform::EditOutcome,
    worker::WorkerEvent,
};
use serde::Serialize;
use serde_json::json;
use std::time::Duration;

pub(super) const MODE: &str = "writing_review";
const DELAY: Duration = Duration::from_millis(850);
const LINE_BREAKS: [char; 4] = ['\r', '\n', '\u{2028}', '\u{2029}'];

fn next_review_serial(serial: u64) -> u64 {
    match serial.wrapping_add(1) {
        0 => 1,
        next => next,
    }
}

fn line(snapshot: &Snapshot) -> Option<(usize, &str)> {
    let before = snapshot.prefix().rsplit(LINE_BREAKS).next()?;
    let after = snapshot.suffix().split(LINE_BREAKS).next()?;
    let length = before.chars().count() + after.chars().count();
    if !(8..=grammar::MAX_INPUT_CHARS).contains(&length) {
        return None;
    }
    let start = snapshot.caret - before.chars().count();
    let text = snapshot.text.slice(start, length)?;
    (text.trim().chars().take(8).count() >= 8 && !text.chars().any(|c| c.is_control() && c != '\t'))
        .then_some((start, text))
}

#[derive(Default)]
pub(super) struct State {
    attempted: Option<(SnapshotKey, Authority, u64)>,
    offer: Option<Offer>,
    serial: u64,
}

struct Offer {
    id: u64,
    lease: Lease,
    marks: Vec<Mark>,
}

#[derive(PartialEq, Serialize)]
struct Mark {
    edit: ReviewEdit,
    rect: Rect,
}

impl Engine {
    fn writing_review_allowed(&self, snapshot: &Snapshot) -> bool {
        cfg!(target_os = "macos")
            && self.config.writing_review
            && self.config.backend == "gguf"
            && self.native_ready
            && self.active()
            && self.secure_input() == Some(false)
            && !self.shortcuts_suspended
            && !(self.on_battery && self.config.battery_on_demand)
            && !self.field_paused(snapshot)
            && !snapshot.protected
            && !snapshot.on_demand_only
            && self.allowed(&snapshot.app_id, &snapshot.domain, "")
            && snapshot.selection_length == 0
            && snapshot.anchor_rect().as_ref().is_some_and(valid_rect)
            && self
                .bridge
                .as_ref()
                .is_some_and(|bridge| bridge.writing_review_replacement_supported(snapshot))
    }

    pub(super) fn schedule_writing_review(&mut self, snapshot: &Snapshot) {
        if !self.writing_review_allowed(snapshot)
            || self.request.is_some()
            || self.preparing.is_some()
            || self.pending_edit.is_some()
            || !self.suggestion.text.is_empty()
            || self.choices.is_some()
            || self.correction.is_some()
            || self.has_accepted_remainder()
            || self.now().saturating_duration_since(self.candidate_since) < DELAY
        {
            return;
        }
        let Some(revision) = self.user_revision() else {
            return;
        };
        if self
            .uncertain_provenance
            .as_ref()
            .is_some_and(|(authority, rev)| authority.matches(snapshot) && *rev == revision)
            || self
                .writing_review
                .attempted
                .as_ref()
                .is_some_and(|(key, authority, rev)| {
                    key.matches(snapshot) && authority.matches(snapshot) && *rev == revision
                })
        {
            return;
        }
        let Some((_, text)) = line(snapshot) else {
            return;
        };
        let options = grammar::review_options(text);
        let config = self.effective_config(MODE);
        if config.backend != "gguf" {
            return;
        }
        if let Ok(id) = self.worker.submit(&config, "", "", &options) {
            self.writing_review.attempted = Some((snapshot.key(), snapshot.authority(), revision));
            self.request = Some(Request {
                id,
                lease: Lease {
                    snapshot: snapshot.clone(),
                    epoch: self.current_epoch(),
                    revision,
                },
                generation: self.suggestion.generation,
                mode: MODE.into(),
                length: config.completion_length.clone(),
                pending_text: None,
                final_: false,
                proceeded: false,
                reference_expires: None,
                provider_identity: config.provider_identity(),
                prompt_style: config.prompt_style.clone(),
            });
        }
    }

    pub(super) fn consume_writing_review(
        &mut self,
        event: WorkerEvent,
        mut request: Request,
        current: &Snapshot,
    ) {
        if !self.writing_review_allowed(current)
            || self.user_revision() != Some(request.lease.revision)
        {
            let _ = self.worker.cancel();
            return;
        }
        match event.kind.as_str() {
            "ready" if !request.proceeded => {
                let config = self.effective_config(MODE);
                let fresh = self.capture();
                if fresh.as_ref().is_some_and(|s| {
                    request.lease.matches(s, self.current_epoch()) && self.writing_review_allowed(s)
                }) && self.user_revision() == Some(request.lease.revision)
                    && config.provider_identity() == request.provider_identity
                    && config.prompt_style == request.prompt_style
                    && self.worker.proceed(request.id).is_ok()
                {
                    request.proceeded = true;
                    self.request = Some(request);
                } else {
                    if config.provider_identity() != request.provider_identity
                        || config.prompt_style != request.prompt_style
                    {
                        self.writing_review.attempted = None;
                    }
                    let _ = self.worker.cancel();
                }
            }
            "result" if request.proceeded && event.final_ => {
                let Some((start, text)) = line(current) else {
                    return;
                };
                if let Ok(edits) = grammar::review_edits(text, start, &event.text) {
                    self.publish_writing_review(request.lease, current, edits);
                }
            }
            "error" | "done" => {}
            _ => self.request = Some(request),
        }
    }

    pub(super) fn dismiss_writing_review(&mut self, id: u64, index: usize) {
        let Some(offer) = self.writing_review.offer.as_mut().filter(|o| o.id == id) else {
            return;
        };
        if index >= offer.marks.len() {
            return;
        }
        offer.marks.remove(index);
        if offer.marks.is_empty() {
            self.clear_writing_review(false);
            return;
        }
        self.writing_review.serial = next_review_serial(self.writing_review.serial);
        let new_id = self.writing_review.serial;
        offer.id = new_id;
        let payload = json!({"type": MODE, "id": new_id, "marks": &offer.marks});
        self.emit(payload);
    }

    pub(super) fn clear_writing_review(&mut self, reset_attempt: bool) {
        if reset_attempt {
            self.writing_review.attempted = None;
        }
        if self.writing_review.offer.take().is_some() {
            self.emit(json!({"type": "writing_review_clear"}));
        }
    }

    pub(super) fn revoke_stale_writing_review(&mut self) {
        if self.writing_review.offer.as_ref().is_some_and(|offer| {
            offer.lease.epoch != self.current_epoch()
                || Some(offer.lease.revision) != self.user_revision()
                || self.secure_input() != Some(false)
                || !self.writing_review_allowed(&offer.lease.snapshot)
        }) {
            self.clear_writing_review(false);
        }
    }

    pub(super) fn refresh_writing_review_geometry(&mut self, current: &Snapshot) {
        if let Some(offer) = &self.writing_review.offer {
            let lease = offer.lease.clone();
            let edits = offer.marks.iter().map(|mark| mark.edit.clone()).collect();
            self.publish_writing_review(lease, current, edits);
        }
    }

    fn publish_writing_review(&mut self, lease: Lease, current: &Snapshot, edits: Vec<ReviewEdit>) {
        if !lease.matches(current, self.current_epoch()) || !self.writing_review_allowed(current) {
            self.clear_writing_review(false);
            return;
        }
        let Some(bridge) = &mut self.bridge else {
            return;
        };
        let marks: Vec<_> = edits
            .into_iter()
            .filter_map(|edit| {
                let rect = bridge
                    .writing_review_rect(current, edit.start, edit.length)
                    .ok()
                    .flatten()?;
                (valid_rect(&rect) && rect[2] >= 3. && rect[3] >= 6.).then_some(Mark { edit, rect })
            })
            .collect();
        if marks.is_empty()
            || self.user_revision() != Some(lease.revision)
            || self.current_epoch() != lease.epoch
        {
            self.clear_writing_review(false);
            return;
        }
        if self
            .writing_review
            .offer
            .as_ref()
            .is_some_and(|offer| offer.marks == marks)
        {
            return;
        }
        self.writing_review.serial = next_review_serial(self.writing_review.serial);
        let id = self.writing_review.serial;
        self.emit(json!({"type": MODE, "id": id, "marks": marks}));
        self.writing_review.offer = Some(Offer { id, lease, marks });
    }

    pub(super) fn apply_writing_review(&mut self, id: u64, index: usize) {
        let Some(offer) = self
            .writing_review
            .offer
            .as_ref()
            .filter(|offer| offer.id == id)
        else {
            return;
        };
        let Some(mark) = offer.marks.get(index) else {
            return;
        };
        let (lease, edit, rect) = (offer.lease.clone(), mark.edit.clone(), mark.rect);
        self.clear_writing_review(false);
        let Some(current) = self.capture() else {
            return;
        };
        if !lease.matches(&current, self.current_epoch())
            || Some(lease.revision) != self.user_revision()
            || !self.writing_review_allowed(&current)
            || current.text.slice(edit.start, edit.length) != Some(edit.original.as_str())
        {
            return;
        }
        let Some(expected) = edit_snapshot(&current, edit.start, edit.length, &edit.replacement)
        else {
            return;
        };
        let Some(bridge) = &mut self.bridge else {
            return;
        };
        if bridge
            .writing_review_rect(&current, edit.start, edit.length)
            .ok()
            .flatten()
            != Some(rect)
            || bridge.user_input_revision() != lease.revision
            || self.epoch.load(std::sync::atomic::Ordering::Acquire) != lease.epoch
            || !bridge.input_claim_valid()
        {
            return;
        }
        let outcome = bridge.replace_writing_review_range(
            &current,
            edit.start,
            edit.length,
            &edit.replacement,
        );
        let pending = PendingEdit {
            before: current.clone(),
            expected,
            text: edit.replacement,
            start: edit.start,
            length: edit.length,
            remainder: None,
            previous_advance: None,
            at: self.now(),
            revision: lease.revision,
            mode: MODE.into(),
            trace_id: None,
        };
        match outcome {
            Ok(EditOutcome::Applied(readback)) if confirmed_edit(&pending, &readback) => {
                self.commit_confirmed_edit(pending, readback, true, false);
            }
            Ok(EditOutcome::Rejected) => {}
            Ok(EditOutcome::Dispatched) => {
                self.clear(false, true);
                self.uncertain_provenance = Some((current.authority(), lease.revision));
                self.pending_edit = Some(pending);
            }
            _ => {
                self.clear(true, true);
                self.uncertain_provenance = Some((current.authority(), lease.revision));
            }
        }
    }
}
