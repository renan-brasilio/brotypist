use super::*;
use crate::core::InlineRender;
use crate::platform::{ContextRead, DetachedContextRead, Foreground, Permission, ShortcutHandler};
use std::sync::Condvar;

#[test]
fn ready_only_publications_consume_prepared_ready_and_result_without_periodic_tick() {
    let mut h = harness(Config::default(), None);
    h.force();
    let pending = h.preparation.borrow_mut().pending.take().unwrap();
    h.preparation.borrow_mut().results.push(Prepared {
        token: pending.token,
        epoch: pending.epoch,
        options: GenerationOptions::default(),
        context_status: "off".into(),
        context_diagnostic: ContextPreparationDiagnostic::default(),
        warning: String::new(),
        reference_expires: None,
    });
    let deadlines = (h.engine.capture_after, h.engine.power_after);
    let model_preparations = h.worker.borrow().prepared;
    let wake = h.engine.wake.clone();
    let controller = Controller::with_engine(h.engine).unwrap();
    wake.signal();
    controller.poll_ready();
    assert_eq!(h.worker.borrow().submitted.len(), 1);
    assert!(h.worker.borrow().proceeds.is_empty());
    h.worker.borrow_mut().events.push(WorkerEvent {
        id: 1,
        kind: "ready".into(),
        text: String::new(),
        final_: false,
        model_loaded: true,
        message: String::new(),
        metrics: None,
    });
    wake.signal();
    controller.poll_ready();
    assert_eq!(h.worker.borrow().proceeds, vec![1]);
    h.worker.borrow_mut().events.push(WorkerEvent {
        id: 1,
        kind: "result".into(),
        text: " arrives tomorrow".into(),
        final_: true,
        model_loaded: true,
        message: String::new(),
        metrics: None,
    });
    wake.signal();
    let events = controller.poll_ready();
    assert!(
        events
            .iter()
            .any(|e| { e["type"] == "suggestion" && e["text"] == " arrives tomorrow" })
    );
    let engine = controller.engine.borrow();
    assert_eq!((engine.capture_after, engine.power_after), deadlines);
    assert_eq!(h.worker.borrow().prepared, model_preparations);
    drop(engine);
    let captures = h.native.borrow().capture_count;
    assert!(controller.poll_ready().is_empty());
    assert_eq!(h.native.borrow().capture_count, captures);
}

#[test]
fn wake_ready_event_cannot_proceed_after_authority_changes() {
    let mut h = harness(Config::default(), None);
    h.force();
    h.prepared();
    h.native.borrow_mut().snapshot = None;
    h.worker.borrow_mut().events.push(WorkerEvent {
        id: 1,
        kind: "ready".into(),
        text: String::new(),
        final_: false,
        model_loaded: true,
        message: String::new(),
        metrics: None,
    });
    let wake = h.engine.wake.clone();
    let controller = Controller::with_engine(h.engine).unwrap();
    wake.signal();
    controller.poll_ready();
    assert!(h.worker.borrow().proceeds.is_empty());
    assert!(controller.engine.borrow().request.is_none());
}

#[test]
fn command_only_presentation_flush_rechecks_authority_without_running_tick() {
    for invalidation in ["none", "focus", "menu", "shutdown"] {
        let mut h = harness(Config::default(), None);
        h.offer(" arrives tomorrow");
        let offer = h
            .engine
            .drain_events()
            .into_iter()
            .find(|e| e["type"] == "suggestion" && e["text"] == " arrives tomorrow")
            .unwrap();
        let deadline = h.engine.capture_after;
        let preparations = h.worker.borrow().prepared;
        let controller = Controller::with_engine(h.engine).unwrap();
        match invalidation {
            "focus" => h.native.borrow_mut().snapshot = None,
            "menu" => controller.suspend_shortcuts(true).unwrap(),
            "shutdown" => controller.engine.borrow_mut().begin_shutdown(),
            _ => {}
        }
        controller
            .send(Command::PresentationResult {
                key: serde_json::from_value(offer["key"].clone()).unwrap(),
                authority: serde_json::from_value(offer["authority"].clone()).unwrap(),
                revision: offer["revision"].as_u64().unwrap(),
                visible_text: offer["text"].as_str().unwrap().into(),
                mode: "completion".into(),
            })
            .unwrap();
        controller.flush_commands();
        let engine = controller.engine.borrow();
        assert_eq!(
            !engine.claims.is_empty(),
            invalidation == "none",
            "{invalidation}"
        );
        if invalidation == "none" {
            assert_eq!(engine.capture_after, deadline);
        }
        assert_eq!(h.worker.borrow().prepared, preparations);
        assert!(h.native.borrow().edits.is_empty());
    }
}

#[test]
fn background_preparation_notifies_after_actual_result_publication() {
    let stored = Arc::new(Mutex::new(Stored::default()));
    let storage: SharedStorage = Arc::new(Mutex::new(Box::new(Memory(stored))));
    let (signal, receive) = mpsc::sync_channel(1);
    let mut service = AsyncPreparer::new(
        storage,
        Arc::new(AtomicU64::new(1)),
        Arc::new(SyntheticSources),
    )
    .unwrap();
    service.set_wakeup(Some(Arc::new(move || signal.try_send(()).unwrap())));
    let wake = service.wake.clone();
    for token in [1, 2] {
        let mut request = preparation(field("The update"), token, 1, None);
        request.config.screen_context = false;
        service.submit(request);
        // A watchdog only: synchronization is the publication notification,
        // not a sleep or repeated polling of the result queue.
        receive.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(wake.take());
        let result = service.poll();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].token, token);
        assert!(service.poll().is_empty());
        service.cancel();
    }
    service.request_stop();
    service.submit(preparation(field("The update"), 3, 1, None));
    assert!(service.poll().is_empty());
    assert!(receive.try_recv().is_err());
}

#[derive(Clone, Copy, Default)]
enum Outcome {
    #[default]
    Applied,
    AppliedNoGeometry,
    Dispatched,
    Rejected,
    Indeterminate,
    WrongReadback,
    Error,
}
struct NativeState {
    snapshot: Option<Snapshot>,
    revision: u64,
    notification_revision: u64,
    input_at: Option<Instant>,
    secure: Option<bool>,
    claim_valid: bool,
    hook: Option<ShortcutHandler>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
    outcome: Outcome,
    edit_readback: Option<Snapshot>,
    edits: Vec<String>,
    finished: Vec<bool>,
    replay_tab_on_finish: bool,
    replay_tab_admitted: Option<bool>,
    ui_callback: Option<Arc<dyn Fn(String) + Send + Sync>>,
    capture_count: usize,
    capture_time: Option<(Rc<RefCell<Instant>>, Duration)>,
    capture_unavailable: bool,
    capture_error: bool,
    transient_capture: bool,
    transient_capture_observed: bool,
    transient_scope_valid: bool,
    transient_checks: usize,
    dispatched_scope: Option<(Snapshot, u64)>,
    notify_during_capture: bool,
    notify_during_transient_proof: bool,
    stop_calls: usize,
    stop_failures: usize,
    shortcuts: bool,
    start_failures: usize,
    start_calls: usize,
    configure_failures: usize,
    docs: Option<Value>,
    docs_reads: usize,
    metadata: Option<Foreground>,
    enables: usize,
    context: Option<ContextTicket>,
    configured: Config,
    native_available: bool,
    native_clock: Option<Rc<RefCell<Instant>>>,
    native_preedit: Option<platform::NativePreedit>,
    native_choices: Option<platform::NativeChoices>,
    native_choice_limit: usize,
    native_choice_rows: Option<Vec<String>>,
    client_owned: bool,
    client_pending: bool,
    client_arm: bool,
    host_events: Vec<platform::NativeHostEvent>,
}
struct Native(Rc<RefCell<NativeState>>);
impl NativeBridge for Native {
    fn configure(&mut self, c: &Config) -> Result<()> {
        let mut s = self.0.borrow_mut();
        if s.configure_failures > 0 {
            s.configure_failures -= 1;
            return Err(anyhow!("private native configuration"));
        }
        s.configured = c.clone();
        Ok(())
    }
    fn capture(&mut self) -> Result<Option<Snapshot>> {
        let mut s = self.0.borrow_mut();
        s.capture_count += 1;
        if let Some((clock, duration)) = &s.capture_time {
            *clock.borrow_mut() += *duration;
        }
        let result = if s.capture_error {
            Err(anyhow!("SYNTHETIC_PRIVATE_CAPTURE_ERROR"))
        } else {
            Ok(if s.client_pending || s.capture_unavailable {
                None
            } else {
                s.snapshot.clone()
            })
        };
        s.transient_capture_observed =
            matches!(&result, Ok(None)) && s.capture_unavailable && s.transient_capture;
        let wake = if s.notify_during_capture {
            s.notify_during_capture = false;
            s.notification_revision += 1;
            s.wake.clone()
        } else {
            None
        };
        drop(s);
        if let Some(wake) = wake {
            wake();
        }
        result
    }
    fn pending_edit_capture_is_transient(
        &mut self,
        before: &Snapshot,
        user_revision: u64,
    ) -> bool {
        let mut s = self.0.borrow_mut();
        s.transient_checks += 1;
        let current_capture = std::mem::take(&mut s.transient_capture_observed);
        let valid = current_capture
            && s.transient_scope_valid
            && s.secure == Some(false)
            && s.revision == user_revision
            && s.dispatched_scope
                .as_ref()
                .is_some_and(|(posted, revision)| {
                    *revision == user_revision
                        && posted.same_key(before)
                        && posted.same_authority(before)
                })
            && s.snapshot.as_ref().is_some_and(|current| {
                current.same_authority(before)
                    && !current.protected
                    && current.selection_length == 0
                    && current.can_replace == before.can_replace
                    && current.can_replace_emoji == before.can_replace_emoji
                    && current.on_demand_only == before.on_demand_only
                    && current.multiline == before.multiline
            });
        let wake = if s.notify_during_transient_proof {
            s.notify_during_transient_proof = false;
            s.notification_revision += 1;
            s.wake.clone()
        } else {
            None
        };
        drop(s);
        if let Some(wake) = wake {
            wake();
        }
        valid
    }
    fn context_ticket(
        &mut self,
        snapshot: &Snapshot,
    ) -> Result<Option<Box<dyn platform::DetachedContextRead>>> {
        Ok(self
            .0
            .borrow()
            .context
            .as_ref()
            .filter(|ticket| ticket.matches_snapshot(snapshot))
            .cloned()
            .map(|ticket| Box::new(ticket) as Box<dyn platform::DetachedContextRead>))
    }
    fn foreground(&mut self) -> Result<Option<Foreground>> {
        let s = self.0.borrow();
        Ok(s.metadata.clone().or_else(|| {
            s.snapshot.as_ref().map(|s| Foreground {
                app_id: s.app_id.clone(),
                domain: s.domain.clone(),
                window_id: s.window_id.clone(),
                window_pid: s.window_pid,
                ..Default::default()
            })
        }))
    }
    fn insert(&mut self, s: &Snapshot, text: &str) -> Result<EditOutcome> {
        self.replace_range(s, s.caret, 0, text)
    }
    fn replace_range(
        &mut self,
        before: &Snapshot,
        start: usize,
        length: usize,
        text: &str,
    ) -> Result<EditOutcome> {
        let mut s = self.0.borrow_mut();
        s.edits.push(text.into());
        let expected = edit_snapshot(before, start, length, text).unwrap();
        s.dispatched_scope =
            matches!(s.outcome, Outcome::Dispatched).then(|| (before.clone(), s.revision));
        Ok(match s.outcome {
            Outcome::Applied => {
                let readback = s.edit_readback.take().unwrap_or(expected);
                s.snapshot = Some(readback.clone());
                EditOutcome::Applied(readback)
            }
            Outcome::AppliedNoGeometry => {
                let mut readback = expected;
                readback.caret_rect = None;
                readback.inline_render = None;
                readback.native_inline = false;
                readback.native_anchor.clear();
                s.snapshot = Some(readback.clone());
                EditOutcome::Applied(readback)
            }
            Outcome::Dispatched => EditOutcome::Dispatched,
            Outcome::Rejected => EditOutcome::Rejected,
            Outcome::Indeterminate => EditOutcome::Indeterminate,
            Outcome::WrongReadback => EditOutcome::Applied(before.clone()),
            Outcome::Error => return Err(anyhow!("SYNTHETIC_PRIVATE_NATIVE_ERROR")),
        })
    }
    fn replace_emoji_range(
        &mut self,
        before: &Snapshot,
        start: usize,
        length: usize,
        text: &str,
    ) -> Result<EditOutcome> {
        if !before.can_replace && !before.can_replace_emoji {
            return Ok(EditOutcome::Rejected);
        }
        self.replace_range(before, start, length, text)
    }
    fn range_rect(&mut self, _: &Snapshot, _: usize, _: usize) -> Result<Option<core::Rect>> {
        Ok(Some([10., 20., 40., 18.]))
    }
    fn writing_review_replacement_supported(&self, snapshot: &Snapshot) -> bool {
        snapshot.can_replace
            || (snapshot.app_id == WHATSAPP_APP_ID && snapshot.can_replace_emoji)
    }
    fn focused_context(
        &mut self,
        _: &Snapshot,
        _: &dyn Fn() -> bool,
        _: usize,
    ) -> Result<ContextRead> {
        Ok(ContextRead::blocked("accessibility"))
    }
    fn start_shortcuts(&mut self, callback: ShortcutHandler) -> Result<()> {
        let mut s = self.0.borrow_mut();
        s.hook = Some(callback);
        s.start_calls += 1;
        if s.start_failures > 0 {
            s.start_failures -= 1;
            Err(anyhow!("private native startup"))
        } else {
            Ok(())
        }
    }
    fn set_shortcuts_enabled(&mut self, enabled: bool) {
        self.0.borrow_mut().shortcuts = enabled;
    }
    fn set_input_callback(&mut self, callback: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.0.borrow_mut().wake = callback;
    }
    fn bind_native_ui(&mut self, callback: Option<Arc<dyn Fn(String) + Send + Sync>>) {
        self.0.borrow_mut().ui_callback = callback;
    }
    fn client_owns_actions(&self) -> bool {
        self.0.borrow().client_owned
    }
    fn native_edit_pending(&self) -> bool {
        self.0.borrow().client_owned && self.0.borrow().client_pending
    }
    fn present_client_offer(
        &mut self,
        offer: &platform::NativeClientOffer<'_>,
    ) -> Result<Option<platform::NativeHostPresentation>> {
        if !self.0.borrow().client_owned {
            return Ok(None);
        }
        if matches!(offer.mode, "completion" | "correction") {
            let mut state = self.0.borrow_mut();
            if !state.native_available
                || state
                    .snapshot
                    .as_ref()
                    .is_none_or(|s| s.native_anchor != offer.snapshot.native_anchor)
            {
                return Ok(None);
            }
            let now = state
                .native_clock
                .as_ref()
                .map_or_else(Instant::now, |clock| *clock.borrow());
            let receipt = platform::NativePreedit {
                anchor: offer.snapshot.native_anchor.clone(),
                text: offer.text.into(),
                revision: state.revision,
                expires_at: now + Duration::from_secs(2),
            };
            state.native_preedit = Some(receipt.clone());
            Ok(Some(platform::NativeHostPresentation::Preedit(receipt)))
        } else {
            Ok(self
                .present_choices(&offer.snapshot.native_anchor, offer.values)?
                .map(platform::NativeHostPresentation::Choices))
        }
    }
    fn arm_client_offer(
        &mut self,
        acceptance: &platform::NativeClientAcceptance<'_>,
    ) -> Result<bool> {
        Ok(self.0.borrow().client_arm
            && match acceptance.presentation {
                platform::NativeHostPresentation::Preedit(receipt) => {
                    self.native_preedit_valid(receipt)
                }
                platform::NativeHostPresentation::Choices(receipt) => {
                    self.native_choices_valid(receipt)
                }
            })
    }
    fn drain_host_events(&mut self) -> Vec<platform::NativeHostEvent> {
        std::mem::take(&mut self.0.borrow_mut().host_events)
    }
    fn native_preedit_valid(&self, receipt: &platform::NativePreedit) -> bool {
        let state = self.0.borrow();
        let now = state
            .native_clock
            .as_ref()
            .map_or_else(Instant::now, |clock| *clock.borrow());
        state.client_owned
            && state.native_available
            && state.secure == Some(false)
            && now < receipt.expires_at
            && state.revision == receipt.revision
            && state.native_preedit.as_ref().is_some_and(|current| {
                current.anchor == receipt.anchor
                    && current.text == receipt.text
                    && current.revision == receipt.revision
                    && current.expires_at == receipt.expires_at
            })
    }
    fn present_choices(
        &mut self,
        anchor: &str,
        values: &[String],
    ) -> Result<Option<platform::NativeChoices>> {
        let mut state = self.0.borrow_mut();
        if !state.native_available
            || state.native_choice_limit == 0
            || state
                .snapshot
                .as_ref()
                .is_none_or(|s| s.native_anchor != anchor)
        {
            return Ok(None);
        }
        let now = state
            .native_clock
            .as_ref()
            .map_or_else(Instant::now, |clock| *clock.borrow());
        let count = values.len().min(state.native_choice_limit);
        let receipt = platform::NativeChoices {
            anchor: anchor.into(),
            values: state
                .native_choice_rows
                .clone()
                .unwrap_or_else(|| values[..count].to_vec()),
            revision: state.revision,
            expires_at: now + Duration::from_secs(2),
        };
        state.native_choices = Some(receipt.clone());
        Ok(Some(receipt))
    }
    fn native_choices_valid(&self, receipt: &platform::NativeChoices) -> bool {
        let state = self.0.borrow();
        let now = state
            .native_clock
            .as_ref()
            .map_or_else(Instant::now, |clock| *clock.borrow());
        state.native_available
            && state.secure == Some(false)
            && now < receipt.expires_at
            && state.revision == receipt.revision
            && state.native_choices.as_ref().is_some_and(|current| {
                current.anchor == receipt.anchor
                    && current.values == receipt.values
                    && current.revision == receipt.revision
                    && current.expires_at == receipt.expires_at
            })
    }
    fn hide_native(&mut self) -> Result<()> {
        let mut state = self.0.borrow_mut();
        state.native_preedit = None;
        state.native_choices = None;
        Ok(())
    }
    fn finish_input(&mut self, accepted: bool) -> Result<()> {
        let hook = {
            let mut native = self.0.borrow_mut();
            native.finished.push(accepted);
            std::mem::take(&mut native.replay_tab_on_finish)
                .then(|| native.hook.clone().unwrap())
        };
        if let Some(hook) = hook {
            self.0.borrow_mut().replay_tab_admitted = Some(hook(Action::Word));
        }
        Ok(())
    }
    fn input_claim_valid(&self) -> bool {
        self.0.borrow().claim_valid
    }
    fn input_revision(&self) -> u64 {
        let native = self.0.borrow();
        native.revision.wrapping_add(native.notification_revision)
    }
    fn user_input_revision(&self) -> u64 {
        self.0.borrow().revision
    }
    fn input_timestamp(&self) -> Option<Instant> {
        self.0.borrow().input_at
    }
    fn secure_input_enabled(&self) -> Option<bool> {
        self.0.borrow().secure
    }
    fn request_permission(&mut self, _: &str) -> Result<Permission> {
        Ok(Permission::Unknown)
    }
    fn status(&self) -> Value {
        json!({"native":"synthetic consumer"})
    }
    fn stop(&mut self) -> Result<()> {
        let mut s = self.0.borrow_mut();
        s.stop_calls += 1;
        if s.stop_failures > 0 {
            s.stop_failures -= 1;
            Err(anyhow!("private detail"))
        } else {
            Ok(())
        }
    }
    fn atomic_replacement_supported(&self) -> bool {
        true
    }
    fn docs_hint(&mut self) -> Result<Option<Value>> {
        let mut s = self.0.borrow_mut();
        s.docs_reads += 1;
        Ok(s.docs.clone())
    }
    fn enable_docs_accessibility(&mut self, _: &str) -> Result<Value> {
        self.0.borrow_mut().enables += 1;
        Ok(json!({"status":"unknown"}))
    }
}
#[derive(Default)]
struct WorkerState {
    events: Vec<WorkerEvent>,
    terminal_reports: VecDeque<TerminalReport>,
    submitted: Vec<(Config, String, String, GenerationOptions)>,
    prepared: usize,
    proceeds: Vec<u64>,
    cancelled: usize,
    released: usize,
    stopped: bool,
    stop_calls: usize,
    release_ticket: Option<ReleaseTicket>,
    validation_enabled: bool,
    validation_auto: bool,
    hold_release: bool,
    validation_configs: Vec<Config>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
    publication_after_poll: Option<WorkerEvent>,
    shortcut_after_poll: Option<ShortcutHandler>,
    shortcut_admissions: Vec<bool>,
}
struct Inference(Rc<RefCell<WorkerState>>);
impl Worker for Inference {
    fn prepare(&mut self, _: &Config) -> Result<u64> {
        self.0.borrow_mut().prepared += 1;
        Ok(0)
    }
    fn submit(&mut self, c: &Config, p: &str, s: &str, o: &GenerationOptions) -> Result<u64> {
        let mut w = self.0.borrow_mut();
        w.submitted.push((c.clone(), p.into(), s.into(), o.clone()));
        Ok(w.submitted.len() as u64)
    }
    fn proceed(&mut self, id: u64) -> Result<()> {
        self.0.borrow_mut().proceeds.push(id);
        Ok(())
    }
    fn poll(&mut self) -> Vec<WorkerEvent> {
        let (events, wake, shortcut) = {
            let mut state = self.0.borrow_mut();
            let events = std::mem::take(&mut state.events);
            let wake = state.publication_after_poll.take().and_then(|event| {
                state.events.push(event);
                state.wake.clone()
            });
            (events, wake, state.shortcut_after_poll.take())
        };
        if let Some(wake) = wake {
            wake();
        }
        if let Some(shortcut) = shortcut {
            let admitted = shortcut(Action::Word);
            self.0.borrow_mut().shortcut_admissions.push(admitted);
        }
        events
    }
    fn take_terminal_report(&mut self) -> Option<TerminalReport> {
        self.0.borrow_mut().terminal_reports.pop_front()
    }
    fn cancel(&mut self) -> Result<()> {
        self.0.borrow_mut().cancelled += 1;
        Ok(())
    }
    fn release(&mut self) -> Result<ReleaseTicket> {
        let ticket = WorkerClient::new()?.release()?;
        let mut state = self.0.borrow_mut();
        state.released += 1;
        state.release_ticket = Some(ticket);
        Ok(ticket)
    }
    fn release_complete(&self, ticket: ReleaseTicket) -> bool {
        let state = self.0.borrow();
        !state.hold_release && state.release_ticket == Some(ticket)
    }
    fn prepare_for_validation(
        &mut self,
        config: &Config,
        ticket: ReleaseTicket,
    ) -> Result<std::num::NonZeroU64> {
        let mut state = self.0.borrow_mut();
        ensure!(
            state.release_ticket.take() == Some(ticket),
            "Fresh release required."
        );
        ensure!(
            state.validation_enabled,
            "Fresh validation unavailable; ordinary prepare returns zero."
        );
        state.validation_configs.push(config.clone());
        let id = 10000 + state.validation_configs.len() as u64;
        if state.validation_auto {
            state.events.extend([
                WorkerEvent::new("prepared", id),
                WorkerEvent::new("done", id),
            ]);
        }
        Ok(std::num::NonZeroU64::new(id).unwrap())
    }
    fn set_wakeup(&mut self, callback: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.0.borrow_mut().wake = callback;
    }
    fn set_idle_timeout(&mut self, _: u32) {}
    fn status(&self) -> Value {
        json!({"state":"idle","worker_pid":null,"terminating":false,"release_complete":true})
    }
    fn request_stop(&mut self) -> Result<()> {
        self.0.borrow_mut().stop_calls += 1;
        Ok(())
    }
    fn is_stopped(&mut self) -> bool {
        self.0.borrow().stopped
    }
}
#[derive(Default)]
struct Stored {
    unlocked: bool,
    unlock_fail: bool,
    records: Vec<(String, String, String, Vec<(usize, usize)>)>,
    stats: Vec<(String, bool)>,
    deletes: usize,
    locked: usize,
    recorded_ids: Vec<String>,
    retention_ids: Vec<String>,
    retention_calls: usize,
}
struct Memory(Arc<Mutex<Stored>>);
impl Storage for Memory {
    fn retain_since(
        &mut self,
        _: chrono::DateTime<chrono::Utc>,
    ) -> Result<crate::storage::RetentionResult> {
        let mut store = locked(&self.0);
        store.retention_calls += 1;
        Ok(crate::storage::RetentionResult {
            deleted_ids: std::mem::take(&mut store.retention_ids),
            unknown_timestamp_count: 0,
        })
    }
    fn unlock(&mut self) -> Result<()> {
        let mut s = locked(&self.0);
        if s.unlock_fail {
            return Err(anyhow!("secret key failure"));
        }
        s.unlocked = true;
        Ok(())
    }
    fn lock(&mut self) {
        let mut s = locked(&self.0);
        s.unlocked = false;
        s.locked += 1;
    }
    fn record(
        &mut self,
        id: &str,
        app: &str,
        host: &str,
        text: &str,
        spans: &[(usize, usize)],
    ) -> Result<()> {
        locked(&self.0).recorded_ids.push(id.into());
        locked(&self.0)
            .records
            .push((app.into(), host.into(), text.into(), spans.into()));
        Ok(())
    }
    fn acceptance(&mut self, _: &str, text: &str, new: bool) -> Result<()> {
        locked(&self.0).stats.push((text.into(), new));
        Ok(())
    }
    fn personalization(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: u32,
        _: &dyn Fn(&str, &str) -> bool,
    ) -> Result<String> {
        Ok(String::new())
    }
    fn delete(&mut self, _: Option<&str>, _: Option<&str>, _: bool) -> Result<usize> {
        let mut s = locked(&self.0);
        let n = s.records.len();
        s.records.clear();
        s.deletes += 1;
        Ok(n)
    }
    fn counts(&self, _: bool) -> Result<Value> {
        Ok(json!({"available":true,"apps":{},"domains":{}}))
    }
    fn info(&self) -> Result<Value> {
        Ok(json!({"count":locked(&self.0).records.len()}))
    }
    fn statistics(&self, _: &str, _: &str) -> Result<Value> {
        Ok(json!({"acceptances":locked(&self.0).stats.len()}))
    }
    fn clear_statistics(&mut self) -> Result<()> {
        locked(&self.0).stats.clear();
        Ok(())
    }
}
#[derive(Default)]
struct PreparationQueue {
    pending: Option<Preparation>,
    results: Vec<Prepared>,
    context_updates: Vec<ContextUpdate>,
    prefetched: usize,
    cancelled: usize,
    stopped: bool,
}
struct PreparationConsumer(Rc<RefCell<PreparationQueue>>);
impl Preparer for PreparationConsumer {
    fn submit(&mut self, p: Preparation) {
        self.0.borrow_mut().pending = Some(p);
    }
    fn prefetch(&mut self, _: ContextPreparation) {
        self.0.borrow_mut().prefetched += 1;
    }
    fn context_updates(&mut self) -> Vec<ContextUpdate> {
        std::mem::take(&mut self.0.borrow_mut().context_updates)
    }
    fn cancel(&mut self) {
        let mut p = self.0.borrow_mut();
        p.cancelled += 1;
        p.pending = None;
    }
    fn poll(&mut self) -> Vec<Prepared> {
        std::mem::take(&mut self.0.borrow_mut().results)
    }
    fn request_stop(&mut self) {}
    fn is_stopped(&mut self) -> bool {
        self.0.borrow().stopped
    }
}
struct Time(Rc<RefCell<Instant>>);
impl Clock for Time {
    fn now(&self) -> Instant {
        *self.0.borrow()
    }
}
struct Services(Rc<RefCell<system::PowerStatus>>);
impl Readers for Services {
    fn power(&mut self) -> system::PowerStatus {
        self.0.borrow().clone()
    }
    fn persist(&mut self, _: &Config) -> Result<()> {
        Ok(())
    }
}
struct PersistedServices(std::path::PathBuf);
impl Readers for PersistedServices {
    fn power(&mut self) -> system::PowerStatus {
        system::PowerStatus::default()
    }
    fn persist(&mut self, config: &Config) -> Result<()> {
        config::save_config_to(config, &self.0)
    }
}
#[derive(Default)]
struct SpellState {
    ready: bool,
    suspected: bool,
    replacement: String,
    close_calls: usize,
    release: bool,
    language: String,
}
struct Dictionary(Arc<Mutex<SpellState>>);
impl Spelling for Dictionary {
    fn set_language(&self, language: &str) -> Result<()> {
        locked(&self.0).language = language.into();
        Ok(())
    }
    fn assess(&self, s: &Snapshot) -> Option<SpellingResult> {
        let state = locked(&self.0);
        state.ready.then(|| SpellingResult {
            key: s.key(),
            authority: s.authority(),
            start: 0,
            length: s.caret,
            word: s.prefix().into(),
            replacement: state.replacement.clone(),
            suspected: state.suspected,
            language: "en".into(),
            reason: "native fixture".into(),
            finished: true,
        })
    }
    fn invalidate(&self) {}
    fn close(&self) -> bool {
        let mut s = locked(&self.0);
        s.close_calls += 1;
        s.release
    }
    fn is_stopped(&self) -> bool {
        locked(&self.0).release
    }
}
struct Harness {
    engine: Engine,
    native: Rc<RefCell<NativeState>>,
    worker: Rc<RefCell<WorkerState>>,
    preparation: Rc<RefCell<PreparationQueue>>,
    storage: Arc<Mutex<Stored>>,
    time: Rc<RefCell<Instant>>,
    power: Rc<RefCell<system::PowerStatus>>,
}
fn field(text: &str) -> Snapshot {
    Snapshot {
        app_id: "writer".into(),
        field_id: "body".into(),
        text: text.into(),
        caret: text.chars().count(),
        caret_rect: Some([10., 20., 1., 18.]),
        field_rect: Some([0., 0., 500., 80.]),
        native_anchor: "verified".into(),
        native_inline: true,
        window_id: "window-1".into(),
        window_revision: "document-1".into(),
        window_pid: 42,
        ..Default::default()
    }
}
fn whatsapp_field(text: &str) -> Snapshot {
    Snapshot {
        app_id: WHATSAPP_APP_ID.into(),
        can_replace: false,
        can_replace_emoji: true,
        native_inline: false,
        native_anchor: String::new(),
        inline_render: Some(InlineRender {
            font_name: "Fixture".into(),
            font_size: 14.,
            baseline: 34.,
            clip_rect: [0., 0., 500., 80.],
            ascent: 12.,
            descent: 3.,
            source: "native".into(),
            ..Default::default()
        }),
        ..field(text)
    }
}
fn harness(config: Config, spelling: Option<Arc<dyn Spelling>>) -> Harness {
    harness_start(config, spelling, 0)
}
fn native_state(config: &Config, start_failures: usize) -> Rc<RefCell<NativeState>> {
    Rc::new(RefCell::new(NativeState {
        snapshot: Some(field("The update")),
        revision: 1,
        notification_revision: 0,
        input_at: None,
        secure: Some(false),
        claim_valid: true,
        hook: None,
        wake: None,
        ui_callback: None,
        outcome: Outcome::Applied,
        edit_readback: None,
        edits: Vec::new(),
        finished: Vec::new(),
        replay_tab_on_finish: false,
        replay_tab_admitted: None,
        capture_count: 0,
        capture_time: None,
        capture_unavailable: false,
        capture_error: false,
        transient_capture: false,
        transient_capture_observed: false,
        transient_scope_valid: true,
        transient_checks: 0,
        dispatched_scope: None,
        notify_during_capture: false,
        notify_during_transient_proof: false,
        stop_calls: 0,
        stop_failures: 0,
        shortcuts: false,
        start_failures,
        start_calls: 0,
        configure_failures: 0,
        docs: None,
        docs_reads: 0,
        metadata: None,
        enables: 0,
        context: None,
        configured: config.clone(),
        native_available: false,
        native_clock: None,
        native_preedit: None,
        native_choices: None,
        native_choice_limit: 0,
        native_choice_rows: None,
        client_owned: false,
        client_pending: false,
        client_arm: true,
        host_events: Vec::new(),
    }))
}
fn harness_start(
    config: Config,
    spelling: Option<Arc<dyn Spelling>>,
    start_failures: usize,
) -> Harness {
    let native = native_state(&config, start_failures);
    harness_native(config, spelling, native, None)
}
fn harness_native(
    config: Config,
    spelling: Option<Arc<dyn Spelling>>,
    native: Rc<RefCell<NativeState>>,
    factory: Option<NativeFactory>,
) -> Harness {
    let worker = Rc::new(RefCell::new(WorkerState::default()));
    let preparation = Rc::new(RefCell::new(PreparationQueue::default()));
    let storage = Arc::new(Mutex::new(Stored::default()));
    let time = Rc::new(RefCell::new(Instant::now()));
    let power = Rc::new(RefCell::new(system::PowerStatus::default()));
    let storage_owner: SharedStorage = Arc::new(Mutex::new(Box::new(Memory(storage.clone()))));
    let worker_owner: Box<dyn Worker> = Box::new(Inference(worker.clone()));
    let preparation_owner: Box<dyn Preparer> =
        Box::new(PreparationConsumer(preparation.clone()));
    let readers: Box<dyn Readers> = Box::new(Services(power.clone()));
    let clock: Box<dyn Clock> = Box::new(Time(time.clone()));
    let epoch = Arc::new(AtomicU64::new(1));
    let engine = match factory {
        Some(factory) => Engine::with_native_factory(
            config,
            worker_owner,
            storage_owner,
            preparation_owner,
            spelling,
            readers,
            clock,
            epoch,
            factory,
        ),
        None => Engine::new(
            config,
            Box::new(Native(native.clone())),
            worker_owner,
            storage_owner,
            preparation_owner,
            spelling,
            readers,
            clock,
            epoch,
        ),
    }
    .unwrap();
    Harness {
        engine,
        native,
        worker,
        preparation,
        storage,
        time,
        power,
    }
}
impl Harness {
    fn elapse(&mut self, millis: u64) {
        *self.time.borrow_mut() += Duration::from_millis(millis);
    }
    fn type_text(&mut self, text: &str, capture_delay_ms: u64) {
        let wake = {
            let mut native = self.native.borrow_mut();
            native.snapshot = Some(field(text));
            native.revision += 1;
            native.input_at = Some(self.engine.now());
            native.wake.clone().unwrap()
        };
        wake();
        self.elapse(capture_delay_ms);
        self.engine.tick();
    }
    fn observe(&mut self) {
        self.elapse(101);
        self.engine.tick();
    }
    fn force(&mut self) {
        self.engine.command(Command::Action(Action::Force));
        self.engine.tick();
    }
    fn prepared(&mut self) {
        let p = self
            .preparation
            .borrow_mut()
            .pending
            .take()
            .expect("queued preparation");
        self.preparation.borrow_mut().results.push(Prepared {
            token: p.token,
            epoch: p.epoch,
            options: GenerationOptions::default(),
            context_status: "off".into(),
            context_diagnostic: ContextPreparationDiagnostic::default(),
            warning: String::new(),
            reference_expires: None,
        });
        self.engine.tick();
    }
    fn response(&mut self, kind: &str, text: &str, final_: bool) {
        let id = self.worker.borrow().submitted.len() as u64;
        self.worker.borrow_mut().events.push(WorkerEvent {
            id,
            kind: kind.into(),
            text: text.into(),
            final_,
            model_loaded: true,
            message: String::new(),
            metrics: None,
        });
        self.engine.tick();
    }
    fn offer(&mut self, text: &str) {
        self.force();
        self.prepared();
        self.response("ready", "", false);
        self.response("result", text, true);
    }
    fn drawn(&mut self, visible: &str, mode: &str) {
        let s = self.native.borrow().snapshot.clone().unwrap();
        let native_revision = self.native.borrow().revision;
        let completion_view = mode == "completion"
            || (mode == "alternatives"
                && self.engine.choices.as_ref().is_some_and(|c| c.anchored));
        let revision = if completion_view {
            self.engine
                .completion_offer
                .map_or(native_revision, |offer| offer.serial)
        } else {
            native_revision
        };
        self.engine.command(Command::PresentationResult {
            key: s.key(),
            authority: s.authority(),
            revision,
            visible_text: visible.into(),
            mode: mode.into(),
        });
    }
    fn acknowledge_offer(&mut self, event: &Value) {
        self.engine.command(Command::PresentationResult {
            key: serde_json::from_value(event["key"].clone()).unwrap(),
            authority: serde_json::from_value(event["authority"].clone()).unwrap(),
            revision: event["revision"].as_u64().unwrap(),
            visible_text: event["text"].as_str().unwrap().into(),
            mode: event["mode"].as_str().unwrap().into(),
        });
    }
    fn invoke_hook(&self, action: Action) -> bool {
        let callback = self.native.borrow().hook.clone().unwrap();
        callback(action)
    }
}

#[test]
fn publication_racing_ready_drain_rearms_the_next_owner_turn() {
    let mut h = harness(Config::default(), None);
    h.force();
    h.prepared();
    h.engine.drain_events();
    let controller = Controller::with_engine(h.engine).unwrap();
    controller.set_wakeup(Some(Arc::new(|| {})));
    {
        let mut worker = h.worker.borrow_mut();
        worker.events.push(WorkerEvent::new("ready", 1));
        worker.publication_after_poll = Some(WorkerEvent {
            text: " ready tomorrow".into(),
            final_: true,
            ..WorkerEvent::new("result", 1)
        });
    }
    controller.engine.borrow().wake.signal();
    let first = controller.poll_ready();
    assert_eq!(h.worker.borrow().proceeds, [1]);
    assert!(!first.iter().any(|event| event["type"] == "suggestion"));
    assert!(
        controller
            .poll_ready()
            .iter()
            .any(|event| event["type"] == "suggestion" && event["text"] == " ready tomorrow")
    );
    assert!(controller.poll_ready().is_empty());
}

#[test]
fn ready_context_completion_does_not_restart_prefetch_after_its_lease_expires() {
    let mut h = harness(
        Config {
            screen_context: true,
            debounce_ms: 1000,
            ..Config::default()
        },
        None,
    );
    let snapshot = h.native.borrow().snapshot.clone().unwrap();
    h.native.borrow_mut().context = Some(ContextTicket {
        snapshot: snapshot.clone(),
        gate: None,
        entered: None,
        text: "Optional reference".into(),
    });
    h.observe();
    assert_eq!(h.preparation.borrow().prefetched, 1);
    h.preparation
        .borrow_mut()
        .context_updates
        .push(ContextUpdate {
            epoch: h.engine.current_epoch(),
            key: snapshot.key(),
            authority: snapshot.authority(),
            status: "ready".into(),
        });
    let captures = h.native.borrow().capture_count;
    let controller = Controller::with_engine(h.engine).unwrap();
    controller.engine.borrow().wake.signal();
    controller.poll_ready();
    assert_eq!(controller.status()["context_status"], "ready");
    *h.time.borrow_mut() += Duration::from_secs(3);
    controller.engine.borrow().wake.signal();
    controller.poll_ready();
    assert_eq!(h.preparation.borrow().prefetched, 1);
    assert!(h.preparation.borrow().pending.is_none());
    assert!(h.worker.borrow().submitted.is_empty());
    assert_eq!(h.native.borrow().capture_count, captures);
    controller.poll();
    assert_eq!(h.preparation.borrow().prefetched, 2);
}

#[test]
fn ready_turn_consumes_publications_without_routine_work_and_flush_preserves_wake() {
    let mut h = harness(
        Config {
            idle_release_seconds: 0,
            ..Config::default()
        },
        None,
    );
    h.force();
    let request = h.preparation.borrow_mut().pending.take().unwrap();
    h.preparation.borrow_mut().results.push(Prepared {
        token: request.token,
        epoch: request.epoch,
        options: GenerationOptions::default(),
        context_status: "off".into(),
        context_diagnostic: ContextPreparationDiagnostic::default(),
        warning: String::new(),
        reference_expires: None,
    });
    let prepared = h.worker.borrow().prepared;
    *h.power.borrow_mut() = system::PowerStatus {
        available: true,
        has_battery: true,
        on_battery: true,
        charging: None,
        percent: None,
    };
    h.elapse(6000);
    let controller = Controller::with_engine(h.engine).unwrap();
    controller.engine.borrow().wake.signal();
    controller.flush_commands();
    assert!(h.worker.borrow().submitted.is_empty());
    controller.poll_ready();
    assert_eq!(h.worker.borrow().submitted.len(), 1);
    assert_eq!(h.worker.borrow().prepared, prepared);
    assert_eq!(controller.status()["on_battery"], false);

    h.worker
        .borrow_mut()
        .events
        .push(WorkerEvent::new("ready", 1));
    controller.engine.borrow().wake.signal();
    controller.flush_commands();
    assert!(h.worker.borrow().proceeds.is_empty());
    controller.poll_ready();
    assert_eq!(h.worker.borrow().proceeds, vec![1]);
    h.worker.borrow_mut().events.push(WorkerEvent {
        text: " ready tomorrow".into(),
        final_: true,
        ..WorkerEvent::new("result", 1)
    });
    controller.engine.borrow().wake.signal();
    assert!(
        controller
            .poll_ready()
            .iter()
            .any(|event| event["type"] == "suggestion" && event["text"] == " ready tomorrow")
    );
    assert_eq!(h.worker.borrow().prepared, prepared);
    assert_eq!(controller.status()["on_battery"], false);
    let captures = h.native.borrow().capture_count;
    controller.engine.borrow().wake.signal();
    controller.poll_ready();
    assert_eq!(h.native.borrow().capture_count, captures);
    assert!(h.preparation.borrow().pending.is_none());
    controller.poll();
    assert_eq!(controller.status()["on_battery"], true);
}

#[test]
fn command_only_presentation_acknowledgement_rechecks_native_authority() {
    let mut h = harness(Config::default(), None);
    h.offer(" ready tomorrow");
    let offer = h
        .engine
        .drain_events()
        .into_iter()
        .find(|event| event["type"] == "suggestion" && event["text"] == " ready tomorrow")
        .unwrap();
    let controller = Controller::with_engine(h.engine).unwrap();
    // No native notification or periodic capture is needed to reject a stale receipt.
    h.native.borrow_mut().snapshot = Some(field("An unrelated field"));
    controller
        .send(Command::PresentationResult {
            key: serde_json::from_value(offer["key"].clone()).unwrap(),
            authority: serde_json::from_value(offer["authority"].clone()).unwrap(),
            revision: offer["revision"].as_u64().unwrap(),
            visible_text: " ready tomorrow".into(),
            mode: "completion".into(),
        })
        .unwrap();
    controller.flush_commands();
    let hook = h.native.borrow().hook.clone().unwrap();
    assert!(!hook(Action::All));
    assert!(h.native.borrow().edits.is_empty());
    assert!(h.preparation.borrow().pending.is_none());
}

#[test]
fn ready_configuration_completion_keeps_validation_events_owned() {
    let h = harness(
        Config {
            model_id: String::new(),
            model_path: "/owned/model.gguf".into(),
            idle_release_seconds: 0,
            ..Config::default()
        },
        None,
    );
    h.worker.borrow_mut().validation_enabled = true;
    h.worker.borrow_mut().validation_auto = true;
    h.worker.borrow_mut().hold_release = true;
    let controller = Controller::with_engine(h.engine).unwrap();
    let mut draft = SettingsDraft::new(&controller.config()).unwrap();
    draft.set("acceleration", json!("cpu")).unwrap();
    let pending = controller.apply_settings(draft, false).unwrap();
    controller.engine.borrow().wake.signal();
    controller.poll_ready();
    assert!(pending.try_recv().unwrap().is_none());
    assert!(h.worker.borrow().validation_configs.is_empty());
    h.worker.borrow_mut().hold_release = false;
    controller.engine.borrow().wake.signal();
    controller.poll_ready();
    assert_eq!(h.worker.borrow().validation_configs.len(), 1);
    assert!(pending.try_recv().unwrap().is_none());
    controller.engine.borrow().wake.signal();
    controller.poll_ready();
    assert!(matches!(
        pending.try_recv().unwrap(),
        Some(ConfigApplyReceipt::Applied { .. })
    ));
    assert_eq!(controller.config().acceleration, "cpu");
    assert_eq!(h.worker.borrow().prepared, 0);
    assert!(h.worker.borrow().submitted.is_empty());
    assert_eq!(h.native.borrow().capture_count, 0);
}

#[test]
fn ready_turn_finishes_only_existing_retention_release() {
    let h = harness(
        Config {
            history_retention_days: 1,
            ..Config::default()
        },
        None,
    );
    h.worker.borrow_mut().hold_release = true;
    let controller = Controller::with_engine(h.engine).unwrap();
    controller.engine.borrow().wake.signal();
    controller.poll_ready();
    assert_eq!(h.worker.borrow().released, 0);
    assert_eq!(locked(&h.storage).retention_calls, 0);
    controller.poll();
    assert_eq!(h.worker.borrow().released, 1);
    controller.engine.borrow().wake.signal();
    controller.poll_ready();
    assert_eq!(locked(&h.storage).retention_calls, 0);
    h.worker.borrow_mut().hold_release = false;
    controller.engine.borrow().wake.signal();
    controller.poll_ready();
    assert_eq!(locked(&h.storage).retention_calls, 1);
    assert_eq!(h.native.borrow().capture_count, 0);
    assert!(h.worker.borrow().submitted.is_empty());
}
fn finished_migration(config: &Config, path: String) -> ModelMigration {
    let thread = thread::spawn(move || Ok(Some(path)));
    while !thread.is_finished() {
        thread::yield_now();
    }
    ModelMigration {
        cancel: models::DownloadCancellation::new(),
        thread: Some(thread),
        provider: config.provider_identity(),
        model_id: config.model_id.clone(),
        intent_generation: 0,
    }
}

fn migration_case() -> (tempfile::TempDir, Harness, std::path::PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let old = root.path().join("old-model.gguf");
    let migrated = root.path().join("retained-model.gguf");
    std::fs::write(&old, b"storage producer fixture").unwrap();
    std::fs::write(&migrated, b"storage producer fixture").unwrap();
    let config = Config {
        backend: "gguf".into(),
        model_id: String::new(),
        model_path: old.to_str().unwrap().into(),
        ..Config::default()
    };
    let mut h = harness(config, None);
    h.worker.borrow_mut().validation_enabled = true;
    h.worker.borrow_mut().validation_auto = true;
    h.engine.model_migration = Some(finished_migration(
        &h.engine.config,
        migrated.to_str().unwrap().into(),
    ));
    (root, h, migrated)
}
fn settle_config(engine: &mut Engine) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while engine.config_apply.is_some() || engine.migration_apply.is_some() {
        assert!(
            Instant::now() < deadline,
            "configuration operation did not settle"
        );
        engine.tick();
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn model_storage_completion_preserves_settings_changed_during_verification() {
    let (root, mut h, migrated) = migration_case();
    let path = root.path().join("settings.json");
    h.engine.readers = Box::new(PersistedServices(path.clone()));
    let mut latest = h.engine.config.clone();
    latest.global_enabled = false;
    latest.record_history = false;
    latest.record_unaccepted = false;
    latest
        .app_rules
        .entry("app:writer".into())
        .or_default()
        .insert("enabled".into(), json!(false));
    h.engine.apply_config(latest.clone(), false).unwrap();
    h.engine.consume_model_migration();
    settle_config(&mut h.engine);
    let saved: Config = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(saved.model_path, migrated.to_str().unwrap());
    assert!(!saved.global_enabled);
    assert!(!saved.record_history);
    assert!(!saved.record_unaccepted);
    assert_eq!(saved.app_rules, latest.app_rules);
    assert_eq!(h.engine.config.model_path, saved.model_path);
    assert!(std::path::Path::new(&latest.model_path).is_file());
}

#[test]
fn model_storage_completion_does_not_override_a_new_model_selection() {
    let (root, mut h, _) = migration_case();
    let path = root.path().join("settings.json");
    h.engine.readers = Box::new(PersistedServices(path.clone()));
    let selected = root.path().join("chosen-model.gguf");
    std::fs::write(&selected, b"new selection fixture").unwrap();
    let mut latest = h.engine.config.clone();
    latest.model_path = selected.to_str().unwrap().into();
    h.engine.apply_config(latest, false).unwrap();
    h.engine.consume_model_migration();
    assert_eq!(h.engine.config.model_path, selected.to_str().unwrap());
    assert!(!path.exists());
    assert_eq!(std::fs::read(selected).unwrap(), b"new selection fixture");
}

#[test]
fn model_storage_persist_failure_keeps_the_existing_selection() {
    let (root, mut h, migrated) = migration_case();
    let original = h.engine.config.model_path.clone();
    let not_directory = root.path().join("not-a-directory");
    std::fs::write(&not_directory, b"owned failure fixture").unwrap();
    h.engine.readers = Box::new(PersistedServices(not_directory.join("settings.json")));
    h.engine.consume_model_migration();
    settle_config(&mut h.engine);
    assert_eq!(h.engine.config.model_path, original);
    assert_eq!(h.engine.error, MODEL_STORAGE_WARNING);
    assert!(std::path::Path::new(&original).is_file());
    assert!(migrated.is_file());
}

#[test]
fn shutdown_cancels_model_storage_work_without_adopting_a_late_result() {
    let (root, mut h, _) = migration_case();
    let original = h.engine.config.model_path.clone();
    let path = root.path().join("settings.json");
    h.engine.readers = Box::new(PersistedServices(path.clone()));
    let cancel = models::DownloadCancellation::new();
    let worker_cancel = cancel.clone();
    let thread = thread::spawn(move || {
        while worker_cancel.check().is_ok() {
            thread::yield_now();
        }
        Ok(Some("must-not-be-selected.gguf".into()))
    });
    h.engine.model_migration = Some(ModelMigration {
        cancel: cancel.clone(),
        thread: Some(thread),
        provider: h.engine.config.provider_identity(),
        model_id: h.engine.config.model_id.clone(),
        intent_generation: 0,
    });
    h.engine.begin_shutdown();
    assert!(cancel.check().is_err());
    while !h
        .engine
        .model_migration
        .as_ref()
        .unwrap()
        .thread
        .as_ref()
        .unwrap()
        .is_finished()
    {
        thread::yield_now();
    }
    h.engine.consume_model_migration();
    assert_eq!(h.engine.config.model_path, original);
    assert!(!path.exists());
    assert!(std::path::Path::new(&original).is_file());
}

fn client_offer(h: &mut Harness) -> (Snapshot, platform::NativeHostPresentation) {
    {
        let mut native = h.native.borrow_mut();
        native.client_owned = true;
        native.native_available = true;
        native.native_clock = Some(h.time.clone());
    }
    h.offer(" is ready");
    let before = h.native.borrow().snapshot.clone().unwrap();
    let serial = h.engine.completion_offer.unwrap().serial;
    assert_eq!(
        h.engine
            .present_client(&before.key(), &before.authority(), serial, "completion"),
        Some(true)
    );
    let receipt = h.native.borrow().native_preedit.clone().unwrap();
    (before, platform::NativeHostPresentation::Preedit(receipt))
}
fn client_applied(
    before: &Snapshot,
    after: &Snapshot,
    receipt: &platform::NativeHostPresentation,
    at: Instant,
) -> platform::NativeHostEvent {
    platform::NativeHostEvent::Applied(platform::NativeHostEdit {
        presentation: receipt.clone(),
        before: before.clone(),
        after: after.clone(),
        start: before.caret,
        length: 0,
        text: " is ready".into(),
        action: Action::All,
        mode: "completion".into(),
        accepted_at: at,
    })
}
#[test]
fn client_confirmation_counts_once_without_reinsertion_or_global_tab() {
    let mut config = Config::default();
    config.statistics_enabled = true;
    config.trailing_space = false;
    let mut h = harness(config, None);
    let (before, receipt) = client_offer(&mut h);
    assert!(!h.invoke_hook(Action::All));
    let after = field("The update is ready");
    {
        let mut native = h.native.borrow_mut();
        native.snapshot = Some(after.clone());
        native.native_preedit = None;
        native
            .host_events
            .push(client_applied(&before, &after, &receipt, *h.time.borrow()));
        native
            .host_events
            .push(client_applied(&before, &after, &receipt, *h.time.borrow()));
    }
    h.engine.tick();
    assert_eq!(
        h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
        "The update is ready"
    );
    assert_eq!(locked(&h.storage).stats, [(" is ready".into(), true)]);
    assert!(h.native.borrow().edits.is_empty());
}
#[test]
fn client_confirmation_survives_later_input_without_repainting_old_text() {
    let mut config = Config::default();
    config.statistics_enabled = true;
    config.trailing_space = false;
    let mut h = harness(config, None);
    let (before, receipt) = client_offer(&mut h);
    let accepted_at = *h.time.borrow();
    let after = field("The update is ready");
    h.elapse(5);
    {
        let mut native = h.native.borrow_mut();
        native.snapshot = Some(field("The update is ready!"));
        native.native_preedit = None;
        native.revision += 1;
        native.input_at = Some(*h.time.borrow());
        native
            .host_events
            .push(client_applied(&before, &after, &receipt, accepted_at));
    }
    h.engine.tick();
    assert_eq!(
        h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
        "The update is ready!"
    );
    assert_eq!(
        h.engine.candidate.as_ref().unwrap().text.as_ref(),
        "The update is ready!"
    );
    assert!(h.engine.suggestion.text.is_empty());
    assert_eq!(locked(&h.storage).stats, [(" is ready".into(), true)]);
    assert!(h.native.borrow().edits.is_empty());
}
#[test]
fn pending_client_edit_preserves_its_witness_until_real_confirmation() {
    let mut config = Config::default();
    config.statistics_enabled = true;
    config.trailing_space = false;
    let mut h = harness(config, None);
    let (before, receipt) = client_offer(&mut h);
    let accepted_at = *h.time.borrow();
    {
        let mut native = h.native.borrow_mut();
        native.client_pending = true;
        native.native_preedit = None;
    }
    h.elapse(1000);
    h.engine.tick();
    assert!(h.engine.candidate.as_ref().unwrap().same_key(&before));
    assert_eq!(h.engine.suggestion.text, " is ready");
    assert!(locked(&h.storage).stats.is_empty());
    let after = field("The update is ready");
    {
        let mut native = h.native.borrow_mut();
        native.client_pending = false;
        native.snapshot = Some(after.clone());
        native
            .host_events
            .push(client_applied(&before, &after, &receipt, accepted_at));
    }
    h.engine.tick();
    assert_eq!(
        h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
        "The update is ready"
    );
    assert_eq!(locked(&h.storage).stats, [(" is ready".into(), true)]);
}
#[test]
fn revoked_client_confirmation_protects_provenance_without_recording() {
    let mut config = Config::default();
    config.statistics_enabled = true;
    let mut h = harness(config, None);
    let (before, receipt) = client_offer(&mut h);
    let trace_id = h.engine.diagnostic_traces[PresentationLane::Inline as usize].unwrap();
    let mut disabled = h.engine.config.clone();
    disabled.global_enabled = false;
    h.engine
        .begin_config_apply(
            SettingsDraft::from_configs(&h.engine.config, &disabled).unwrap(),
            false,
            false,
        )
        .unwrap();
    h.native
        .borrow_mut()
        .host_events
        .push(platform::NativeHostEvent::Indeterminate(
            platform::NativeHostUncertain {
                presentation: receipt,
                before: before.clone(),
                mode: "completion".into(),
                accepted_at: *h.time.borrow(),
            },
        ));
    h.engine.tick();
    assert!(
        h.engine
            .uncertain_provenance
            .as_ref()
            .is_some_and(|(authority, _)| *authority == before.authority())
    );
    assert!(locked(&h.storage).stats.is_empty());
    assert!(locked(&h.storage).records.is_empty());
    assert!(h.native.borrow().edits.is_empty());
    assert_eq!(
        locked(&h.engine.diagnostics)
            .snapshot()
            .traces
            .iter()
            .find(|trace| trace.trace_id == trace_id)
            .unwrap()
            .outcome,
        Some(crate::diagnostics::Outcome::Unknown)
    );
}
#[test]
fn client_app_toggle_reenables_a_disabled_app_without_text_capture_permission() {
    let mut h = harness(Config::default(), None);
    let snapshot = h.native.borrow().snapshot.clone().unwrap();
    h.engine
        .config
        .app_rules
        .entry(format!("app:{}", snapshot.app_id))
        .or_default()
        .insert("enabled".into(), json!(false));
    assert!(!h.engine.allowed(&snapshot.app_id, &snapshot.domain, ""));
    h.native.borrow_mut().client_owned = true;
    h.native
        .borrow_mut()
        .host_events
        .push(platform::NativeHostEvent::Action {
            action: Action::AppToggle,
            origin: Foreground {
                app_id: snapshot.app_id.clone(),
                domain: snapshot.domain.clone(),
                window_id: snapshot.window_id.clone(),
                window_pid: snapshot.window_pid,
                ..Default::default()
            },
        });
    h.engine.tick();
    assert!(h.engine.allowed(&snapshot.app_id, &snapshot.domain, ""));
    assert_eq!(
        h.native.borrow().snapshot.as_ref().unwrap().text,
        snapshot.text
    );
}

#[test]
fn manual_transport_without_inline_capability_refuses_ordinary_completion() {
    let mut h = harness(Config::default(), None);
    {
        let mut native = h.native.borrow_mut();
        native.native_available = true;
        native.native_clock = Some(h.time.clone());
        let snapshot = native.snapshot.as_mut().unwrap();
        snapshot.native_inline = false;
        snapshot.inline_render = None;
        snapshot.caret_rect = None;
        snapshot.field_rect = None;
        snapshot.native_anchor = "4:7".into();
    }
    h.force();
    assert!(h.preparation.borrow().pending.is_none());
    assert!(h.worker.borrow().submitted.is_empty());
    h.drawn(" is ready", "completion");
    let snapshot = h.native.borrow().snapshot.clone().unwrap();
    let revision = h.native.borrow().revision;
    assert_eq!(
        h.engine.present_client(
            &snapshot.key(),
            &snapshot.authority(),
            revision,
            "completion",
        ),
        None
    );
    assert!(
        !h.engine
            .present_choices(
                &snapshot.key(),
                &snapshot.authority(),
                revision,
                &snapshot.native_anchor,
                "completion",
                &[" is ready".into()],
            )
            .unwrap()
    );
    assert!(h.engine.claims.is_empty());
    assert!(!h.invoke_hook(Action::Word));
    assert!(!h.invoke_hook(Action::All));
    assert!(h.native.borrow().native_preedit.is_none());
    assert!(h.native.borrow().native_choices.is_none());
    assert!(h.native.borrow().edits.is_empty());
}

#[test]
fn target_owned_presentation_renewal_never_arms_global_acceptance() {
    for available in [true, false] {
        let mut h = harness(Config::default(), None);
        client_offer(&mut h);
        let original = h.engine.claims[0].clone();
        h.elapse(1950);
        h.native.borrow_mut().native_available = available;
        h.engine.renew_native_presentations();
        h.elapse(100);
        assert!(!h.invoke_hook(Action::All));
        if available {
            assert_eq!(h.engine.claims.len(), 1);
            assert!(h.engine.native_claim_valid(&h.engine.claims[0]));
        } else {
            assert!(h.engine.claims.is_empty());
            assert!(h.native.borrow().native_preedit.is_none());
        }
        assert!(!h.engine.accept(&Action::All, Some(original)));
        assert!(h.native.borrow().edits.is_empty());
        assert_eq!(
            h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
            "The update"
        );
    }
}

#[test]
fn target_owned_receipt_cannot_authorize_manual_transport_acceptance() {
    let mut h = harness(Config::default(), None);
    client_offer(&mut h);
    let claim = h.engine.claims[0].clone();
    h.native.borrow_mut().client_owned = false;
    assert!(!h.engine.native_claim_valid(&claim));
    assert!(!h.engine.accept(&Action::All, Some(claim)));
    assert!(h.engine.claims.is_empty());
    assert!(h.native.borrow().edits.is_empty());
    assert_eq!(
        h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
        "The update"
    );
}

#[test]
fn manual_native_choices_without_inline_keep_dense_ordinals_and_confirmed_insertion() {
    let mut config = Config::default();
    config.alternatives_enabled = true;
    let mut h = harness(config, None);
    {
        let mut native = h.native.borrow_mut();
        native.native_available = true;
        native.native_clock = Some(h.time.clone());
        native.native_choice_limit = 2;
        native.native_choice_rows = Some(vec![" short".into(), "  café  café".into()]);
        let snapshot = native.snapshot.as_mut().unwrap();
        snapshot.native_inline = false;
        snapshot.inline_render = None;
        snapshot.caret_rect = None;
        snapshot.field_rect = None;
        snapshot.can_replace = false;
        snapshot.native_anchor = "4:7".into();
    }
    offer_filtered_alternatives(&mut h);
    let snapshot = h.native.borrow().snapshot.clone().unwrap();
    let revision = h.native.borrow().revision;
    let values = h.engine.choices.as_ref().unwrap().values.clone();
    assert!(
        h.engine
            .present_choices(
                &snapshot.key(),
                &snapshot.authority(),
                revision,
                &snapshot.native_anchor,
                "alternatives",
                &values,
            )
            .unwrap()
    );
    assert!(!h.invoke_hook(Action::Word));
    assert!(!h.invoke_hook(Action::All));
    assert!(!h.invoke_hook(Action::Choice(2)));
    assert!(h.invoke_hook(Action::Choice(1)));
    h.engine.tick();
    assert_eq!(h.native.borrow().edits, ["  café  café"]);
    assert_eq!(
        h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
        "The update  café  café"
    );
    assert!(h.native.borrow().native_preedit.is_none());
    assert!(!h.invoke_hook(Action::Choice(1)));
}

#[test]
fn native_choices_never_accept_a_candidate_outside_the_presented_subset() {
    let mut config = Config::default();
    config.prompt_style = "writing".into();
    let mut h = harness(config, None);
    {
        let mut state = h.native.borrow_mut();
        let mut selected = field("A useful update");
        selected.caret = 2;
        selected.selection_length = 6;
        state.snapshot = Some(selected);
        state.native_available = true;
        state.native_clock = Some(h.time.clone());
        state.native_choice_limit = 1;
    }
    h.engine.command(Command::Action(Action::Synonyms));
    h.engine.tick();
    h.prepared();
    h.response("ready", "", false);
    h.response("result", "[\"helpful\",\"practical\",\"valuable\"]", true);
    let snapshot = h.native.borrow().snapshot.clone().unwrap();
    let revision = h.native.borrow().revision;
    let values = h.engine.choices.as_ref().unwrap().values.clone();
    assert!(
        h.engine
            .present_choices(
                &snapshot.key(),
                &snapshot.authority(),
                revision,
                &snapshot.native_anchor,
                "synonyms",
                &values
            )
            .unwrap()
    );
    assert!(!h.invoke_hook(Action::Choice(1)));
    h.engine.command(Command::Action(Action::Choice(1)));
    h.engine.tick();
    assert!(h.native.borrow().edits.is_empty());
    assert!(
        h.engine
            .present_choices(
                &snapshot.key(),
                &snapshot.authority(),
                revision,
                &snapshot.native_anchor,
                "synonyms",
                &values
            )
            .unwrap()
    );
    assert!(h.invoke_hook(Action::Choice(0)));
    h.engine.tick();
    assert_eq!(
        h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
        "A helpful update"
    );
    assert_eq!(h.native.borrow().edits, ["helpful"]);
}

#[test]
fn whatsapp_runtime_diagnostic_is_content_free_and_retained_across_foreground_switches() {
    let mut config = Config::default();
    config.typo_suppression = false;
    config.typo_fixes = false;
    let mut h = harness(config, None);
    h.offer(" synthetic ordinary proposal");
    assert!(!h.engine.whatsapp_diagnostic.observed);
    let mut snapshot = field("SYNTHETIC_PRIVATE_DRAFT");
    snapshot.app_id = WHATSAPP_APP_ID.into();
    snapshot.field_id = "SYNTHETIC_PRIVATE_FIELD".into();
    snapshot.window_id = "SYNTHETIC_PRIVATE_WINDOW".into();
    snapshot.window_revision = "SYNTHETIC_PRIVATE_DOCUMENT".into();
    snapshot.domain = "synthetic-private.invalid".into();
    h.native.borrow_mut().snapshot = Some(snapshot);
    h.force();
    let pending = h.preparation.borrow_mut().pending.take().unwrap();
    h.preparation.borrow_mut().results.push(Prepared {
        token: pending.token,
        epoch: pending.epoch,
        options: GenerationOptions {
            context: "SYNTHETIC_PRIVATE_CONTEXT".into(),
            ..Default::default()
        },
        context_status: "ready".into(),
        context_diagnostic: ContextPreparationDiagnostic {
            screen: ContextCollectorOutcome::Ready,
            attachment: ContextAttachmentOutcome::Attached,
            ..Default::default()
        },
        warning: String::new(),
        reference_expires: None,
    });
    h.engine.tick();
    h.response("ready", "", false);
    h.response("result", " SYNTHETIC_PRIVATE_PROPOSAL", true);
    h.drawn("", "completion");
    assert_eq!(h.engine.whatsapp_diagnostic.counters.rejected_acks, 1);
    assert_eq!(h.engine.whatsapp_diagnostic.counters.rendered_acks, 0);
    assert!(h.engine.claims.is_empty());
    h.drawn(" SYNTHETIC_PRIVATE_PROPOSAL", "completion");
    let diagnostic = &h.engine.whatsapp_diagnostic;
    assert_eq!(diagnostic.last_context_attached, Some(true));
    assert_eq!(diagnostic.counters.submitted, 1);
    assert_eq!(diagnostic.counters.proceeded, 1);
    assert_eq!(diagnostic.counters.rendered_acks, 1);
    assert!(diagnostic.state.suggestion_present);
    assert_eq!(diagnostic.state.claim_count, 1);
    let captures = diagnostic.counters.captures;
    let serialized = serde_json::to_string(diagnostic).unwrap();
    for excluded in [
        "SYNTHETIC_PRIVATE",
        "synthetic-private.invalid",
        "window_id",
        "field_id",
        "\"text\":",
        "\"message\":",
    ] {
        assert!(!serialized.contains(excluded));
    }
    h.native.borrow_mut().snapshot = Some(field("SYNTHETIC_OTHER_APP_DRAFT"));
    h.observe();
    let diagnostic = &h.engine.whatsapp_diagnostic;
    assert_eq!(diagnostic.counters.captures, captures);
    assert_eq!(diagnostic.counters.submitted, 1);
    assert_eq!(diagnostic.last_context_attached, Some(true));
    assert!(!diagnostic.state.foreground_whatsapp);
    assert!(!diagnostic.state.candidate_present);
    assert!(!diagnostic.state.suggestion_present);
    assert_eq!(diagnostic.state.claim_count, 0);
    assert!(
        !serde_json::to_string(diagnostic)
            .unwrap()
            .contains("SYNTHETIC_OTHER")
    );
}

#[test]
fn whatsapp_completion_edit_diagnostics_are_content_free_and_exactly_scoped() {
    for (outcome, label, confirmed, uncertain) in [
        (Outcome::Applied, "applied", 1, false),
        (Outcome::Dispatched, "dispatched", 0, true),
        (Outcome::Indeterminate, "indeterminate", 0, true),
        (Outcome::Rejected, "rejected", 0, false),
        (Outcome::WrongReadback, "readback_mismatch", 0, true),
        (Outcome::Error, "error", 0, true),
    ] {
        for (proposal, whitespace_only, contains_tab) in [
            (" SYNTHETIC_PRIVATE_COMPLETION\t", false, true),
            (" \t", true, true),
            (" SYNTHETIC_PRIVATE_COMPLETION", false, false),
        ] {
            let config = Config {
                typo_suppression: false,
                typo_fixes: false,
                trailing_space: true,
                statistics_enabled: false,
                record_history: false,
                ..Config::default()
            };
            let mut h = harness(config, None);
            let before = whatsapp_field("SYNTHETIC_PRIVATE_DRAFT");
            h.native.borrow_mut().snapshot = Some(before.clone());
            h.offer(proposal);
            h.drawn(proposal, "completion");
            h.native.borrow_mut().outcome = outcome;
            assert!(h.invoke_hook(Action::All));
            h.engine.tick();
            let diagnostic = serde_json::to_value(&h.engine.whatsapp_diagnostic).unwrap();
            assert_eq!(diagnostic["last_completion_native_outcome"], label);
            assert_eq!(
                diagnostic["planned_completion_whitespace_only"],
                whitespace_only
            );
            assert_eq!(diagnostic["planned_completion_contains_tab"], contains_tab);
            assert_eq!(
                diagnostic["counters"]["confirmed_completion_edits"],
                confirmed
            );
            assert_eq!(
                diagnostic["state"]["uncertain_provenance_present"],
                uncertain
            );
            assert_eq!(
                diagnostic["state"]["uncertain_provenance_blocks_candidate"],
                uncertain
            );
            assert!(locked(&h.storage).stats.is_empty());
            let confirmed = if matches!(outcome, Outcome::Dispatched) {
                h.native.borrow_mut().snapshot =
                    edit_snapshot(&before, before.caret, 0, proposal);
                let wake = h.native.borrow().wake.clone().unwrap();
                h.native.borrow_mut().notification_revision += 1;
                wake();
                h.engine.tick();
                h.observe();
                1
            } else {
                confirmed
            };
            let diagnostic = serde_json::to_value(&h.engine.whatsapp_diagnostic).unwrap();
            assert_eq!(diagnostic["last_completion_native_outcome"], label);
            assert_eq!(
                diagnostic["counters"]["confirmed_completion_edits"],
                confirmed
            );
            let serialized = diagnostic.to_string();
            assert!(!serialized.contains("SYNTHETIC_PRIVATE"));
            assert!(!serialized.contains("\"text\":"));
            assert!(!serialized.contains("\"message\":"));

            // A different app's completed edit must not overwrite the last
            // WhatsApp outcome or contribute to its confirmed edit count.
            h.native.borrow_mut().snapshot = Some(field("SYNTHETIC_OTHER_DRAFT"));
            h.native.borrow_mut().outcome = Outcome::Applied;
            h.offer(" unrelated");
            h.drawn(" unrelated", "completion");
            assert!(h.invoke_hook(Action::All));
            h.engine.tick();
            let diagnostic = serde_json::to_value(&h.engine.whatsapp_diagnostic).unwrap();
            assert_eq!(diagnostic["last_completion_native_outcome"], label);
            assert_eq!(
                diagnostic["planned_completion_whitespace_only"],
                whitespace_only
            );
            assert_eq!(diagnostic["planned_completion_contains_tab"], contains_tab);
            assert_eq!(
                diagnostic["counters"]["confirmed_completion_edits"],
                confirmed
            );
            assert_eq!(diagnostic["state"]["uncertain_provenance_present"], false);
            assert_eq!(
                diagnostic["state"]["uncertain_provenance_blocks_candidate"],
                false
            );
        }
    }
}

#[test]
fn whatsapp_uncertain_provenance_diagnostic_distinguishes_presence_from_blocking() {
    let config = Config {
        typo_suppression: false,
        typo_fixes: false,
        record_history: false,
        ..Config::default()
    };
    let mut h = harness(config, None);
    h.native.borrow_mut().snapshot = Some(whatsapp_field("The update"));
    h.offer(" arrives");
    h.drawn(" arrives", "completion");
    h.native.borrow_mut().outcome = Outcome::Indeterminate;
    assert!(h.invoke_hook(Action::All));
    h.engine.tick();
    let diagnostic = serde_json::to_value(&h.engine.whatsapp_diagnostic).unwrap();
    assert_eq!(diagnostic["state"]["uncertain_provenance_present"], true);
    assert_eq!(
        diagnostic["state"]["uncertain_provenance_blocks_candidate"],
        true
    );

    h.native.borrow_mut().revision += 1;
    let wake = h.native.borrow().wake.clone().unwrap();
    wake();
    h.engine.tick();
    let diagnostic = serde_json::to_value(&h.engine.whatsapp_diagnostic).unwrap();
    assert_eq!(diagnostic["state"]["uncertain_provenance_present"], true);
    assert_eq!(
        diagnostic["state"]["uncertain_provenance_blocks_candidate"],
        false
    );
    assert_eq!(h.native.borrow().edits, [" arrives"]);
}

#[test]
fn whatsapp_runtime_diagnostic_distinguishes_attached_context_from_late_readiness_and_revocation()
 {
    let mut config = Config::default();
    config.debounce_ms = 200;
    config.typo_suppression = false;
    config.typo_fixes = false;
    let mut h = harness(config, None);
    let mut snapshot = field("Synthetic draft");
    snapshot.app_id = WHATSAPP_APP_ID.into();
    h.native.borrow_mut().snapshot = Some(snapshot);
    h.force();
    h.prepared();
    assert_eq!(
        h.engine.whatsapp_diagnostic.last_context_attached,
        Some(false)
    );
    h.engine.context_status = "ready".into();
    h.engine.whatsapp_state();
    assert!(h.engine.whatsapp_diagnostic.state.context_read_ready);
    assert_eq!(
        h.engine.whatsapp_diagnostic.last_context_attached,
        Some(false)
    );
    let wake = h.native.borrow().wake.clone().unwrap();
    wake();
    h.observe();
    assert_eq!(h.engine.whatsapp_diagnostic.counters.revoked_epochs, 1);
    assert_eq!(h.engine.whatsapp_diagnostic.counters.submitted, 1);
    assert_eq!(h.engine.whatsapp_diagnostic.counters.proceeded, 0);
    assert!(!h.engine.whatsapp_diagnostic.state.request.present);
    assert!(!h.engine.whatsapp_diagnostic.state.attempted_completion);
    h.response("ready", "", false);
    assert_eq!(h.engine.whatsapp_diagnostic.counters.stale_worker_events, 1);
    assert!(h.worker.borrow().proceeds.is_empty());
}

#[test]
fn submitted_context_diagnostic_preserves_collector_and_attachment_outcomes() {
    let mut config = Config::default();
    config.typo_suppression = false;
    config.typo_fixes = false;
    let mut h = harness(config, None);
    let mut snapshot = field("SYNTHETIC_PRIVATE_DRAFT");
    snapshot.app_id = WHATSAPP_APP_ID.into();
    h.native.borrow_mut().snapshot = Some(snapshot);
    h.force();
    let pending = h.preparation.borrow_mut().pending.take().unwrap();
    h.preparation.borrow_mut().results.push(Prepared {
        token: pending.token,
        epoch: pending.epoch,
        options: GenerationOptions {
            context: "SYNTHETIC_PRIVATE_CONTEXT".into(),
            ..Default::default()
        },
        context_status: "ready".into(),
        context_diagnostic: ContextPreparationDiagnostic {
            screen: ContextCollectorOutcome::Ready,
            clipboard: ContextCollectorOutcome::Empty,
            attachment: ContextAttachmentOutcome::Attached,
        },
        warning: String::new(),
        reference_expires: Some(*h.time.borrow() - Duration::from_millis(1)),
    });
    h.engine.tick();
    let diagnostic = &h.engine.whatsapp_diagnostic;
    assert_eq!(diagnostic.last_context_attached, Some(false));
    assert_eq!(diagnostic.last_context_read_ready, Some(true));
    let context = diagnostic.last_context_preparation.unwrap();
    assert_eq!(context.screen, ContextCollectorOutcome::Ready);
    assert_eq!(context.clipboard, ContextCollectorOutcome::Empty);
    assert_eq!(context.attachment, ContextAttachmentOutcome::Expired);
    h.engine.context_status = "unavailable".into();
    h.engine.whatsapp_state();
    assert_eq!(
        h.engine.whatsapp_diagnostic.last_context_read_ready,
        Some(true)
    );
    let serialized = serde_json::to_string(&h.engine.whatsapp_diagnostic).unwrap();
    assert!(!serialized.contains("SYNTHETIC_PRIVATE"));
}

#[test]
fn ready_after_cold_load_refuses_expired_context_before_writing_proceeds() {
    let mut config = Config::default();
    config.typo_suppression = false;
    config.typo_fixes = false;
    config.personalization_strength = 0;
    let mut h = harness(config, None);
    h.force();
    for (context, expires_after) in [
        ("SYNTHETIC_OLD_CONTEXT", 2000),
        ("SYNTHETIC_FRESH_CONTEXT", 2000),
    ] {
        if context == "SYNTHETIC_FRESH_CONTEXT" {
            h.engine.tick();
        }
        let pending = h.preparation.borrow_mut().pending.take().unwrap();
        h.preparation.borrow_mut().results.push(Prepared {
            token: pending.token,
            epoch: pending.epoch,
            options: GenerationOptions {
                context: context.into(),
                ..Default::default()
            },
            context_status: "ready".into(),
            context_diagnostic: ContextPreparationDiagnostic {
                screen: ContextCollectorOutcome::Ready,
                attachment: ContextAttachmentOutcome::Attached,
                ..Default::default()
            },
            warning: String::new(),
            reference_expires: Some(*h.time.borrow() + Duration::from_millis(expires_after)),
        });
        h.engine.tick();
        assert!(h.worker.borrow().proceeds.is_empty());
        if context == "SYNTHETIC_OLD_CONTEXT" {
            h.elapse(2001);
            h.response("ready", "", false);
            assert!(h.worker.borrow().proceeds.is_empty());
            assert!(h.engine.preparing.is_some());
            assert!(h.engine.request.is_none());
        } else {
            h.response("ready", "", false);
            assert_eq!(h.worker.borrow().proceeds, vec![2]);
        }
    }
    let worker = h.worker.borrow();
    assert_eq!(worker.submitted.len(), 2);
    assert_eq!(worker.submitted[0].3.context, "SYNTHETIC_OLD_CONTEXT");
    assert_eq!(worker.submitted[1].3.context, "SYNTHETIC_FRESH_CONTEXT");
}

#[test]
fn context_diagnostic_only_exports_fixed_outcomes() {
    assert_eq!(
        ContextCollectorOutcome::from_status("SYNTHETIC_PRIVATE_ERROR"),
        ContextCollectorOutcome::Error
    );
    assert_eq!(
        context_attachment_outcome(true, false),
        ContextAttachmentOutcome::RankerEmpty
    );
    assert_eq!(
        context_attachment_outcome(false, false),
        ContextAttachmentOutcome::NoReferences
    );
    assert_eq!(
        context_attachment_outcome(true, true),
        ContextAttachmentOutcome::Attached
    );
    let diagnostic = ContextPreparationDiagnostic {
        screen: ContextCollectorOutcome::TimedOut,
        clipboard: ContextCollectorOutcome::AuthorizationStale,
        attachment: ContextAttachmentOutcome::NoReferences,
    };
    assert_eq!(
        serde_json::to_value(diagnostic).unwrap(),
        json!({
            "screen": "timed_out",
            "clipboard": "authorization_stale",
            "attachment": "no_references",
        })
    );
}

#[test]
fn whatsapp_runtime_worker_diagnostic_never_copies_status_strings() {
    let status = json!({
        "state": "SYNTHETIC_PRIVATE_STATE",
        "message": "SYNTHETIC_PRIVATE_ERROR",
        "worker_pid": 42,
        "model_loaded": true,
        "initializing": false,
        "terminating": false,
        "context": "SYNTHETIC_PRIVATE_CONTEXT",
        "inference": {
            "submitted_requests": 8,
            "finished_requests": 7,
            "no_offer_requests": 3,
            "failed_requests": 1,
            "cancelled_requests": 2,
            "last_request": {"message": "SYNTHETIC_PRIVATE_REPORT"},
            "context": "SYNTHETIC_PRIVATE_INFERENCE",
        },
    });
    let diagnostic = serde_json::to_value(DiagnosticWorker::from_status(&status)).unwrap();
    assert_eq!(diagnostic["state"], "unknown");
    assert_eq!(diagnostic["worker_pid"], 42);
    assert_eq!(diagnostic["model_loaded"], true);
    assert_eq!(
        diagnostic["session_inference"],
        json!({
            "submitted_requests": 8,
            "finished_requests": 7,
            "no_offer_requests": 3,
            "failed_requests": 1,
            "cancelled_requests": 2,
        })
    );
    assert!(!diagnostic.to_string().contains("SYNTHETIC_PRIVATE"));
    assert!(diagnostic.get("message").is_none());
    assert!(diagnostic.get("context").is_none());
    let unavailable = serde_json::to_value(DiagnosticWorker::from_status(&json!({
        "inference": {
            "submitted_requests": "SYNTHETIC_PRIVATE_COUNTER",
            "finished_requests": -1,
            "no_offer_requests": null,
            "failed_requests": true,
            "cancelled_requests": 1.5,
        }
    })))
    .unwrap();
    assert_eq!(
        unavailable["session_inference"],
        json!({
            "submitted_requests": null,
            "finished_requests": null,
            "no_offer_requests": null,
            "failed_requests": null,
            "cancelled_requests": null,
        })
    );
    let absent = serde_json::to_value(DiagnosticWorker::from_status(&json!({}))).unwrap();
    assert!(absent["session_inference"].is_null());
}

#[test]
fn whatsapp_terminal_summary_correlates_only_the_latest_owned_request() {
    let config = Config {
        debounce_ms: 5000,
        typo_suppression: false,
        typo_fixes: false,
        ..Config::default()
    };
    let mut h = harness(config, None);
    h.native.borrow_mut().snapshot = Some(whatsapp_field("The update"));
    h.force();
    h.prepared();
    let now = h.engine.now();
    let report = TerminalReport {
        request_id: 1,
        preparing: false,
        metrics: Some(crate::providers::RequestMetrics {
            no_offer: true,
            ..Default::default()
        }),
        cancelled: false,
        failed: false,
        reason: crate::diagnostics::TerminalReason::Completed,
        submitted: now,
        ready: Some(now),
        proceed: Some(now),
        first_result: None,
        terminal: now,
    };
    for unrelated in [
        TerminalReport {
            request_id: 99,
            ..report
        },
        TerminalReport {
            preparing: true,
            ..report
        },
    ] {
        h.worker.borrow_mut().terminal_reports.push_back(unrelated);
        h.engine.tick();
        let diagnostic = serde_json::to_value(&h.engine.whatsapp_diagnostic).unwrap();
        assert!(diagnostic["last_request_terminal"].is_null());
    }
    h.worker.borrow_mut().terminal_reports.push_back(report);
    h.engine.tick();
    let diagnostic = serde_json::to_value(&h.engine.whatsapp_diagnostic).unwrap();
    assert_eq!(
        diagnostic["last_request_terminal"],
        json!({
            "request_id": 1,
            "no_offer": true,
            "cancelled": false,
            "failed": false,
            "reason": "completed",
        })
    );
    h.force();
    h.prepared();
    let diagnostic = serde_json::to_value(&h.engine.whatsapp_diagnostic).unwrap();
    assert_eq!(diagnostic["last_request_id"], 2);
    assert!(diagnostic["last_request_terminal"].is_null());
    h.worker.borrow_mut().terminal_reports.push_back(report);
    h.engine.tick();
    let diagnostic = serde_json::to_value(&h.engine.whatsapp_diagnostic).unwrap();
    assert!(diagnostic["last_request_terminal"].is_null());
    h.worker
        .borrow_mut()
        .terminal_reports
        .push_back(TerminalReport {
            request_id: 2,
            metrics: None,
            cancelled: true,
            reason: crate::diagnostics::TerminalReason::Cancelled,
            ..report
        });
    h.engine.tick();
    let diagnostic = serde_json::to_value(&h.engine.whatsapp_diagnostic).unwrap();
    assert_eq!(diagnostic["last_request_terminal"]["request_id"], 2);
    assert_eq!(diagnostic["last_request_terminal"]["cancelled"], true);
    assert!(diagnostic["last_request_terminal"]["no_offer"].is_null());
}

#[test]
fn ready_requires_fresh_native_authority_and_geometry_does_not_regenerate() {
    let mut h = harness(Config::default(), None);
    h.force();
    h.prepared();
    assert!(h.worker.borrow().proceeds.is_empty());
    h.native
        .borrow_mut()
        .snapshot
        .as_mut()
        .unwrap()
        .window_revision = "other-document".into();
    h.response("ready", "", false);
    assert!(h.worker.borrow().proceeds.is_empty());
    assert!(h.native.borrow().edits.is_empty());
    h.offer(" arrives tomorrow");
    let submitted = h.worker.borrow().submitted.len();
    h.native.borrow_mut().snapshot.as_mut().unwrap().caret_rect = Some([20., 20., 1., 18.]);
    h.observe();
    assert_eq!(h.worker.borrow().submitted.len(), submitted);
    assert!(
        h.engine
            .drain_events()
            .iter()
            .any(|v| v["type"] == "suggestion"
                && v["authority"]["window_revision"] == "other-document")
    );
}
#[test]
fn window_only_change_rejects_output_and_old_presentation_ack() {
    let mut h = harness(Config::default(), None);
    h.offer(" arrives");
    let old = h.native.borrow().snapshot.clone().unwrap();
    h.native.borrow_mut().snapshot.as_mut().unwrap().window_id = "window-2".into();
    h.observe();
    h.engine.command(Command::PresentationResult {
        key: old.key(),
        authority: old.authority(),
        revision: 1,
        visible_text: " arrives".into(),
        mode: "completion".into(),
    });
    assert!(!h.invoke_hook(Action::Word));
    h.engine.command(Command::Action(Action::Word));
    assert!(h.native.borrow().edits.is_empty());
}
#[test]
fn no_hidden_or_truncated_word_can_be_accepted_and_claim_is_single_use() {
    let mut h = harness(Config::default(), None);
    h.offer(" arrives tomorrow");
    assert!(!h.invoke_hook(Action::Word));
    h.drawn(" arr", "completion");
    assert!(h.invoke_hook(Action::Word));
    assert!(!h.invoke_hook(Action::Word));
    h.engine.tick();
    assert!(h.native.borrow().edits.is_empty());
    assert_eq!(h.native.borrow().finished, vec![false]);
    h.drawn(" arrives", "completion");
    assert!(h.invoke_hook(Action::All));
    h.engine.tick();
    assert_eq!(h.native.borrow().edits, vec![" arrives "]);
    assert_eq!(locked(&h.storage).stats.len(), 1);
}
#[test]
fn successive_word_acceptances_renew_completion_after_verified_remainder_exhaustion() {
    let config = Config {
        debounce_ms: 200,
        trailing_space: true,
        typo_suppression: false,
        typo_fixes: false,
        ..Config::default()
    };
    let mut h = harness(config, None);
    assert!(!h.invoke_hook(Action::Word), "ordinary Tab is not claimed");
    h.offer(" arrives tomorrow morning");
    for (visible, expected, caret) in [
        (" arrives tomorrow morning", "The update arrives ", 19),
        ("tomorrow morning", "The update arrives tomorrow ", 28),
        ("morning", "The update arrives tomorrow morning ", 36),
    ] {
        let offer = h
            .engine
            .drain_events()
            .into_iter()
            .rev()
            .find(|event| event["type"] == "suggestion" && event["mode"] == "completion")
            .expect("a retained word must be published");
        assert_eq!(offer["text"], visible);
        assert!(
            !h.invoke_hook(Action::All),
            "real acceptance requires fresh paint"
        );
        h.acknowledge_offer(&offer);
        assert!(h.invoke_hook(Action::Word));
        assert!(!h.invoke_hook(Action::Word), "one key owns one edit");
        h.engine.tick();
        let native = h.native.borrow();
        let snapshot = native.snapshot.as_ref().unwrap();
        assert_eq!(snapshot.text.as_ref(), expected);
        assert_eq!(snapshot.caret, caret);
        assert_eq!(snapshot.selection_length, 0);
        assert!(!snapshot.text.contains('\t'));
    }
    assert!(
        !h.invoke_hook(Action::All),
        "an exhausted offer cannot authorize text acceptance"
    );
    assert!(h.preparation.borrow().pending.is_none());
    h.elapse(199);
    h.engine.tick();
    h.engine.tick();
    assert!(
        h.preparation.borrow().pending.is_none(),
        "normal debounce still applies"
    );
    h.elapse(1);
    h.engine.tick();
    // Scheduling and native preparation run on successive owner turns.
    h.engine.tick();
    h.prepared();
    assert_eq!(h.worker.borrow().submitted.len(), 2);
    assert_eq!(
        h.worker.borrow().submitted[1].1,
        "The update arrives tomorrow morning "
    );
    h.response("ready", "", false);
    h.response("result", "with careful review", true);
    for (visible, expected, caret) in [
        (
            "with careful review",
            "The update arrives tomorrow morning with ",
            41,
        ),
        (
            "careful review",
            "The update arrives tomorrow morning with careful ",
            49,
        ),
        (
            "review",
            "The update arrives tomorrow morning with careful review ",
            56,
        ),
    ] {
        let offer = h
            .engine
            .drain_events()
            .into_iter()
            .rev()
            .find(|event| event["type"] == "suggestion" && event["mode"] == "completion")
            .expect("renewed completion must remain word-accepting");
        assert_eq!(offer["text"], visible);
        h.acknowledge_offer(&offer);
        assert!(h.invoke_hook(Action::Word));
        h.engine.tick();
        let native = h.native.borrow();
        let snapshot = native.snapshot.as_ref().unwrap();
        assert_eq!(snapshot.text.as_ref(), expected);
        assert_eq!(snapshot.caret, caret);
        assert_eq!(snapshot.selection_length, 0);
        assert!(!snapshot.text.contains('\t'));
    }
    assert_eq!(h.native.borrow().finished, [true; 6]);
    h.elapse(2000);
    h.engine.tick();
    assert!(
        !h.invoke_hook(Action::Word),
        "no-suggestion Tab passes through after the bounded guard"
    );
}
#[test]
fn automatic_prediction_work_waits_for_the_last_accepted_word() {
    let config = Config {
        debounce_ms: 200,
        screen_context: true,
        alternatives_enabled: true,
        alternatives_mode: "pause".into(),
        alternatives_delay_ms: 100,
        ..Config::default()
    };
    let mut h = harness(config, None);
    h.native.borrow_mut().snapshot.as_mut().unwrap().multiline = true;
    h.offer(" arrives tomorrow");
    let warmups = h.worker.borrow().prepared;
    h.drawn(" arrives tomorrow", "completion");
    assert!(h.invoke_hook(Action::Word));
    h.engine.tick();

    let snapshot = h.native.borrow().snapshot.clone().unwrap();
    h.native.borrow_mut().context = Some(ContextTicket {
        snapshot,
        gate: None,
        entered: None,
        text: "Optional reference".into(),
    });
    h.drawn("tomorrow", "completion");
    h.elapse(500);
    h.engine.tick();
    assert!(h.preparation.borrow().pending.is_none());
    assert_eq!(h.preparation.borrow().prefetched, 0);
    assert_eq!(h.worker.borrow().prepared, warmups);
    assert_eq!(h.worker.borrow().submitted.len(), 1);
    assert!(h.invoke_hook(Action::Word));
    h.engine.tick();

    h.elapse(200);
    h.engine.tick();
    h.engine.tick();
    h.prepared();
    let worker = h.worker.borrow();
    assert_eq!(worker.submitted.len(), 2);
    assert_eq!(worker.submitted[1].1, "The update arrives tomorrow ");
    assert!(worker.submitted[1].3.utility.is_empty());
}
fn continuation_guard_harness(offer: &str) -> Harness {
    continuation_guard_harness_in_app(offer, WHATSAPP_APP_ID)
}
fn continuation_guard_harness_in_app(offer: &str, app_id: &str) -> Harness {
    let config = Config {
        debounce_ms: 150,
        trailing_space: true,
        typo_suppression: false,
        typo_fixes: true,
        statistics_enabled: true,
        screen_context: false,
        screenshot_context: false,
        clipboard_context: false,
        ..Config::default()
    };
    let spelling = Arc::new(Mutex::new(SpellState::default()));
    let mut h = harness(config, Some(Arc::new(Dictionary(spelling))));
    let mut snapshot = whatsapp_field("The update");
    snapshot.app_id = app_id.into();
    h.native.borrow_mut().snapshot = Some(snapshot);
    h.offer(offer);
    h.drawn(offer, "completion");
    assert!(h.invoke_hook(Action::Word));
    h.engine.tick();
    assert_eq!(h.native.borrow().edits, [" arrives "]);
    assert_eq!(locked(&h.storage).stats, [(" arrives ".into(), true)]);
    h.engine.drain_events();
    h
}

#[test]
fn continuation_guard_consumes_gap_tabs_without_editing_or_restarting_work() {
    for gap in ["debounce", "preparation", "model", "paint"] {
        let mut h = continuation_guard_harness(" arrives");
        if gap != "debounce" {
            h.elapse(WHATSAPP_TAB_SETTLE.as_millis() as u64);
            h.engine.tick();
            h.engine.tick();
        }
        if matches!(gap, "model" | "paint") {
            h.prepared();
            h.response("ready", "", false);
        }
        if gap == "paint" {
            h.response("result", "tomorrow", true);
        }
        let before = h.native.borrow().snapshot.clone().unwrap();
        let revision = h.native.borrow().revision;
        let submitted = h.worker.borrow().submitted.len();
        let cancelled = h.worker.borrow().cancelled;
        assert!(!h.invoke_hook(Action::All), "only accept-word is guarded");
        assert!(
            h.invoke_hook(Action::Word),
            "{gap}: bounded continuation gap"
        );
        h.engine.tick();
        assert_eq!(h.native.borrow().finished, [true, true]);
        assert_eq!(h.native.borrow().edits, [" arrives "]);
        assert_eq!(h.native.borrow().snapshot.as_ref(), Some(&before));
        assert_eq!(h.native.borrow().revision, revision);
        assert_eq!(locked(&h.storage).stats, [(" arrives ".into(), true)]);
        assert_eq!(h.worker.borrow().submitted.len(), submitted);
        assert_eq!(h.worker.borrow().cancelled, cancelled);
        if gap == "debounce" {
            h.elapse(WHATSAPP_TAB_SETTLE.as_millis() as u64);
            h.engine.tick();
            h.engine.tick();
        }
        if matches!(gap, "debounce" | "preparation") {
            h.prepared();
            h.response("ready", "", false);
        }
        if gap != "paint" {
            h.response("result", "tomorrow", true);
        }
        let offer = h
            .engine
            .drain_events()
            .into_iter()
            .rev()
            .find(|event| event["type"] == "suggestion" && event["mode"] == "completion")
            .unwrap();
        assert_eq!(offer["text"], "tomorrow");
        h.acknowledge_offer(&offer);
        assert!(h.invoke_hook(Action::Word), "fresh rendered claim wins");
        h.engine.tick();
        assert_eq!(h.native.borrow().edits, [" arrives ", "tomorrow "]);
        assert_eq!(h.native.borrow().finished, [true, true, true]);
        assert_eq!(locked(&h.storage).stats.len(), 2);
        assert_eq!(h.worker.borrow().submitted.len(), 2);
    }
}

#[test]
fn whatsapp_tab_during_remainder_repaint_waits_for_and_accepts_the_seen_word() {
    let mut h = continuation_guard_harness(" arrives tomorrow");
    assert!(
        h.invoke_hook(Action::Word),
        "held, never typed into the draft"
    );
    h.engine.tick();
    assert_eq!(h.native.borrow().edits, [" arrives "]);
    assert_eq!(
        h.native.borrow().finished,
        [true],
        "still waiting for paint"
    );
    h.drawn("tomorrow", "completion");
    h.engine.tick();
    assert_eq!(h.native.borrow().edits, [" arrives ", "tomorrow "]);
    assert_eq!(h.native.borrow().finished, [true, true]);
    assert_eq!(
        locked(&h.storage).stats,
        [(" arrives ".into(), true), ("tomorrow ".into(), false)]
    );
    assert_eq!(h.worker.borrow().submitted.len(), 1);
}

#[test]
fn whatsapp_extra_tab_after_own_edit_notification_is_absorbed_not_typed() {
    let mut h = continuation_guard_harness(" arrives");
    // WhatsApp reports BroTypist's own edit as a value change. That native
    // notification disarms claims but must not let the next Tab type.
    h.native.borrow_mut().notification_revision += 1;
    let wake = h.native.borrow().wake.clone().unwrap();
    wake();
    h.engine.tick();
    assert!(
        h.invoke_hook(Action::Word),
        "held, never typed into the draft"
    );
    h.engine.tick();
    assert_eq!(h.native.borrow().finished, [true, true], "consumed");
    assert_eq!(h.native.borrow().edits, [" arrives "]);
}

#[test]
fn whatsapp_held_tab_is_consumed_without_editing_when_the_remainder_never_paints() {
    let mut h = continuation_guard_harness(" arrives tomorrow");
    assert!(h.invoke_hook(Action::Word));
    h.engine.tick();
    h.elapse(DEFERRED_ACCEPT_LIMIT.as_millis() as u64 - 1);
    h.engine.tick();
    assert_eq!(h.native.borrow().finished, [true]);
    h.elapse(1);
    h.engine.tick();
    assert_eq!(
        h.native.borrow().finished,
        [true, true],
        "consumed, not replayed"
    );
    assert_eq!(h.native.borrow().edits, [" arrives "]);
    // A later fresh paint is accepted only by a later key.
    h.drawn("tomorrow", "completion");
    h.engine.tick();
    assert_eq!(h.native.borrow().edits, [" arrives "]);
}

#[test]
fn whatsapp_tab_during_dispatched_confirmation_accepts_the_seen_remainder() {
    let config = Config {
        debounce_ms: 150,
        trailing_space: true,
        typo_suppression: false,
        typo_fixes: true,
        statistics_enabled: true,
        record_history: false,
        screen_context: false,
        screenshot_context: false,
        clipboard_context: false,
        ..Config::default()
    };
    let spelling = Arc::new(Mutex::new(SpellState::default()));
    let mut h = harness(config, Some(Arc::new(Dictionary(spelling))));
    h.native.borrow_mut().snapshot = Some(whatsapp_field("The update"));
    h.offer(" arrives tomorrow");
    h.drawn(" arrives tomorrow", "completion");
    h.native.borrow_mut().outcome = Outcome::Dispatched;
    assert!(h.invoke_hook(Action::Word));
    h.engine.tick();
    assert_eq!(h.native.borrow().edits, [" arrives "]);
    assert!(h.engine.pending_edit.is_some());
    // The next Tab lands before WhatsApp's readback confirms the word.
    assert!(h.invoke_hook(Action::Word), "never reaches the draft");
    h.engine.tick();
    assert_eq!(h.native.borrow().finished, [true]);
    let before = h.engine.pending_edit.as_ref().unwrap().before.clone();
    {
        let mut native = h.native.borrow_mut();
        native.outcome = Outcome::Applied;
        native.snapshot = edit_snapshot(&before, before.caret, 0, " arrives ");
        native.notification_revision += 1;
    }
    let wake = h.native.borrow().wake.clone().unwrap();
    wake();
    h.engine.tick();
    assert!(h.engine.pending_edit.is_none());
    assert_eq!(h.engine.suggestion.text, "tomorrow");
    h.drawn("tomorrow", "completion");
    h.engine.tick();
    assert_eq!(h.native.borrow().edits, [" arrives ", "tomorrow "]);
    assert_eq!(h.native.borrow().finished, [true, true]);
}

#[test]
fn whatsapp_rapid_tabs_accept_the_current_offer_and_defer_automatic_renewal() {
    let mut h = continuation_guard_harness(" arrives tomorrow");
    h.elapse(20);
    h.drawn("tomorrow", "completion");
    assert!(h.invoke_hook(Action::Word));
    h.engine.tick();
    assert_eq!(h.native.borrow().edits, [" arrives ", "tomorrow "]);
    for _ in 0..6 {
        h.elapse(100);
        assert!(h.invoke_hook(Action::Word));
        h.engine.tick();
        assert!(h.preparation.borrow().pending.is_none());
        assert_eq!(h.worker.borrow().submitted.len(), 1);
    }
    h.elapse(649);
    h.engine.tick();
    assert!(h.preparation.borrow().pending.is_none());
    h.elapse(1);
    h.engine.tick();
    assert!(h.engine.preparing.is_some());
    assert_eq!(h.native.borrow().edits, [" arrives ", "tomorrow "]);
}

#[test]
fn whatsapp_tab_already_queued_at_native_finish_never_reaches_the_draft() {
    let mut h = harness(
        Config {
            typo_suppression: false,
            typo_fixes: false,
            ..Config::default()
        },
        None,
    );
    h.native.borrow_mut().snapshot = Some(whatsapp_field("The update"));
    h.offer(" arrives tomorrow");
    h.drawn(" arrives tomorrow", "completion");
    h.native.borrow_mut().replay_tab_on_finish = true;
    assert!(h.invoke_hook(Action::Word));
    h.engine.tick();
    assert_eq!(h.native.borrow().replay_tab_admitted, Some(true));
    assert_eq!(h.native.borrow().edits, [" arrives "]);
    h.drawn("tomorrow", "completion");
    assert!(h.invoke_hook(Action::Word));
    h.engine.tick();
    assert_eq!(h.native.borrow().edits, [" arrives ", "tomorrow "]);
    assert_eq!(h.worker.borrow().submitted.len(), 1);
}

#[test]
fn continuation_guard_admitted_during_owner_turn_survives_renewal_handoff_epoch() {
    let mut h = continuation_guard_harness(" arrives");
    let epoch = h.engine.current_epoch();
    let callback = h.native.borrow().hook.clone().unwrap();
    h.worker.borrow_mut().shortcut_after_poll = Some(callback);
    h.elapse(WHATSAPP_TAB_SETTLE.as_millis() as u64);
    // The hook fires after this turn drained inputs, but before its automatic
    // scheduling handoff clears old work and advances the internal epoch.
    h.engine.tick();
    assert_eq!(h.worker.borrow().shortcut_admissions, [true]);
    assert!(h.engine.current_epoch() > epoch);
    assert_eq!(h.native.borrow().finished, [true]);
    h.engine.tick();
    assert_eq!(h.native.borrow().finished, [true, true]);
    assert_eq!(h.native.borrow().edits, [" arrives "]);
    assert_eq!(locked(&h.storage).stats, [(" arrives ".into(), true)]);
    h.prepared();
    assert_eq!(h.worker.borrow().submitted.len(), 2);
    assert_eq!(h.worker.borrow().submitted[1].1, "The update arrives ");
}

#[test]
fn continuation_guard_admission_cannot_accept_or_disarm_a_later_painted_offer() {
    let mut h = continuation_guard_harness(" arrives");
    h.elapse(WHATSAPP_TAB_SETTLE.as_millis() as u64);
    h.engine.tick();
    h.engine.tick();
    h.prepared();
    h.response("ready", "", false);
    h.response("result", "tomorrow", true);
    let offer = h
        .engine
        .drain_events()
        .into_iter()
        .rev()
        .find(|event| event["type"] == "suggestion" && event["mode"] == "completion")
        .unwrap();
    assert!(h.invoke_hook(Action::Word));
    let native = h.native.clone();
    let storage = h.storage.clone();
    let callback = native.borrow().hook.clone().unwrap();
    let controller = Controller::with_engine(h.engine).unwrap();
    controller
        .send(Command::PresentationResult {
            key: serde_json::from_value(offer["key"].clone()).unwrap(),
            authority: serde_json::from_value(offer["authority"].clone()).unwrap(),
            revision: offer["revision"].as_u64().unwrap(),
            visible_text: offer["text"].as_str().unwrap().into(),
            mode: "completion".into(),
        })
        .unwrap();
    controller.flush_commands();
    assert_eq!(native.borrow().finished, [true]);
    controller.poll();
    assert_eq!(native.borrow().finished, [true, true]);
    assert_eq!(native.borrow().edits, [" arrives "]);
    assert_eq!(locked(&storage).stats, [(" arrives ".into(), true)]);
    assert!(
        callback(Action::Word),
        "the later real claim must remain armed"
    );
    controller.poll();
    assert_eq!(native.borrow().edits, [" arrives ", "tomorrow "]);
    assert_eq!(native.borrow().finished, [true, true, true]);
    assert_eq!(locked(&storage).stats.len(), 2);
}

#[test]
fn continuation_guard_expires_from_acceptance_not_ignored_tabs() {
    let mut h = continuation_guard_harness_in_app(" arrives", "writer");
    assert!(h.invoke_hook(Action::Word));
    h.engine.tick();
    h.elapse(1000);
    h.engine.tick();
    assert!(h.invoke_hook(Action::Word));
    h.engine.tick();
    let token = h.preparation.borrow().pending.as_ref().unwrap().token;
    h.elapse(999);
    h.engine.tick();
    assert!(h.invoke_hook(Action::Word));
    h.engine.tick();
    h.elapse(1);
    h.engine.tick();
    assert!(
        !h.invoke_hook(Action::Word),
        "ordinary Tab resumes at two seconds"
    );
    assert_eq!(h.native.borrow().finished, [true; 4]);
    assert_eq!(h.native.borrow().edits, [" arrives "]);
    assert_eq!(locked(&h.storage).stats, [(" arrives ".into(), true)]);
    assert_eq!(h.worker.borrow().submitted.len(), 1);
    assert_eq!(
        h.preparation.borrow().pending.as_ref().unwrap().token,
        token
    );
}

#[test]
fn continuation_guard_ends_on_terminal_no_offer_or_error_without_retrying() {
    for terminal in ["result", "error"] {
        let mut h = continuation_guard_harness_in_app(" arrives", "writer");
        h.elapse(150);
        h.engine.tick();
        h.engine.tick();
        h.prepared();
        h.response("ready", "", false);
        h.response(terminal, "", true);
        assert!(!h.invoke_hook(Action::Word), "{terminal}");
        h.elapse(500);
        h.engine.tick();
        assert!(!h.invoke_hook(Action::Word), "{terminal}");
        assert_eq!(h.native.borrow().finished, [true]);
        assert_eq!(h.native.borrow().edits, [" arrives "]);
        assert_eq!(h.worker.borrow().submitted.len(), 2);
    }
}

#[test]
fn continuation_guard_replays_admitted_key_after_real_scope_or_policy_revocation() {
    for change in [
        "typing",
        "same_text_input",
        "focus",
        "selection",
        "protected",
        "secure",
        "pause",
        "app_policy",
        "config",
        "suspend",
        "stop",
        "dismiss",
        "native_transaction",
        "expired_capture",
    ] {
        let mut h = if change == "expired_capture" {
            continuation_guard_harness_in_app(" arrives", "writer")
        } else {
            continuation_guard_harness(" arrives")
        };
        assert!(h.invoke_hook(Action::Word), "{change}: initially guarded");
        match change {
            "typing" | "same_text_input" | "focus" | "selection" | "protected" | "secure" => {
                let wake = h.native.borrow().wake.clone().unwrap();
                {
                    let mut native = h.native.borrow_mut();
                    match change {
                        "typing" => {
                            let snapshot = native.snapshot.as_mut().unwrap();
                            snapshot.text = "The update arrives X".into();
                            snapshot.caret = 20;
                            native.revision += 1;
                        }
                        "same_text_input" => native.revision += 1,
                        "focus" => {
                            native.snapshot.as_mut().unwrap().window_id = "other-window".into();
                        }
                        "selection" => {
                            let snapshot = native.snapshot.as_mut().unwrap();
                            snapshot.caret = 0;
                            snapshot.selection_length = 3;
                        }
                        "protected" => native.snapshot.as_mut().unwrap().protected = true,
                        "secure" => native.secure = Some(true),
                        _ => unreachable!(),
                    }
                }
                wake();
            }
            "pause" => h.engine.command(Command::Pause { minutes: 1 }),
            "app_policy" => h.engine.command(Command::ToggleApp {
                app: WHATSAPP_APP_ID.into(),
                domain: String::new(),
            }),
            "config" => h.engine.command(Command::SetHistoryEnabled {
                enabled: !h.engine.config.record_history,
            }),
            "suspend" => h
                .engine
                .command(Command::SuspendShortcuts { suspended: true }),
            "stop" => h.engine.begin_shutdown(),
            "dismiss" => h.engine.command(Command::Action(Action::Dismiss)),
            "native_transaction" => h.native.borrow_mut().claim_valid = false,
            "expired_capture" => {
                h.native.borrow_mut().capture_time =
                    Some((h.time.clone(), Duration::from_secs(2)));
            }
            _ => unreachable!(),
        }
        h.engine.tick();
        assert_eq!(h.native.borrow().finished, [true, false], "{change}");
        assert_eq!(h.native.borrow().edits, [" arrives "], "{change}");
        assert!(
            !h.invoke_hook(Action::Word),
            "{change}: guard must stay revoked"
        );
    }
}

#[test]
fn continuation_guard_never_starts_without_verified_completion_acceptance() {
    let config = Config {
        typo_suppression: false,
        typo_fixes: false,
        ..Config::default()
    };
    let mut h = harness(config.clone(), None);
    h.native.borrow_mut().snapshot = Some(whatsapp_field("The update"));
    assert!(!h.invoke_hook(Action::Word));
    h.force();
    assert!(!h.invoke_hook(Action::Word));
    h.prepared();
    h.response("ready", "", false);
    h.response("result", " arrives", true);
    assert!(
        !h.invoke_hook(Action::Word),
        "an unpainted first offer is not continuation"
    );
    for outcome in [
        Outcome::Dispatched,
        Outcome::Indeterminate,
        Outcome::WrongReadback,
    ] {
        let mut h = harness(config.clone(), None);
        h.native.borrow_mut().snapshot = Some(whatsapp_field("The update"));
        h.offer(" arrives");
        h.drawn(" arrives", "completion");
        h.native.borrow_mut().outcome = outcome;
        assert!(h.invoke_hook(Action::Word));
        h.engine.tick();
        assert!(!h.invoke_hook(Action::Word));
        assert_eq!(h.native.borrow().edits.len(), 1);
    }
    let mut h = harness(config, None);
    h.native.borrow_mut().snapshot = Some(whatsapp_field("Hi :smile"));
    h.observe();
    h.drawn("😄", "emoji");
    assert!(h.invoke_hook(Action::Choice(0)));
    h.engine.tick();
    assert_eq!(h.native.borrow().edits, ["😄"]);
    assert!(
        !h.invoke_hook(Action::Word),
        "emoji acceptance does not create a guard"
    );
}

fn whatsapp_reservation_after_no_offer() -> Harness {
    let mut h = continuation_guard_harness(" arrives");
    h.elapse(WHATSAPP_TAB_SETTLE.as_millis() as u64);
    h.engine.tick();
    h.engine.tick();
    h.prepared();
    h.response("ready", "", false);
    h.response("result", "", true);
    assert_eq!(h.worker.borrow().submitted.len(), 2);
    assert_eq!(h.native.borrow().edits, [" arrives "]);
    assert_eq!(locked(&h.storage).stats, [(" arrives ".into(), true)]);
    h.engine.drain_events();
    h
}

#[test]
fn whatsapp_tab_reservation_expires_after_no_offer_without_work_or_mutation() {
    let mut h = whatsapp_reservation_after_no_offer();
    let before = h.native.borrow().snapshot.clone().unwrap();
    let revision = h.native.borrow().revision;
    let cancelled = h.worker.borrow().cancelled;
    let mut waited = 0;
    for delay in [0, 500, 849, 1, 30000] {
        waited += delay;
        h.elapse(delay);
        h.engine.tick();
        assert!(
            !h.invoke_hook(Action::All),
            "only accept-word Tab is reserved"
        );
        assert_eq!(h.invoke_hook(Action::Word), waited < 1350);
        h.engine.tick();
        assert_eq!(h.native.borrow().snapshot.as_ref(), Some(&before));
        assert_eq!(h.native.borrow().revision, revision);
        assert_eq!(h.native.borrow().edits, [" arrives "]);
        assert_eq!(locked(&h.storage).stats, [(" arrives ".into(), true)]);
        assert_eq!(h.worker.borrow().submitted.len(), 2);
        assert_eq!(h.worker.borrow().cancelled, cancelled);
        assert!(h.preparation.borrow().pending.is_none());
    }
    assert_eq!(h.native.borrow().finished, [true; 4]);
}

#[test]
fn whatsapp_tab_reservation_cannot_accept_or_disarm_later_paint_after_no_offer() {
    let mut h = whatsapp_reservation_after_no_offer();
    // This is an explicit request, never a retry caused by reserved Tabs.
    h.offer("tomorrow");
    assert_eq!(h.worker.borrow().submitted.len(), 3);
    let offer = h
        .engine
        .drain_events()
        .into_iter()
        .rev()
        .find(|event| event["type"] == "suggestion" && event["mode"] == "completion")
        .unwrap();
    assert!(h.invoke_hook(Action::Word));
    let native = h.native.clone();
    let storage = h.storage.clone();
    let callback = native.borrow().hook.clone().unwrap();
    let controller = Controller::with_engine(h.engine).unwrap();
    controller
        .send(Command::PresentationResult {
            key: serde_json::from_value(offer["key"].clone()).unwrap(),
            authority: serde_json::from_value(offer["authority"].clone()).unwrap(),
            revision: offer["revision"].as_u64().unwrap(),
            visible_text: offer["text"].as_str().unwrap().into(),
            mode: "completion".into(),
        })
        .unwrap();
    controller.flush_commands();
    controller.poll();
    assert_eq!(native.borrow().edits, [" arrives "]);
    assert_eq!(native.borrow().finished, [true, true]);
    assert_eq!(locked(&storage).stats, [(" arrives ".into(), true)]);
    assert!(
        callback(Action::Word),
        "fresh rendered claim takes priority over reservation"
    );
    controller.poll();
    assert_eq!(native.borrow().edits, [" arrives ", "tomorrow "]);
    assert_eq!(native.borrow().finished, [true, true, true]);
    assert_eq!(locked(&storage).stats.len(), 2);
}

#[test]
fn whatsapp_tab_reservation_revokes_scope_and_safety_without_reviving() {
    for change in [
        "typing",
        "same_text_input",
        "caret",
        "selection",
        "focus",
        "field",
        "protected",
        "secure",
        "deactivated",
        "capture_unavailable",
        "pause",
        "policy",
        "config",
        "suspend",
        "stop",
        "escape",
        "native_transaction",
    ] {
        let mut h = whatsapp_reservation_after_no_offer();
        let before = h.native.borrow().snapshot.clone().unwrap();
        assert!(
            h.invoke_hook(Action::Word),
            "{change}: reserve before revocation"
        );
        match change {
            "pause" => h.engine.command(Command::Pause { minutes: 1 }),
            "policy" => h.engine.command(Command::ToggleApp {
                app: WHATSAPP_APP_ID.into(),
                domain: String::new(),
            }),
            "config" => h.engine.command(Command::SetHistoryEnabled {
                enabled: !h.engine.config.record_history,
            }),
            "suspend" => h
                .engine
                .command(Command::SuspendShortcuts { suspended: true }),
            "stop" => h.engine.begin_shutdown(),
            "escape" => h.engine.command(Command::Action(Action::Dismiss)),
            _ => {
                let wake = h.native.borrow().wake.clone().unwrap();
                {
                    let mut native = h.native.borrow_mut();
                    match change {
                        "typing" => {
                            let snapshot = native.snapshot.as_mut().unwrap();
                            snapshot.text = "The update arrives X".into();
                            snapshot.caret = 20;
                            native.revision += 1;
                        }
                        "same_text_input" => native.revision += 1,
                        "caret" => native.snapshot.as_mut().unwrap().caret -= 1,
                        "selection" => {
                            let snapshot = native.snapshot.as_mut().unwrap();
                            snapshot.caret = 0;
                            snapshot.selection_length = 3;
                        }
                        "focus" => native.snapshot.as_mut().unwrap().window_id = "other".into(),
                        "field" => native.snapshot.as_mut().unwrap().field_id = "other".into(),
                        "protected" => native.snapshot.as_mut().unwrap().protected = true,
                        "secure" => native.secure = Some(true),
                        "deactivated" => native.snapshot = None,
                        "capture_unavailable" => {
                            native.capture_unavailable = true;
                            native.transient_capture = true;
                        }
                        "native_transaction" => native.claim_valid = false,
                        _ => unreachable!(),
                    }
                }
                wake();
            }
        }
        h.engine.tick();
        assert_eq!(h.native.borrow().finished, [true, false], "{change}");
        assert_eq!(h.native.borrow().edits, [" arrives "], "{change}");
        {
            let mut native = h.native.borrow_mut();
            native.snapshot = Some(before);
            native.secure = Some(false);
            native.claim_valid = true;
            native.capture_unavailable = false;
        }
        h.elapse(50);
        h.engine.tick();
        assert!(
            !h.invoke_hook(Action::Word),
            "{change}: old intent must not revive"
        );
        assert_eq!(locked(&h.storage).stats, [(" arrives ".into(), true)]);
    }
}

#[test]
fn whatsapp_tab_reservation_is_revoked_by_a_new_unconfirmed_edit() {
    for outcome in [
        Outcome::Dispatched,
        Outcome::Indeterminate,
        Outcome::WrongReadback,
    ] {
        let mut h = whatsapp_reservation_after_no_offer();
        h.offer("tomorrow");
        h.drawn("tomorrow", "completion");
        h.native.borrow_mut().outcome = outcome;
        assert!(h.invoke_hook(Action::Word), "real paint has priority");
        h.engine.tick();
        assert_eq!(h.native.borrow().edits, [" arrives ", "tomorrow "]);
        assert_eq!(locked(&h.storage).stats, [(" arrives ".into(), true)]);
        assert!(
            !h.invoke_hook(Action::Word),
            "old verified intent cannot cover an unknown edit"
        );
        h.elapse(2500);
        h.engine.tick();
        assert!(!h.invoke_hook(Action::Word));
        assert_eq!(locked(&h.storage).stats, [(" arrives ".into(), true)]);
    }
}

#[test]
fn whatsapp_tab_reservation_is_not_extended_to_other_app_ids() {
    for app_id in ["writer", "net.whatsapp.WhatsApp.beta"] {
        let mut h = continuation_guard_harness_in_app(" arrives", app_id);
        h.elapse(2000);
        h.engine.tick();
        assert!(
            !h.invoke_hook(Action::Word),
            "{app_id}: bounded guard expired"
        );
        h.engine.tick();
        h.prepared();
        h.response("ready", "", false);
        h.response("result", "", true);
        assert!(
            !h.invoke_hook(Action::Word),
            "{app_id}: ordinary no-offer passthrough"
        );
        assert_eq!(h.native.borrow().edits, [" arrives "]);
        assert_eq!(h.native.borrow().finished, [true]);
    }
}
#[test]
fn whatsapp_completion_renews_after_unclaimed_tab_changes_prefix() {
    for inserted in ["\t", "    "] {
        for gap in ["debounce", "preparation", "model"] {
            let config = Config {
                debounce_ms: 150,
                completion_length: "medium".into(),
                trailing_space: true,
                min_chars: 1,
                complete_inside_text: true,
                punctuation_mode: "full".into(),
                typo_suppression: false,
                typo_fixes: true,
                screen_context: false,
                screenshot_context: false,
                clipboard_context: false,
                ..Config::default()
            };
            // A pending dictionary must not block an insertion-only field,
            // even though its dedicated emoji capability allows shortcodes.
            let spelling = Arc::new(Mutex::new(SpellState::default()));
            let mut h = harness(config, Some(Arc::new(Dictionary(spelling))));
            let before = whatsapp_field("The update");
            h.native.borrow_mut().snapshot = Some(before.clone());
            h.offer(" arrives");
            let offer = h
                .engine
                .drain_events()
                .into_iter()
                .find(|event| event["type"] == "suggestion" && event["mode"] == "completion")
                .unwrap();
            h.acknowledge_offer(&offer);
            assert!(h.invoke_hook(Action::Word));
            h.engine.tick();
            assert_eq!(
                h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
                "The update arrives "
            );
            assert_eq!(h.native.borrow().finished, [true]);

            // The accepted insertion's delayed AX notification is not a
            // second user edit and must not latch the new draft as tried.
            let wake = h.native.borrow().wake.clone().unwrap();
            h.native.borrow_mut().notification_revision += 1;
            wake();
            h.engine.tick();
            // Authored navigation ends the accepted-edit guard even if the
            // captured text is unchanged. Subsequent Tab is host-owned.
            {
                let mut native = h.native.borrow_mut();
                native.revision += 1;
                native.input_at = Some(h.engine.now());
            }
            wake();
            h.engine.tick();
            let mut retired_preparation = None;
            let mut retired_request = None;
            if gap != "debounce" {
                h.elapse(150);
                h.engine.tick();
                h.engine.tick();
                if gap == "model" {
                    h.prepared();
                    h.response("ready", "", false);
                    retired_request = h.engine.request.as_ref().map(|request| request.id);
                    assert!(retired_request.is_some());
                } else {
                    let pending = h.preparation.borrow();
                    let pending = pending.pending.as_ref().expect("renewal preparation");
                    retired_preparation = Some((pending.token, pending.epoch));
                }
            } else {
                h.elapse(40);
            }
            assert!(h.engine.suggestion.text.is_empty());
            assert!(
                !h.invoke_hook(Action::Word),
                "{gap}: ordinary Tab is not claimed"
            );
            assert_eq!(h.native.borrow().finished, [true]);

            // A physical keydown can wake the owner before the host inserts
            // its tab. Do not replace the field with the generic fixture:
            // capabilities, PID, window and document authority stay intact.
            let revision = h.native.borrow().revision;
            {
                let mut native = h.native.borrow_mut();
                native.revision += 1;
                native.input_at = Some(h.engine.now());
            }
            wake();
            h.engine.tick();
            let captures = h.native.borrow().capture_count;
            h.elapse(10);
            let prefix = format!("The update arrives {inserted}");
            {
                let mut native = h.native.borrow_mut();
                let snapshot = native.snapshot.as_mut().unwrap();
                snapshot.text = prefix.clone().into();
                snapshot.caret = prefix.chars().count();
                snapshot.caret_rect = Some([80., 20., 1., 18.]);
                native.notification_revision += 1;
            }
            wake();
            h.engine.tick();
            assert!(h.native.borrow().capture_count > captures);
            assert_eq!(h.native.borrow().revision, revision + 1);
            let current = h.engine.candidate.as_ref().unwrap();
            assert_eq!(current.prefix(), prefix);
            assert!(current.same_authority(&before));
            assert!(!current.can_replace);
            assert!(current.can_replace_emoji);
            assert!(current.inline_safe());
            assert!(current.eligible(1));
            assert_eq!(h.engine.candidate_revision, revision + 1);
            assert!(h.engine.request.is_none());

            // The host's later selection notification keeps the same user
            // revision and must not restart the ordinary typing debounce.
            h.elapse(5);
            h.native.borrow_mut().notification_revision += 1;
            wake();
            h.engine.tick();
            h.elapse(134);
            h.engine.tick();
            assert!(h.preparation.borrow().pending.is_none());
            assert!(!h.invoke_hook(Action::Word));
            h.elapse(1);
            h.engine.tick();
            h.engine.tick();
            let renewed_token = {
                let queued = h.preparation.borrow();
                let queued = queued
                    .pending
                    .as_ref()
                    .expect("automatic renewal after Tab");
                assert_eq!(queued.snapshot.prefix(), prefix);
                assert!(queued.snapshot.same_authority(&before));
                assert!(!queued.snapshot.can_replace);
                assert!(queued.snapshot.can_replace_emoji);
                queued.token
            };

            // Late preparation/model delivery for the pre-Tab prefix must
            // neither publish old text nor consume the renewed request.
            if let Some((token, epoch)) = retired_preparation {
                h.preparation.borrow_mut().results.push(Prepared {
                    token,
                    epoch,
                    options: GenerationOptions::default(),
                    context_status: "off".into(),
                    context_diagnostic: ContextPreparationDiagnostic::default(),
                    warning: String::new(),
                    reference_expires: None,
                });
                h.engine.tick();
                assert_eq!(
                    h.preparation.borrow().pending.as_ref().unwrap().token,
                    renewed_token
                );
            }
            h.prepared();
            assert_eq!(h.worker.borrow().submitted.last().unwrap().1, prefix);
            if let Some(id) = retired_request {
                for kind in ["ready", "result", "done"] {
                    h.worker.borrow_mut().events.push(WorkerEvent {
                        id,
                        text: " obsolete".into(),
                        final_: true,
                        ..WorkerEvent::new(kind, id)
                    });
                }
                h.engine.tick();
                assert!(h.engine.suggestion.text.is_empty());
                assert!(!h.invoke_hook(Action::Word));
            }
            h.response("ready", "", false);
            h.response("result", "tomorrow", true);
            let offer = h
                .engine
                .drain_events()
                .into_iter()
                .find(|event| event["type"] == "suggestion" && event["mode"] == "completion")
                .expect("a new prefix receives a new offer without Force");
            assert_eq!(offer["text"], "tomorrow");
            assert!(!h.invoke_hook(Action::Word), "fresh paint is required");
            h.acknowledge_offer(&offer);
            assert!(h.invoke_hook(Action::Word));
            h.engine.tick();
            let native = h.native.borrow();
            let after = native.snapshot.as_ref().unwrap();
            assert_eq!(after.text.as_ref(), format!("{prefix}tomorrow "));
            assert!(after.same_authority(&before));
            assert!(!after.can_replace);
            assert!(after.can_replace_emoji);
            assert_eq!(native.finished, [true, true]);
            assert_eq!(native.edits, [" arrives ", "tomorrow "]);
        }
    }
}
#[test]
fn whatsapp_dispatched_completion_renews_after_confirmation_or_real_typing() {
    for intervening_input in [false, true] {
        let config = Config {
            debounce_ms: 150,
            trailing_space: true,
            typo_suppression: false,
            typo_fixes: true,
            statistics_enabled: true,
            screen_context: false,
            screenshot_context: false,
            clipboard_context: false,
            ..Config::default()
        };
        let spelling = Arc::new(Mutex::new(SpellState::default()));
        let mut h = harness(config, Some(Arc::new(Dictionary(spelling))));
        let before = whatsapp_field("The update");
        h.native.borrow_mut().snapshot = Some(before.clone());
        h.offer(" arrives");
        h.drawn(" arrives", "completion");
        h.native.borrow_mut().outcome = Outcome::Dispatched;
        assert!(h.invoke_hook(Action::Word));
        h.engine.tick();
        assert!(h.engine.pending_edit.is_some());
        assert!(locked(&h.storage).stats.is_empty());
        assert!(!h.invoke_hook(Action::Word));
        let wake = h.native.borrow().wake.clone().unwrap();

        // Dispatch may expose the unchanged value before its final readback.
        // The debounce expiring is not evidence of successful native input.
        h.native.borrow_mut().notification_revision += 1;
        wake();
        h.elapse(150);
        h.engine.tick();
        assert!(h.engine.pending_edit.is_some());
        assert!(h.preparation.borrow().pending.is_none());
        assert_eq!(h.worker.borrow().submitted.len(), 1);
        let prefix = if intervening_input {
            "The update arrives \t"
        } else {
            "The update arrives "
        };
        {
            let mut native = h.native.borrow_mut();
            let snapshot = native.snapshot.as_mut().unwrap();
            snapshot.text = prefix.into();
            snapshot.caret = prefix.chars().count();
            native.notification_revision += 1;
            if intervening_input {
                native.revision += 1;
                native.input_at = Some(h.engine.now());
            }
        }
        wake();
        h.engine.tick();
        assert!(h.engine.pending_edit.is_none());
        assert_eq!(
            locked(&h.storage).stats.len(),
            usize::from(!intervening_input),
            "real user input must not become a delayed native acceptance"
        );
        assert_eq!(h.native.borrow().edits, [" arrives "]);
        let settle = if intervening_input {
            150
        } else {
            WHATSAPP_TAB_SETTLE.as_millis() as u64
        };
        h.elapse(settle - 1);
        h.engine.tick();
        assert!(h.preparation.borrow().pending.is_none());
        h.elapse(1);
        h.engine.tick();
        h.engine.tick();
        h.prepared();
        assert_eq!(h.worker.borrow().submitted[1].1, prefix);
        h.response("ready", "", false);
        h.response("result", "", true);
        for tick in 1..=3 {
            h.native.borrow_mut().notification_revision += 1;
            wake();
            h.elapse(1000);
            h.engine.tick();
            assert_eq!(h.invoke_hook(Action::Word), !intervening_input && tick == 1);
            h.engine.tick();
            assert_eq!(
                locked(&h.storage).stats.len(),
                usize::from(!intervening_input)
            );
            assert!(h.preparation.borrow().pending.is_none());
            assert_eq!(h.worker.borrow().submitted.len(), 2);
            assert_eq!(h.native.borrow().edits, [" arrives "]);
        }

        // No-offer suppresses duplicate work only for the attempted draft;
        // real typing must still schedule a continuation of the new prefix.
        let typed = format!("{prefix}tomorrow");
        {
            let mut native = h.native.borrow_mut();
            let snapshot = native.snapshot.as_mut().unwrap();
            snapshot.text = typed.clone().into();
            snapshot.caret = typed.chars().count();
            native.revision += 1;
            native.input_at = Some(h.engine.now());
            native.outcome = Outcome::Applied;
        }
        wake();
        h.engine.tick();
        h.elapse(150);
        h.engine.tick();
        h.engine.tick();
        h.prepared();
        assert_eq!(h.worker.borrow().submitted.len(), 3);
        assert_eq!(h.worker.borrow().submitted[2].1, typed);
        h.response("ready", "", false);
        h.response("result", " morning", true);
        h.drawn(" morning", "completion");
        assert!(h.invoke_hook(Action::Word));
        h.engine.tick();
        let native = h.native.borrow();
        let after = native.snapshot.as_ref().unwrap();
        assert_eq!(after.text.as_ref(), format!("{typed} morning "));
        assert!(after.same_authority(&before));
        assert!(!after.can_replace);
        assert!(after.can_replace_emoji);
        assert_eq!(native.edits, [" arrives ", " morning "]);
        assert_eq!(
            native.finished,
            vec![true; if intervening_input { 2 } else { 3 }]
        );
        assert_eq!(
            locked(&h.storage).stats.len(),
            1 + usize::from(!intervening_input)
        );
    }
}
fn unconfirmed_completion_harness(outcome: Outcome) -> Harness {
    let config = Config {
        debounce_ms: 150,
        trailing_space: true,
        typo_suppression: false,
        typo_fixes: true,
        statistics_enabled: true,
        record_history: false,
        screen_context: false,
        screenshot_context: false,
        clipboard_context: false,
        ..Config::default()
    };
    let spelling = Arc::new(Mutex::new(SpellState::default()));
    let mut h = harness(config, Some(Arc::new(Dictionary(spelling))));
    h.native.borrow_mut().snapshot = Some(whatsapp_field("The update"));
    h.offer(" arrives");
    h.drawn(" arrives", "completion");
    h.native.borrow_mut().outcome = outcome;
    assert!(h.invoke_hook(Action::Word));
    h.engine.tick();
    assert_eq!(h.native.borrow().edits, [" arrives "]);
    assert!(locked(&h.storage).stats.is_empty());
    h
}

#[test]
fn transient_dispatched_capture_confirms_once_and_renews_only_after_exact_readback() {
    let mut h = unconfirmed_completion_harness(Outcome::Dispatched);
    let before = h.native.borrow().snapshot.clone().unwrap();
    let revision = h.native.borrow().revision;
    let epoch = h.engine.current_epoch();
    {
        let mut native = h.native.borrow_mut();
        native.capture_unavailable = true;
        native.transient_capture = true;
        native.notify_during_capture = true;
    }
    for elapsed in [50, 100, 300] {
        let captures = h.native.borrow().capture_count;
        h.elapse(elapsed);
        h.engine.tick();
        assert!(
            h.native.borrow().capture_count > captures,
            "normal capture must keep running"
        );
        assert!(
            h.engine.pending_edit.is_some(),
            "fresh safe None retains only the pending edit"
        );
        assert!(locked(&h.storage).stats.is_empty());
        assert_eq!(h.native.borrow().edits, [" arrives "]);
        assert_eq!(h.native.borrow().revision, revision);
        assert_eq!(h.worker.borrow().submitted.len(), 1);
        assert!(h.preparation.borrow().pending.is_none());
        assert!(
            !h.invoke_hook(Action::Word),
            "unconfirmed work never creates a Tab guard"
        );
    }
    assert!(
        h.engine.current_epoch() > epoch,
        "the failed capture delivered an AX notification"
    );
    assert!(h.native.borrow().transient_checks >= 3);
    {
        let mut native = h.native.borrow_mut();
        native.capture_unavailable = false;
        native.snapshot = edit_snapshot(&before, before.caret, 0, " arrives ");
        native.notification_revision += 1;
    }
    let wake = h.native.borrow().wake.clone().unwrap();
    wake();
    h.engine.tick();
    assert!(h.engine.pending_edit.is_none());
    assert_eq!(locked(&h.storage).stats, [(" arrives ".into(), true)]);
    assert_eq!(
        h.engine
            .whatsapp_diagnostic
            .counters
            .confirmed_completion_edits,
        1
    );
    assert!(
        h.invoke_hook(Action::Word),
        "only the exact confirmation creates a guard"
    );
    h.engine.tick();
    assert_eq!(h.native.borrow().edits, [" arrives "]);
    assert_eq!(locked(&h.storage).stats, [(" arrives ".into(), true)]);
    h.elapse(WHATSAPP_TAB_SETTLE.as_millis() as u64);
    h.engine.tick();
    h.engine.tick();
    h.prepared();
    assert_eq!(h.worker.borrow().submitted.len(), 2);
    assert_eq!(h.worker.borrow().submitted[1].1, "The update arrives ");
    h.response("ready", "", false);
    h.response("result", "tomorrow", true);
    h.native.borrow_mut().outcome = Outcome::Applied;
    h.drawn("tomorrow", "completion");
    assert!(h.invoke_hook(Action::Word));
    h.engine.tick();
    assert_eq!(h.native.borrow().edits, [" arrives ", "tomorrow "]);
    assert_eq!(h.native.borrow().finished, [true, true, true]);
    assert_eq!(locked(&h.storage).stats.len(), 2);
    assert_eq!(
        h.engine
            .whatsapp_diagnostic
            .counters
            .confirmed_completion_edits,
        2
    );
}

#[test]
fn transient_dispatched_capture_revokes_on_scope_security_input_policy_or_proof_race() {
    for change in [
        "focus",
        "secure",
        "deactivated",
        "user",
        "policy",
        "protected",
        "selection",
        "scope_refused",
        "proof_epoch",
    ] {
        let mut h = unconfirmed_completion_harness(Outcome::Dispatched);
        let before = h.native.borrow().snapshot.clone().unwrap();
        {
            let mut native = h.native.borrow_mut();
            native.capture_unavailable = true;
            native.transient_capture = true;
        }
        h.elapse(50);
        h.engine.tick();
        assert!(h.engine.pending_edit.is_some());
        match change {
            "focus" => {
                h.native.borrow_mut().snapshot.as_mut().unwrap().window_id =
                    "other-window".into();
            }
            "secure" => h.native.borrow_mut().secure = Some(true),
            "deactivated" => h.native.borrow_mut().snapshot = None,
            "user" => h.native.borrow_mut().revision += 1,
            "policy" => h.engine.command(Command::Pause { minutes: 1 }),
            "protected" => h.native.borrow_mut().snapshot.as_mut().unwrap().protected = true,
            "selection" => {
                h.native
                    .borrow_mut()
                    .snapshot
                    .as_mut()
                    .unwrap()
                    .selection_length = 1
            }
            "scope_refused" => h.native.borrow_mut().transient_scope_valid = false,
            "proof_epoch" => h.native.borrow_mut().notify_during_transient_proof = true,
            _ => unreachable!(),
        }
        h.elapse(50);
        h.engine.tick();
        assert!(h.engine.pending_edit.is_none(), "{change}");
        {
            let mut native = h.native.borrow_mut();
            native.capture_unavailable = false;
            native.secure = Some(false);
            native.transient_scope_valid = true;
            native.snapshot = edit_snapshot(&before, before.caret, 0, " arrives ");
        }
        h.observe();
        assert!(
            locked(&h.storage).stats.is_empty(),
            "{change}: later equality cannot revive it"
        );
        assert_eq!(h.native.borrow().edits, [" arrives "], "{change}");
        assert_eq!(
            h.engine
                .whatsapp_diagnostic
                .counters
                .confirmed_completion_edits,
            0
        );
        assert!(
            !h.invoke_hook(Action::Word),
            "{change}: no verified continuation"
        );
    }
}

#[test]
fn transient_dispatched_capture_deadline_precedes_even_exact_or_slow_readback() {
    for defer_before in [false, true] {
        for slow in [false, true] {
            let mut h = unconfirmed_completion_harness(Outcome::Dispatched);
            let before = h.native.borrow().snapshot.clone().unwrap();
            let started = h.engine.pending_edit.as_ref().unwrap().at;
            if defer_before {
                {
                    let mut native = h.native.borrow_mut();
                    native.capture_unavailable = true;
                    native.transient_capture = true;
                }
                for _ in 0..3 {
                    h.elapse(600);
                    h.engine.tick();
                    assert!(h.engine.pending_edit.is_some());
                    assert_eq!(h.engine.pending_edit.as_ref().unwrap().at, started);
                }
            }
            let elapsed = h.engine.now().duration_since(started).as_millis() as u64;
            h.elapse(if slow { 1900 - elapsed } else { 2000 - elapsed });
            {
                let mut native = h.native.borrow_mut();
                native.capture_unavailable = false;
                native.snapshot = edit_snapshot(&before, before.caret, 0, " arrives ");
                if slow {
                    native.capture_time = Some((h.time.clone(), Duration::from_millis(200)));
                }
                native.notification_revision += 1;
            }
            let wake = h.native.borrow().wake.clone().unwrap();
            wake();
            h.engine.tick();
            assert!(h.engine.pending_edit.is_none());
            assert!(
                locked(&h.storage).stats.is_empty(),
                "late exact readback is not acceptance"
            );
            assert_eq!(h.native.borrow().edits, [" arrives "]);
            assert_eq!(
                h.engine
                    .whatsapp_diagnostic
                    .counters
                    .confirmed_completion_edits,
                0
            );
            assert!(!h.invoke_hook(Action::Word));
        }
    }
}

#[test]
fn transient_capture_does_not_rehabilitate_plain_none_errors_or_unknown_edits() {
    for failure in [
        "plain_none",
        "capture_error",
        "indeterminate",
        "readback_mismatch",
    ] {
        let outcome = match failure {
            "indeterminate" => Outcome::Indeterminate,
            "readback_mismatch" => Outcome::WrongReadback,
            _ => Outcome::Dispatched,
        };
        let mut h = unconfirmed_completion_harness(outcome);
        let before = h.native.borrow().snapshot.clone().unwrap();
        {
            let mut native = h.native.borrow_mut();
            native.capture_unavailable = true;
            native.capture_error = failure == "capture_error";
            native.transient_capture = failure != "plain_none";
        }
        h.elapse(50);
        h.engine.tick();
        assert!(h.engine.pending_edit.is_none(), "{failure}");
        if failure != "plain_none" {
            assert_eq!(h.native.borrow().transient_checks, 0, "{failure}");
        }
        {
            let mut native = h.native.borrow_mut();
            native.capture_unavailable = false;
            native.capture_error = false;
            native.snapshot = edit_snapshot(&before, before.caret, 0, " arrives ");
        }
        h.observe();
        assert!(locked(&h.storage).stats.is_empty(), "{failure}");
        assert_eq!(h.native.borrow().edits, [" arrives "], "{failure}");
        assert!(!h.invoke_hook(Action::Word), "{failure}");
    }
}
#[test]
fn full_acceptance_renews_once_and_empty_result_does_not_retry() {
    let config = Config {
        debounce_ms: 200,
        typo_suppression: false,
        typo_fixes: false,
        ..Config::default()
    };
    let mut h = harness(config, None);
    h.offer(" arrives tomorrow");
    let offer = h
        .engine
        .drain_events()
        .into_iter()
        .find(|event| event["type"] == "suggestion" && event["mode"] == "completion")
        .unwrap();
    h.acknowledge_offer(&offer);
    assert!(h.invoke_hook(Action::All));
    h.engine.tick();
    {
        let native = h.native.borrow();
        let snapshot = native.snapshot.as_ref().unwrap();
        assert_eq!(snapshot.text.as_ref(), "The update arrives tomorrow");
        assert_eq!(snapshot.caret, 27);
        assert_eq!(snapshot.selection_length, 0);
        assert_eq!(native.finished, [true]);
    }
    assert!(h.invoke_hook(Action::Word));
    h.engine.tick();
    assert_eq!(h.native.borrow().edits, [" arrives tomorrow"]);
    assert!(!h.invoke_hook(Action::All));
    assert!(h.preparation.borrow().pending.is_none());
    h.elapse(200);
    h.engine.tick();
    // Scheduling and native preparation run on successive owner turns.
    h.engine.tick();
    h.prepared();
    assert_eq!(
        h.worker.borrow().submitted[1].1,
        "The update arrives tomorrow"
    );
    h.response("ready", "", false);
    h.response("result", "", true);
    for _ in 0..3 {
        h.elapse(1000);
        h.engine.tick();
        assert!(!h.invoke_hook(Action::Word));
        assert!(!h.invoke_hook(Action::All));
        assert!(h.preparation.borrow().pending.is_none());
        assert_eq!(h.worker.borrow().submitted.len(), 2);
        assert_eq!(h.native.borrow().edits, [" arrives tomorrow"]);
    }
}
#[test]
fn final_completion_waits_for_pending_spelling_instead_of_losing_explicit_force() {
    let spelling = Arc::new(Mutex::new(SpellState::default()));
    let mut c = Config::default();
    c.typo_suppression = true;
    let mut h = harness(c, Some(Arc::new(Dictionary(spelling.clone()))));
    h.offer(" arrives tomorrow");
    assert!(
        !h.engine
            .drain_events()
            .iter()
            .any(|e| e["type"] == "suggestion")
    );
    locked(&spelling).ready = true;
    h.engine.tick();
    assert!(
        h.engine
            .drain_events()
            .iter()
            .any(|e| e["type"] == "suggestion" && e["text"] == " arrives tomorrow")
    );
    locked(&spelling).release = true;
}
#[test]
fn dispatched_edit_counts_only_after_exact_observation_and_uncertain_is_never_replayed() {
    for outcome in [
        Outcome::Dispatched,
        Outcome::Indeterminate,
        Outcome::WrongReadback,
    ] {
        let mut h = harness(Config::default(), None);
        h.offer(" arrives");
        let trace_id = h.engine.diagnostic_traces[PresentationLane::Inline as usize].unwrap();
        h.drawn(" arrives", "completion");
        h.native.borrow_mut().outcome = outcome;
        assert!(h.invoke_hook(Action::All));
        h.engine.tick();
        assert!(locked(&h.storage).stats.is_empty());
        let snapshot = locked(&h.engine.diagnostics).snapshot();
        assert_eq!(
            snapshot
                .traces
                .iter()
                .find(|trace| trace.trace_id == trace_id)
                .unwrap()
                .outcome,
            if matches!(outcome, Outcome::Dispatched) {
                None
            } else {
                Some(crate::diagnostics::Outcome::Unknown)
            }
        );
        assert_eq!(h.native.borrow().finished, vec![true]);
        assert!(!h.invoke_hook(Action::All));
        h.engine.tick();
        assert_eq!(h.native.borrow().edits.len(), 1);
        if matches!(outcome, Outcome::Dispatched) {
            let before = h.native.borrow().snapshot.clone().unwrap();
            h.native.borrow_mut().snapshot =
                edit_snapshot(&before, before.caret, 0, " arrives");
            h.observe();
            assert_eq!(locked(&h.storage).stats, vec![(" arrives".into(), true)]);
            let snapshot = locked(&h.engine.diagnostics).snapshot();
            assert_eq!(
                snapshot
                    .traces
                    .iter()
                    .find(|trace| trace.trace_id == trace_id)
                    .unwrap()
                    .outcome,
                Some(crate::diagnostics::Outcome::Accepted)
            );
        }
    }
}
#[test]
fn dispatched_emoji_selection_confirms_once_only_after_exact_glyph_readback() {
    for change in [
        "none",
        "selection",
        "text",
        "authority",
        "revision",
        "emoji_capability",
        "ordinary_capability",
        "mode",
        "multiline",
        "protected",
        "expired",
        "paused",
        "final_capability",
    ] {
        let config = Config {
            emoji_enabled: true,
            statistics_enabled: true,
            typo_suppression: false,
            typo_fixes: false,
            ..Config::default()
        };
        let mut h = harness(config, None);
        let mut before = field("Olá 🖋 :smile:!");
        before.app_id = WHATSAPP_APP_ID.into();
        before.caret = 13;
        before.can_replace = false;
        before.can_replace_emoji = true;
        h.native.borrow_mut().snapshot = Some(before.clone());
        h.observe();
        let offer = h
            .engine
            .drain_events()
            .into_iter()
            .find(|event| event["type"] == "suggestion" && event["mode"] == "emoji")
            .expect("the emoji-only native capability must offer the shortcode");
        assert_eq!(offer["text"], "😄");
        h.acknowledge_offer(&offer);
        h.native.borrow_mut().outcome = Outcome::Dispatched;
        assert!(h.invoke_hook(Action::Choice(0)));
        h.engine.tick();
        assert!(locked(&h.storage).stats.is_empty());
        assert_eq!(h.native.borrow().finished, [true]);

        let mut selected = before.clone();
        selected.caret = 6;
        selected.selection_length = 7;
        match change {
            "selection" => selected.selection_length = 6,
            "text" => selected.text = "Olá 🖋 :smile:?".into(),
            "authority" => selected.window_revision = "other-document".into(),
            "revision" => h.native.borrow_mut().revision += 1,
            "emoji_capability" => selected.can_replace_emoji = false,
            "ordinary_capability" => selected.can_replace = true,
            "mode" => selected.on_demand_only = true,
            "multiline" => selected.multiline = false,
            "protected" => selected.protected = true,
            "expired" => h.elapse(2000),
            "paused" => h.engine.command(Command::Pause { minutes: 1 }),
            _ => {}
        }
        let wake = {
            let mut native = h.native.borrow_mut();
            native.snapshot = Some(selected);
            native.notification_revision += 1;
            native.wake.clone().unwrap()
        };
        wake();
        h.observe();
        assert!(locked(&h.storage).stats.is_empty(), "{change}");
        assert!(!h.invoke_hook(Action::Choice(0)), "{change}");
        assert_eq!(h.native.borrow().edits, ["😄"], "{change}");

        let mut after = before;
        after.text = "Olá 🖋 😄!".into();
        after.caret = 7;
        if change == "final_capability" {
            after.can_replace_emoji = false;
        }
        h.native.borrow_mut().snapshot = Some(after.clone());
        h.observe();
        let expected = if change == "none" {
            vec![("😄".into(), true)]
        } else {
            Vec::new()
        };
        assert_eq!(locked(&h.storage).stats, expected, "{change}");
        after.can_replace_emoji = true;
        h.native.borrow_mut().snapshot = Some(after);
        h.observe();
        assert_eq!(locked(&h.storage).stats, expected, "{change}");
        assert_eq!(h.native.borrow().edits, ["😄"], "{change}");
        let native = h.native.borrow();
        let snapshot = native.snapshot.as_ref().unwrap();
        assert_eq!(snapshot.text.as_ref(), "Olá 🖋 😄!");
        assert_eq!(snapshot.caret, 7);
        assert_eq!(snapshot.selection_length, 0);
    }
}

#[test]
fn emoji_only_capability_does_not_enable_corrections_or_synonyms() {
    for ordinary in [false, true] {
        let spelling = Arc::new(Mutex::new(SpellState {
            ready: true,
            suspected: true,
            replacement: "update".into(),
            release: true,
            ..Default::default()
        }));
        let config = Config {
            prompt_style: "writing".into(),
            emoji_enabled: true,
            synonyms_enabled: true,
            typo_fixes: true,
            typo_suppression: false,
            ..Config::default()
        };
        let mut h = harness(config, Some(Arc::new(Dictionary(spelling))));
        {
            let mut native = h.native.borrow_mut();
            let snapshot = native.snapshot.as_mut().unwrap();
            snapshot.can_replace = ordinary;
            snapshot.can_replace_emoji = true;
            snapshot.inline_render = Some(InlineRender {
                font_name: "Fixture".into(),
                font_size: 14.,
                baseline: 34.,
                clip_rect: [0., 0., 500., 80.],
                ascent: 12.,
                descent: 3.,
                source: "native".into(),
                ..Default::default()
            });
        }
        h.observe();
        assert_eq!(
            h.engine
                .drain_events()
                .iter()
                .any(|event| event["mode"] == "correction"),
            ordinary
        );
        {
            let mut native = h.native.borrow_mut();
            let snapshot = native.snapshot.as_mut().unwrap();
            snapshot.caret = 4;
            snapshot.selection_length = 6;
        }
        h.observe();
        assert_eq!(h.invoke_hook(Action::Synonyms), ordinary);
        h.engine.tick();
        assert_eq!(h.preparation.borrow().pending.is_some(), ordinary);
        assert!(h.native.borrow().edits.is_empty());
    }
}

#[test]
fn selected_replacement_capability_loss_counts_once_only_for_exact_readback() {
    for dispatched in [false, true] {
        for change in [
            "none",
            "authority",
            "protection",
            "text",
            "caret",
            "selection",
            "mode",
            "invalid_range",
        ] {
            let mut config = Config::default();
            config.prompt_style = "writing".into();
            config.statistics_enabled = true;
            let mut h = harness(config, None);
            let mut selected = field("A useful update");
            selected.caret = 2;
            selected.selection_length = 6;
            selected.can_replace = true;
            selected.on_demand_only = true;
            h.native.borrow_mut().snapshot = Some(selected.clone());
            h.engine.command(Command::Action(Action::Synonyms));
            h.engine.tick();
            h.prepared();
            h.response("ready", "", false);
            h.response("result", "[\"helpful\",\"practical\"]", true);
            h.drawn("helpful\npractical", "synonyms");

            let mut exact = selected;
            exact.text = "A helpful update".into();
            exact.caret = 9;
            exact.selection_length = 0;
            exact.can_replace = false;
            let mut readback = exact.clone();
            match change {
                "authority" => readback.window_revision = "other-document".into(),
                "protection" => readback.protected = true,
                "text" => readback.text = "A helpful updates".into(),
                "caret" => readback.caret = 8,
                "selection" => readback.selection_length = 1,
                "mode" => readback.on_demand_only = false,
                "invalid_range" => readback.caret = usize::MAX,
                _ => {}
            }
            {
                let mut native = h.native.borrow_mut();
                if dispatched {
                    native.outcome = Outcome::Dispatched;
                } else {
                    native.edit_readback = Some(readback.clone());
                }
            }
            assert!(h.invoke_hook(Action::Choice(0)));
            h.engine.tick();
            if dispatched {
                assert!(locked(&h.storage).stats.is_empty());
                h.native.borrow_mut().snapshot = Some(readback);
                h.observe();
            }
            let expected = if change == "none" {
                vec![("helpful".into(), true)]
            } else {
                Vec::new()
            };
            assert_eq!(locked(&h.storage).stats, expected, "{change}, {dispatched}");
            assert!(!h.invoke_hook(Action::Choice(0)));
            h.engine.command(Command::Action(Action::Choice(0)));
            h.engine.tick();
            // A later matching observation cannot revive a refused or consumed edit.
            h.native.borrow_mut().snapshot = Some(exact);
            h.observe();
            assert_eq!(locked(&h.storage).stats, expected, "{change}, {dispatched}");
            assert_eq!(h.native.borrow().edits, ["helpful"]);
        }
    }
}

#[test]
fn insertion_capability_changes_and_arbitrary_replacement_loss_never_count_or_retry() {
    for (replacement, before_capability) in [(false, false), (false, true), (true, true)] {
        let mut config = Config::default();
        config.statistics_enabled = true;
        config.trailing_space = false;
        config.emoji_enabled = true;
        config.emoticons_enabled = true;
        config.typo_suppression = false;
        config.typo_fixes = false;
        let mut h = harness(config, None);
        let (text, action, mut readback) = if replacement {
            h.native.borrow_mut().snapshot = Some(field("Olá  <3"));
            h.observe();
            let values = h.engine.choices.as_ref().unwrap().values.clone();
            h.drawn(&values.join("\n"), "emoji");
            let text = values[0].clone();
            let readback = field(&format!("Olá  {text}"));
            (text, Action::Choice(0), readback)
        } else {
            h.native.borrow_mut().snapshot.as_mut().unwrap().can_replace = before_capability;
            h.offer(" arrives");
            h.drawn(" arrives", "completion");
            (" arrives".into(), Action::All, field("The update arrives"))
        };
        readback.can_replace = !before_capability;
        h.native.borrow_mut().edit_readback = Some(readback);
        assert!(h.invoke_hook(action.clone()));
        h.engine.tick();
        assert!(locked(&h.storage).stats.is_empty());
        assert!(!h.invoke_hook(action.clone()));
        h.engine.command(Command::Action(action));
        h.engine.tick();
        assert!(locked(&h.storage).stats.is_empty());
        assert_eq!(h.native.borrow().edits, [text]);
    }
}
#[test]
fn rejected_native_edit_returns_original_shortcut_without_accounting() {
    let mut h = harness(Config::default(), None);
    h.offer(" arrives");
    let trace_id = h.engine.diagnostic_traces[PresentationLane::Inline as usize].unwrap();
    h.drawn(" arrives", "completion");
    h.native.borrow_mut().outcome = Outcome::Rejected;
    assert!(h.invoke_hook(Action::Word));
    h.engine.tick();
    assert_eq!(h.native.borrow().finished, vec![false]);
    assert!(locked(&h.storage).stats.is_empty());
    assert_eq!(
        locked(&h.engine.diagnostics)
            .snapshot()
            .traces
            .iter()
            .find(|trace| trace.trace_id == trace_id)
            .unwrap()
            .outcome,
        Some(crate::diagnostics::Outcome::AuthorityDenied)
    );
    assert_eq!(
        h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
        "The update"
    );
}
#[test]
fn cancelled_deferred_edit_cannot_accept_a_replacement_trace() {
    let mut h = harness(Config::default(), None);
    h.offer(" arrives");
    let trace_id = h.engine.diagnostic_traces[PresentationLane::Inline as usize].unwrap();
    h.drawn(" arrives", "completion");
    h.native.borrow_mut().outcome = Outcome::Dispatched;
    assert!(h.invoke_hook(Action::All));
    h.engine.tick();
    assert!(h.engine.pending_edit.is_some());
    h.engine.clear(false, true);
    h.offer(" later");
    let replacement = h.engine.diagnostic_traces[PresentationLane::Inline as usize].unwrap();
    let controller = Controller::with_engine(h.engine).unwrap();
    let snapshot = controller.diagnostics();
    assert_eq!(
        snapshot
            .traces
            .iter()
            .find(|trace| trace.trace_id == trace_id)
            .unwrap()
            .outcome,
        Some(crate::diagnostics::Outcome::Cancelled)
    );
    assert_eq!(
        snapshot
            .traces
            .iter()
            .find(|trace| trace.trace_id == replacement)
            .unwrap()
            .outcome,
        None
    );
}
#[test]
fn revoked_clipboard_consent_and_superseded_preparation_cannot_submit() {
    let mut c = Config::default();
    c.clipboard_context = true;
    let mut h = harness(c, None);
    h.force();
    let p = h.preparation.borrow_mut().pending.take().unwrap();
    let mut updated = h.engine.config.clone();
    updated.clipboard_context = false;
    h.engine
        .begin_config_apply(
            SettingsDraft::from_configs(&h.engine.config, &updated).unwrap(),
            false,
            false,
        )
        .unwrap();
    h.preparation.borrow_mut().results.push(Prepared {
        token: p.token,
        epoch: p.epoch,
        options: GenerationOptions {
            context: "must never submit".into(),
            ..Default::default()
        },
        context_status: "ready".into(),
        context_diagnostic: ContextPreparationDiagnostic::default(),
        warning: String::new(),
        reference_expires: None,
    });
    h.engine.tick();
    assert!(h.worker.borrow().submitted.is_empty());
    assert_eq!(h.worker.borrow().released, 1);
}
#[test]
fn automatic_completion_handoff_retains_current_spelling_verdict() {
    use crate::spelling::{SpellBackend, SpellWorkScope};
    use std::sync::atomic::AtomicUsize;

    struct CountingDictionary(Arc<AtomicUsize>);
    impl SpellBackend for CountingDictionary {
        fn work_scope(&mut self) -> Result<Box<dyn SpellWorkScope>> {
            self.0.fetch_add(1, Ordering::AcqRel);
            Ok(Box::new(()))
        }
        fn languages(&mut self) -> Result<(Vec<String>, Vec<String>)> {
            Ok((vec!["en".into()], vec!["en".into()]))
        }
        fn identify(&mut self, _: &str) -> Result<BTreeMap<String, f64>> {
            Ok(BTreeMap::from([("en".into(), 1.0)]))
        }
        fn misspelled(&mut self, _: &str, _: &str) -> Result<Vec<(usize, usize)>> {
            Ok(Vec::new())
        }
        fn has_completions(&mut self, _: &str, _: &str) -> Result<bool> {
            Ok(true)
        }
        fn suggestions(
            &mut self,
            _: &str,
            _: usize,
            _: usize,
            _: &str,
        ) -> Result<(String, Vec<String>)> {
            Ok((String::new(), Vec::new()))
        }
        fn close(&mut self) -> Result<()> {
            Ok(())
        }
    }

    let mut config = Config::default();
    config.debounce_ms = 200;
    config.typo_suppression = true;
    config.typo_fixes = false;
    let assessments = Arc::new(AtomicUsize::new(0));
    let (ready, completed) = mpsc::channel();
    let spelling = Arc::new(SpellingService::new(
        Some(Box::new(CountingDictionary(assessments.clone()))),
        Some(Arc::new(move || {
            let _ = ready.send(());
        })),
    ));
    let mut h = harness(config, Some(spelling.clone()));
    h.engine.tick();
    assert!(
        h.engine.preparing.is_none(),
        "pending spelling blocks scheduling"
    );
    completed.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(assessments.load(Ordering::Acquire), 1);
    h.elapse(200);
    h.engine.tick();
    assert!(h.engine.preparing.is_some());
    let snapshot = h.native.borrow().snapshot.clone().unwrap();
    assert!(
        spelling.assess(&snapshot).is_some(),
        "unchanged handoff discarded the ready verdict and queued a duplicate assessment"
    );
    h.engine.tick();
    h.prepared();
    h.response("ready", "", false);
    h.response("result", " arrives", false);
    assert_eq!(h.engine.suggestion.text, " arrives");
    assert_eq!(assessments.load(Ordering::Acquire), 1);
    assert!(
        h.engine.claims.is_empty(),
        "offering is not a paint acknowledgement"
    );
    h.drawn(" arrives", "completion");
    assert_eq!(h.engine.claims.len(), 1);

    // Real input must still revoke the stream and its acceptance authority.
    h.native.borrow_mut().snapshot = Some(field("A different draft"));
    h.native.borrow_mut().revision += 1;
    let wake = h.native.borrow().wake.clone().unwrap();
    wake();
    h.engine.tick();
    assert!(h.engine.request.is_none());
    assert!(h.engine.suggestion.text.is_empty());
    assert!(h.engine.claims.is_empty());
}

#[test]
fn slow_capture_deadline_starts_after_completion_but_input_and_force_stay_fresh() {
    let mut config = Config::default();
    config.debounce_ms = 5000;
    config.typo_suppression = false;
    config.typo_fixes = false;
    let mut h = harness(config, None);
    h.native.borrow_mut().capture_time = Some((h.time.clone(), Duration::from_millis(80)));
    h.engine.capture_after = h.engine.now();
    let initial_captures = h.native.borrow().capture_count;
    h.engine.tick();
    let captured = h.native.borrow().capture_count;
    assert_eq!(captured, initial_captures + 1);
    assert_eq!(
        h.engine.capture_after,
        h.engine.now() + Duration::from_millis(50),
        "slow native capture left the next routine deadline already expired"
    );
    h.engine.tick();
    assert_eq!(h.native.borrow().capture_count, captured);
    h.elapse(49);
    h.engine.tick();
    assert_eq!(h.native.borrow().capture_count, captured);
    h.elapse(1);
    h.engine.tick();
    assert_eq!(h.native.borrow().capture_count, captured + 1);
    assert_eq!(
        h.engine.capture_after,
        h.engine.now() + Duration::from_millis(50)
    );

    // A real input callback still bypasses the routine deadline immediately.
    let epoch = h.engine.current_epoch();
    assert!(h.engine.now() < h.engine.capture_after);
    h.type_text("The latest typed draft", 0);
    assert_eq!(h.native.borrow().capture_count, captured + 2);
    assert!(h.engine.current_epoch() > epoch);
    let current = h.native.borrow().snapshot.clone().unwrap();
    assert!(h.engine.candidate.as_ref().unwrap().same_key(&current));
    assert_eq!(h.engine.candidate_revision, h.native.borrow().revision);
    assert!(h.engine.preparing.is_none());

    // Explicit actions must capture new native text even without a wake.
    let latest = field("A fresh explicit draft");
    h.native.borrow_mut().snapshot = Some(latest.clone());
    assert!(h.engine.now() < h.engine.capture_after);
    h.engine.command(Command::Action(Action::Force));
    assert!(h.native.borrow().capture_count > captured + 2);
    let preparation = h.engine.preparing.as_ref().unwrap();
    assert!(preparation.lease.snapshot.same_key(&latest));
    assert_eq!(preparation.lease.revision, h.native.borrow().revision);
    assert!(h.worker.borrow().proceeds.is_empty());
}

#[test]
fn typing_cadence_cancels_obsolete_work_and_paints_only_latest_draft() {
    let mut config = Config::default();
    config.debounce_ms = 150;
    config.typo_suppression = false;
    config.typo_fixes = false;
    let mut h = harness(config, None);
    h.engine.tick();
    for text in ["The update i", "The update is", "The update is "] {
        h.elapse(80);
        h.type_text(text, 20);
        assert!(h.engine.preparing.is_none());
        assert!(h.worker.borrow().submitted.is_empty());
    }
    h.elapse(129);
    h.engine.tick();
    assert!(h.engine.preparing.is_none());
    h.elapse(1);
    h.engine.tick();
    assert!(h.engine.preparing.is_some());
    h.elapse(10);
    h.engine.tick();
    h.prepared();
    h.elapse(10);
    h.response("ready", "", false);
    assert_eq!(h.worker.borrow().proceeds, [1]);
    let cancelled = h.worker.borrow().cancelled;

    // Type again before the first token, then deliver every obsolete event.
    h.elapse(80);
    h.type_text("The update is now", 20);
    let last_key = h.native.borrow().input_at.unwrap();
    assert_eq!(h.engine.candidate_since, last_key);
    assert_eq!(h.worker.borrow().cancelled - cancelled, 1);
    assert!(h.engine.request.is_none());
    for kind in ["ready", "result", "done"] {
        h.worker.borrow_mut().events.push(WorkerEvent {
            id: 1,
            kind: kind.into(),
            text: " obsolete draft".into(),
            final_: true,
            model_loaded: true,
            message: String::new(),
            metrics: None,
        });
    }
    h.engine.tick();
    assert_eq!(h.worker.borrow().proceeds, [1]);
    assert!(h.engine.suggestion.text.is_empty());
    assert!(h.engine.claims.is_empty());
    assert_eq!(h.engine.candidate_since, last_key);

    h.elapse(129);
    h.engine.tick();
    assert!(h.engine.preparing.is_none());
    h.elapse(1);
    h.engine.tick();
    assert!(h.engine.preparing.is_some());
    let scheduled = h.engine.now();
    h.elapse(10);
    h.engine.tick();
    h.prepared();
    let submitted = h.engine.now();
    assert_eq!(h.worker.borrow().submitted.len(), 2);
    assert_eq!(h.worker.borrow().submitted[1].1, "The update is now");
    h.elapse(10);
    h.response("ready", "", false);
    let proceeded = h.engine.now();
    assert_eq!(h.worker.borrow().proceeds, [1, 2]);
    h.elapse(300);
    h.response("result", " ready for review", false);
    let offered = h.engine.now();
    assert_eq!(h.engine.suggestion.text, " ready for review");
    assert_eq!(
        h.engine.suggestion.snapshot.as_ref().unwrap().text.as_ref(),
        "The update is now"
    );
    assert!(h.engine.claims.is_empty());
    h.elapse(16);
    h.drawn(" ready for review", "completion");
    let painted = h.engine.now();
    assert_eq!(h.engine.claims.len(), 1);
    let elapsed = |at: Instant| at.duration_since(last_key).as_millis() as u64;
    assert_eq!(
        [scheduled, submitted, proceeded, offered, painted].map(elapsed),
        [150, 160, 170, 470, 486]
    );
    println!(
        "{}",
        json!({
            "scenario":"typing_cadence_latest_only",
            "clock":"synthetic",
            "capture_delay_ms":20,
            "debounce_ms":150,
            "injected_generation_ms":300,
            "last_key_to_schedule_ms":elapsed(scheduled),
            "last_key_to_submit_ms":elapsed(submitted),
            "last_key_to_proceed_ms":elapsed(proceeded),
            "last_key_to_offer_ms":elapsed(offered),
            "last_key_to_paint_ack_ms":elapsed(painted),
            "submitted_requests":h.worker.borrow().submitted.len(),
            "typing_cancel_calls":1,
            "obsolete_events_discarded":3,
            "captures":h.native.borrow().capture_count
        })
    );
}

#[test]
fn transient_inline_geometry_rejection_does_not_latch_the_unchanged_draft() {
    for stage in 0..3 {
        let mut config = Config::default();
        config.debounce_ms = 200;
        config.typo_suppression = false;
        config.typo_fixes = false;
        let mut h = harness(config, None);
        h.force();
        if stage >= 1 {
            h.prepared();
        }
        if stage == 2 {
            h.response("ready", "", false);
        }
        let original = h.native.borrow().snapshot.clone().unwrap();
        {
            let mut native = h.native.borrow_mut();
            let snapshot = native.snapshot.as_mut().unwrap();
            snapshot.native_inline = false;
            snapshot.native_anchor.clear();
            snapshot.inline_render = None;
        }
        match stage {
            0 => h.prepared(),
            1 => h.response("ready", "", false),
            _ => h.response("result", " obsolete proposal", true),
        }
        assert!(h.engine.preparing.is_none());
        assert!(h.engine.request.is_none());
        assert!(h.engine.attempted.is_none());
        assert!(h.engine.suggestion.text.is_empty());
        assert!(h.engine.claims.is_empty());
        h.native.borrow_mut().snapshot = Some(original);
        h.observe();
        h.elapse(201);
        h.engine.tick();
        h.engine.tick();
        h.prepared();
        h.response("ready", "", false);
        h.response("result", " arrives", true);
        assert_eq!(h.engine.suggestion.text, " arrives");
        assert!(h.engine.claims.is_empty());
        h.drawn(" arrives", "completion");
        assert!(h.invoke_hook(Action::All));
    }
}

#[test]
fn whatsapp_whitespace_draft_renews_when_verified_row_geometry_returns_without_typing() {
    for whitespace in ["\t", "    "] {
        let config = Config {
            debounce_ms: 150,
            trailing_space: true,
            typo_suppression: false,
            typo_fixes: true,
            screen_context: false,
            screenshot_context: false,
            clipboard_context: false,
            ..Config::default()
        };
        let spelling = Arc::new(Mutex::new(SpellState::default()));
        let mut h = harness(config, Some(Arc::new(Dictionary(spelling))));
        let before = whatsapp_field("The update");
        let verified_render = before.inline_render.clone().unwrap();
        h.native.borrow_mut().snapshot = Some(before.clone());
        h.offer(" arrives");
        let original_offer = h
            .engine
            .drain_events()
            .into_iter()
            .find(|event| event["type"] == "suggestion" && event["mode"] == "completion")
            .unwrap();
        h.acknowledge_offer(&original_offer);
        assert!(h.invoke_hook(Action::Word));
        h.engine.tick();
        assert_eq!(h.native.borrow().edits, [" arrives "]);
        h.elapse(2000);
        h.engine.tick();
        // Authored navigation releases WhatsApp's field-session reservation;
        // expiry alone no longer turns a subsequent Tab into host input.
        let wake = h.native.borrow().wake.clone().unwrap();
        {
            let mut native = h.native.borrow_mut();
            native.revision += 1;
            native.input_at = Some(h.engine.now());
        }
        wake();
        h.engine.tick();
        assert!(
            !h.invoke_hook(Action::Word),
            "Tab passes through after authored input releases the reservation"
        );

        let prefix = format!("The update arrives {whitespace}");
        {
            let mut native = h.native.borrow_mut();
            let snapshot = native.snapshot.as_mut().unwrap();
            snapshot.text = prefix.clone().into();
            snapshot.caret = prefix.chars().count();
            snapshot.inline_render = None;
            native.revision += 1;
            native.notification_revision += 1;
            native.input_at = Some(h.engine.now());
        }
        wake();
        h.engine.tick();
        let revision = h.native.borrow().revision;
        let unverified = h.native.borrow().snapshot.clone().unwrap();
        assert!(!unverified.inline_safe());
        assert!(unverified.eligible(1));
        h.elapse(150);
        h.engine.tick();
        assert!(h.preparation.borrow().pending.is_none());
        assert_eq!(h.worker.borrow().submitted.len(), 1);
        assert!(!h.invoke_hook(Action::Word));

        // Nonempty render metadata alone is not proof: invalid row geometry
        // must remain silent even after the original debounce has elapsed.
        let mut invalid_render = verified_render.clone();
        invalid_render.clip_rect[2] = 0.;
        {
            let mut native = h.native.borrow_mut();
            native.snapshot.as_mut().unwrap().inline_render = Some(invalid_render);
            native.notification_revision += 1;
        }
        wake();
        h.elapse(50);
        h.engine.tick();
        assert!(h.preparation.borrow().pending.is_none());
        assert_eq!(h.worker.borrow().submitted.len(), 1);
        assert!(!h.invoke_hook(Action::Word));
        assert_eq!(h.native.borrow().edits, [" arrives "]);

        // Only native row evidence recovers. No authored key, text, caret,
        // capability, PID, field, or window identity changes here.
        {
            let mut native = h.native.borrow_mut();
            native.snapshot.as_mut().unwrap().inline_render = Some(verified_render);
            native.notification_revision += 1;
        }
        wake();
        h.engine.tick();
        let recovered = h.native.borrow().snapshot.clone().unwrap();
        assert!(recovered.same_key(&unverified));
        assert!(recovered.same_authority(&unverified));
        assert!(recovered.inline_safe());
        assert!(!recovered.can_replace);
        assert!(recovered.can_replace_emoji);
        assert_eq!(h.native.borrow().revision, revision);
        // Same-draft evidence recovery uses the already elapsed debounce;
        // it must not require another key or an explicit Force action.
        h.engine.tick();
        h.prepared();
        assert_eq!(h.worker.borrow().submitted.len(), 2);
        assert_eq!(h.worker.borrow().submitted[1].1, prefix);
        h.response("ready", "", false);
        h.response("result", "tomorrow", true);
        let recovered_offer = h
            .engine
            .drain_events()
            .into_iter()
            .find(|event| event["type"] == "suggestion" && event["mode"] == "completion")
            .expect("verified same-draft geometry permits automatic completion");
        assert_eq!(recovered_offer["text"], "tomorrow");
        h.acknowledge_offer(&original_offer);
        assert!(
            !h.invoke_hook(Action::Word),
            "old paint cannot authorize recovery"
        );
        h.acknowledge_offer(&recovered_offer);
        assert!(h.invoke_hook(Action::Word));
        h.engine.tick();
        let native = h.native.borrow();
        assert_eq!(
            native.snapshot.as_ref().unwrap().text.as_ref(),
            format!("{prefix}tomorrow ")
        );
        assert_eq!(native.revision, revision);
        assert_eq!(native.finished, [true, true]);
        assert_eq!(native.edits, [" arrives ", "tomorrow "]);
    }
}

#[test]
fn emoji_choice_zero_requires_visible_ack_and_preserves_exact_trigger_range() {
    for trigger in [":sorriso", "<3"] {
        for can_replace in [false, true] {
            let mut config = Config::default();
            config.emoji_enabled = true;
            config.emoticons_enabled = true;
            config.typo_suppression = false;
            config.typo_fixes = false;
            let mut h = harness(config, None);
            let mut snapshot = field(&format!("Olá  {trigger}"));
            snapshot.can_replace = can_replace;
            h.native.borrow_mut().snapshot = Some(snapshot);
            h.observe();
            assert!(!h.invoke_hook(Action::Choice(0)));
            assert!(h.native.borrow().edits.is_empty());
            if !can_replace {
                assert!(h.engine.choices.is_none());
                assert!(
                    h.engine
                        .preparing
                        .as_ref()
                        .is_none_or(|p| p.mode != "emoji")
                );
                h.engine.command(Command::Action(Action::Choice(0)));
                h.engine.tick();
                assert!(h.native.borrow().edits.is_empty());
                assert!(h.worker.borrow().submitted.is_empty());
                continue;
            }
            let values = h.engine.choices.as_ref().unwrap().values.clone();
            h.drawn(&values.join("\n"), "emoji");
            assert!(h.invoke_hook(Action::Choice(0)));
            h.engine.tick();
            assert_eq!(
                h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
                format!("Olá  {}", values[0])
            );
            assert_eq!(h.native.borrow().edits, vec![values[0].clone()]);
            assert!(h.worker.borrow().submitted.is_empty());
        }
    }
}

#[test]
fn same_draft_native_notification_restarts_only_revoked_inflight_work() {
    for submitted in [false, true] {
        let mut config = Config::default();
        config.debounce_ms = 200;
        config.typo_suppression = false;
        config.typo_fixes = false;
        let mut h = harness(config, None);
        h.force();
        if submitted {
            h.prepared();
        }
        let retired_id = h.engine.request.as_ref().map(|request| request.id);
        let revision = h.native.borrow().revision;
        let cancelled = h.worker.borrow().cancelled;
        // AX value/selection notifications also invalidate the epoch, but
        // need not change either user input revision or the captured draft.
        let wake = h.native.borrow().wake.clone().unwrap();
        wake();
        h.observe();
        assert_eq!(h.native.borrow().revision, revision);
        assert!(h.worker.borrow().cancelled > cancelled);
        assert!(h.engine.preparing.is_none());
        assert!(h.engine.request.is_none());
        assert!(h.engine.attempted.is_none());
        if let Some(id) = retired_id {
            h.worker.borrow_mut().events.push(WorkerEvent {
                id,
                kind: "result".into(),
                text: " obsolete proposal".into(),
                final_: true,
                model_loaded: true,
                message: String::new(),
                metrics: None,
            });
            h.engine.tick();
            assert!(h.engine.suggestion.text.is_empty());
        }
        h.elapse(201);
        h.engine.tick();
        h.engine.tick();
        assert!(h.preparation.borrow().pending.is_some());
        h.prepared();
        h.response("ready", "", false);
        h.response("result", " arrives", true);
        assert_eq!(h.engine.suggestion.text, " arrives");
        assert!(h.engine.claims.is_empty());
        h.drawn(" arrives", "completion");
        assert!(h.invoke_hook(Action::All));
    }
}

#[test]
fn completed_completion_repaints_after_native_notification_and_accepts_fresh_ack() {
    let mut config = Config::default();
    config.debounce_ms = 5000;
    config.typo_suppression = false;
    config.typo_fixes = false;
    let mut h = harness(config, None);
    h.offer(" ready for review");
    let original = h
        .engine
        .drain_events()
        .into_iter()
        .rev()
        .find(|event| event["type"] == "suggestion" && event["mode"] == "completion")
        .unwrap();
    h.acknowledge_offer(&original);
    assert_eq!(h.engine.claims.len(), 1);
    assert!(h.engine.request.is_none());
    h.elapse(1000);
    h.engine.tick();
    assert_eq!(
        h.engine.claims.len(),
        1,
        "idle time alone must not expire a claim"
    );
    h.engine.drain_events();
    let user_revision = h.native.borrow().revision;
    h.native.borrow_mut().notification_revision += 1;
    let wake = h.native.borrow().wake.clone().unwrap();
    wake();
    assert!(
        !h.invoke_hook(Action::All),
        "notification immediately revokes old authority"
    );
    h.engine.tick();
    assert_eq!(h.native.borrow().revision, user_revision);
    assert!(h.engine.claims.is_empty());
    let refreshed = h
        .engine
        .drain_events()
        .into_iter()
        .find(|event| event["type"] == "suggestion" && event["mode"] == "completion")
        .expect("fresh unchanged capture must request another presentation acknowledgement");
    assert_eq!(refreshed["text"], original["text"]);
    assert!(
        !h.invoke_hook(Action::All),
        "capture alone is not a paint acknowledgement"
    );
    h.acknowledge_offer(&original);
    assert!(
        h.engine.claims.is_empty(),
        "old queued acknowledgement must not authorize a newer same-text presentation"
    );
    assert!(!h.invoke_hook(Action::All));
    h.acknowledge_offer(&refreshed);
    assert_eq!(h.engine.claims.len(), 1);
    h.engine.tick();
    assert_eq!(
        h.engine.claims.len(),
        1,
        "leftover pending notification must not disarm the fresh paint acknowledgement"
    );
    assert_eq!(h.worker.borrow().submitted.len(), 1);
    assert!(h.invoke_hook(Action::All));
    h.engine.tick();
    assert_eq!(h.native.borrow().edits, [" ready for review"]);
    assert_eq!(
        h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
        "The update ready for review"
    );
    assert!(h.engine.pending_edit.is_none());
}

#[test]
fn completed_completion_stale_ack_cannot_restore_revoked_input_focus_policy_or_epoch() {
    for change in [
        "typing",
        "same_text_input",
        "focus",
        "policy",
        "epoch",
        "pending",
    ] {
        let mut config = Config::default();
        config.debounce_ms = 5000;
        config.typo_suppression = false;
        config.typo_fixes = false;
        let mut h = harness(config, None);
        h.offer(" ready for review");
        let original = h
            .engine
            .drain_events()
            .into_iter()
            .rev()
            .find(|event| event["type"] == "suggestion" && event["mode"] == "completion")
            .unwrap();
        h.acknowledge_offer(&original);
        assert_eq!(h.engine.claims.len(), 1);
        match change {
            "typing" | "same_text_input" | "focus" => {
                {
                    let mut native = h.native.borrow_mut();
                    native.revision += 1;
                    if change == "typing" {
                        native.snapshot = Some(field("The update changed"));
                    } else if change == "focus" {
                        native.snapshot.as_mut().unwrap().window_id = "other-window".into();
                    }
                }
                let wake = h.native.borrow().wake.clone().unwrap();
                wake();
                h.engine.tick();
                if change == "same_text_input" {
                    // A later harmless notification cannot rehabilitate an
                    // offer that was already revoked by real user input.
                    h.native.borrow_mut().notification_revision += 1;
                    wake();
                    h.engine.tick();
                }
            }
            "policy" => {
                h.engine.command(Command::Pause { minutes: 1 });
                h.engine.tick();
            }
            "epoch" => {
                h.engine.bump_epoch();
                h.engine.tick();
            }
            "pending" => {
                h.native.borrow_mut().notification_revision += 1;
                let wake = h.native.borrow().wake.clone().unwrap();
                wake();
                // The old queued paint acknowledgement arrives before a
                // native capture has observed this notification.
            }
            _ => unreachable!(),
        }
        let before = h.native.borrow().snapshot.clone().unwrap();
        h.acknowledge_offer(&original);
        assert!(
            h.engine.claims.is_empty(),
            "old paint acknowledgement restored authority after {change}"
        );
        assert!(!h.invoke_hook(Action::All));
        assert!(h.native.borrow().edits.is_empty());
        assert!(
            h.native
                .borrow()
                .snapshot
                .as_ref()
                .unwrap()
                .same_key(&before)
        );
        assert_eq!(h.worker.borrow().submitted.len(), 1);
        if change != "pending" {
            assert!(
                h.engine
                    .drain_events()
                    .iter()
                    .all(|event| event["type"] != "suggestion" || event["mode"] != "completion"),
                "genuine revocation must not republish the stale completion after {change}"
            );
        }
    }
}

#[test]
fn same_text_after_real_input_revokes_acceptance_but_passthrough_dismissal_keeps_actual_emoji_mode()
 {
    let mut c = Config::default();
    c.escape_behavior = "passthrough".into();
    let mut h = harness(c, None);
    h.native.borrow_mut().snapshot = Some(field("Hi :smile"));
    h.observe();
    let event = h
        .engine
        .drain_events()
        .into_iter()
        .find(|e| e["type"] == "suggestion")
        .unwrap();
    assert_eq!(event["mode"], "emoji");
    let rows = event["choices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    h.drawn(&rows, "emoji");
    assert!(!h.invoke_hook(Action::Dismiss));
    h.native.borrow_mut().revision += 1;
    let wake = h.native.borrow().wake.clone().unwrap();
    wake();
    h.engine.tick();
    h.observe();
    assert!(
        !h.engine
            .drain_events()
            .iter()
            .any(|e| e["type"] == "suggestion" && e["mode"] == "emoji")
    );
}
fn offer_filtered_alternatives(h: &mut Harness) {
    h.observe();
    h.engine.command(Command::Action(Action::Alternatives));
    h.engine.tick();
    h.prepared();
    h.response("ready", "", false);
    h.response(
        "result",
        "[\" short\",\" a long candidate excluded by available geometry\",\"  café  café\"]",
        true,
    );
}

#[test]
fn rendered_choices_accept_dense_ordinals_and_reject_entire_invalid_acknowledgments() {
    for keyboard in [false, true] {
        let mut config = Config::default();
        config.alternatives_enabled = true;
        let mut h = harness(config, None);
        offer_filtered_alternatives(&mut h);
        h.drawn(" short\n  café  café", "alternatives");
        assert!(!h.invoke_hook(Action::Word));
        assert!(!h.invoke_hook(Action::Choice(2)));
        if keyboard {
            assert!(h.invoke_hook(Action::Choice(1)));
        } else {
            h.engine.command(Command::Action(Action::Choice(1)));
        }
        h.engine.tick();
        assert_eq!(h.native.borrow().edits, ["  café  café"]);
        assert_eq!(
            h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
            "The update  café  café"
        );
    }
    for shown in [
        "",
        " short\nforged",
        "  café  café\n short",
        " short\n short",
        " short\n  café  café\nextra",
        " short\n  café  café",
    ] {
        let mut config = Config::default();
        config.alternatives_enabled = true;
        let mut h = harness(config, None);
        offer_filtered_alternatives(&mut h);
        h.drawn(" short", "alternatives");
        h.drawn(shown, "alternatives");
        assert!(!h.invoke_hook(Action::Choice(0)), "{shown}");
        h.engine.command(Command::Action(Action::Choice(0)));
        h.engine.tick();
        assert!(h.native.borrow().edits.is_empty(), "{shown}");
    }
}

#[test]
fn current_invalid_receipts_revoke_only_their_own_presentation_lane() {
    for mode in ["completion", "alternatives"] {
        for visible in ["", "unpublished row"] {
            let mut config = Config::default();
            config.alternatives_enabled = true;
            config.typo_suppression = false;
            config.typo_fixes = false;
            let mut h = harness(config, None);
            h.offer(" arrives tomorrow");
            h.engine.command(Command::Action(Action::Alternatives));
            h.engine.tick();
            h.prepared();
            h.response("ready", "", false);
            h.response("result", "[\" is ready\",\" arrives tonight\"]", true);
            h.drawn(" arrives tomorrow", "completion");
            h.drawn(" is ready\n arrives tonight", "alternatives");
            h.drawn(visible, mode);
            let (revoked, independent, expected) = if mode == "completion" {
                (Action::All, Action::Choice(1), " arrives tonight")
            } else {
                (Action::Choice(1), Action::All, " arrives tomorrow")
            };
            assert!(
                !h.invoke_hook(revoked),
                "{mode}: current invalid receipt {visible:?} retained acceptance"
            );
            assert!(
                h.invoke_hook(independent),
                "{mode}: current invalid receipt {visible:?} revoked another lane"
            );
            h.engine.tick();
            assert_eq!(h.native.borrow().edits, [expected]);
        }
    }
}

#[test]
fn filtered_choice_native_receipts_preserve_mapping_and_reject_expired_or_forged_rows() {
    for case in [
        "valid",
        "expired",
        "revision",
        "forged",
        "reordered",
        "extra",
    ] {
        let mut config = Config::default();
        config.alternatives_enabled = true;
        let mut h = harness(config, None);
        offer_filtered_alternatives(&mut h);
        let before = h.native.borrow().snapshot.clone().unwrap();
        let values = h.engine.choices.as_ref().unwrap().values.clone();
        {
            let mut n = h.native.borrow_mut();
            n.native_available = true;
            n.native_clock = Some(h.time.clone());
            n.native_choice_limit = 9;
            n.native_choice_rows = Some(match case {
                "forged" => vec![" short".into(), "forged".into()],
                "reordered" => vec![values[2].clone(), values[0].clone()],
                "extra" => vec![values[0].clone(), values[2].clone(), "extra".into()],
                _ => vec![values[0].clone(), values[2].clone()],
            });
        }
        let accepted = h
            .engine
            .present_choices(
                &before.key(),
                &before.authority(),
                h.engine.candidate_revision,
                &before.native_anchor,
                "alternatives",
                &values,
            )
            .unwrap();
        assert_eq!(accepted, matches!(case, "valid" | "expired" | "revision"));
        match case {
            "expired" => h.elapse(2001),
            "revision" => h.native.borrow_mut().revision += 1,
            _ => {}
        }
        h.engine.command(Command::Action(Action::Choice(1)));
        h.engine.tick();
        if case == "valid" {
            assert_eq!(h.native.borrow().edits, ["  café  café"]);
        } else {
            assert!(h.native.borrow().edits.is_empty(), "{case}");
        }
    }
}

#[test]
fn filtered_target_owned_choice_is_accounted_once_and_never_reinserted() {
    let mut config = Config::default();
    config.alternatives_enabled = true;
    config.statistics_enabled = true;
    let mut h = harness(config, None);
    offer_filtered_alternatives(&mut h);
    let before = h.native.borrow().snapshot.clone().unwrap();
    {
        let mut n = h.native.borrow_mut();
        n.client_owned = true;
        n.native_available = true;
        n.native_clock = Some(h.time.clone());
        n.native_choice_limit = 9;
        n.native_choice_rows = Some(vec![" short".into(), "  café  café".into()]);
    }
    assert_eq!(
        h.engine.present_client(
            &before.key(),
            &before.authority(),
            h.engine.candidate_revision,
            "alternatives",
        ),
        Some(true)
    );
    assert!(!h.invoke_hook(Action::Choice(1)));
    let after = field("The update  café  café");
    let receipt = h.native.borrow().native_choices.clone().unwrap();
    for _ in 0..2 {
        h.native
            .borrow_mut()
            .host_events
            .push(platform::NativeHostEvent::Applied(
                platform::NativeHostEdit {
                    presentation: platform::NativeHostPresentation::Choices(receipt.clone()),
                    before: before.clone(),
                    after: after.clone(),
                    start: before.caret,
                    length: 0,
                    text: "  café  café".into(),
                    action: Action::Choice(1),
                    mode: "alternatives".into(),
                    accepted_at: *h.time.borrow(),
                },
            ));
    }
    h.native.borrow_mut().snapshot = Some(after);
    h.engine.tick();
    assert_eq!(locked(&h.storage).stats, [("  café  café".into(), true)]);
    assert_eq!(h.engine.native_client.confirmed, 1);
    assert!(h.native.borrow().edits.is_empty());
}

#[test]
fn filtered_alternatives_leave_tab_with_ordinary_ghost_and_revoke_on_new_input() {
    for stale in [false, true] {
        let mut config = Config::default();
        config.alternatives_enabled = true;
        let mut h = harness(config, None);
        h.offer(" arrives tomorrow");
        h.engine.command(Command::Action(Action::Alternatives));
        h.engine.tick();
        h.prepared();
        h.response("ready", "", false);
        h.response("result", "[\" short\",\" hidden middle\",\" later\"]", true);
        h.drawn(" arrives tomorrow", "completion");
        h.drawn(" short\n later", "alternatives");
        if stale {
            let before = h.native.borrow().snapshot.clone().unwrap();
            let revision = h.engine.completion_offer.unwrap().serial;
            h.native.borrow_mut().revision += 1;
            h.observe();
            h.engine.command(Command::PresentationResult {
                key: before.key(),
                authority: before.authority(),
                revision,
                visible_text: " short\n later".into(),
                mode: "alternatives".into(),
            });
            h.engine.command(Command::Action(Action::Choice(1)));
            h.engine.tick();
            assert!(h.native.borrow().edits.is_empty());
        } else {
            assert!(h.invoke_hook(Action::Word));
            h.engine.tick();
            assert_eq!(h.native.borrow().edits, [" arrives "]);
            assert_eq!(h.engine.suggestion.text, "tomorrow");
        }
    }
}

#[test]
fn selection_synonyms_replace_only_selected_range_and_alternatives_do_not_steal_tab() {
    let mut c = Config::default();
    c.prompt_style = "writing".into();
    c.alternatives_enabled = true;
    let mut h = harness(c, None);
    let mut selected = field("A useful update");
    selected.caret = 2;
    selected.selection_length = 6;
    h.native.borrow_mut().snapshot = Some(selected);
    h.engine.command(Command::Action(Action::Synonyms));
    h.engine.tick();
    h.prepared();
    h.response("ready", "", false);
    h.response("result", "[\"helpful\",\"practical\",\"valuable\"]", true);
    h.drawn("helpful\npractical", "synonyms");
    h.engine.command(Command::Action(Action::Choice(0)));
    h.engine.tick();
    assert_eq!(
        h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
        "A helpful update"
    );
    h.native.borrow_mut().snapshot = Some(field("The update"));
    h.observe();
    h.engine.command(Command::Action(Action::Alternatives));
    h.engine.tick();
    h.prepared();
    h.response("ready", "", false);
    h.response(
        "result",
        "[\" arrives\",\" is ready\",\" will ship\"]",
        true,
    );
    h.drawn(" arrives\n is ready", "alternatives");
    assert!(!h.invoke_hook(Action::Word));
    h.engine.command(Command::Action(Action::Choice(1)));
    h.engine.tick();
    assert_eq!(
        h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
        "The update is ready"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn writing_review_uses_the_active_line_and_applies_one_current_click() {
    let mut h = harness(
        Config {
            writing_review: true,
            min_chars: 1000,
            ..Config::default()
        },
        None,
    );
    let text = "Private preceding paragraph.\n👩‍💻 The dogs barks at this point in time.";
    h.type_text(text, 0);
    h.elapse(900);
    h.engine.tick();
    let (_, prefix, suffix, options) = h.worker.borrow().submitted[0].clone();
    assert!(options.writing_review && prefix.is_empty() && suffix.is_empty());
    assert!(
        options.utility.contains("The dogs barks")
            && !options.utility.contains("Private preceding")
    );
    h.response("ready", "", false);
    assert_eq!(h.worker.borrow().proceeds, [1]);
    let response = r#"[["grammar","barks","bark"],["style","at this point in time","now"]]"#;
    h.response("result", response, false);
    assert!(
        !h.engine
            .drain_events()
            .iter()
            .any(|e| e["type"] == "writing_review")
    );
    h.response("result", response, true);
    let publication = h
        .engine
        .drain_events()
        .into_iter()
        .find(|e| e["type"] == "writing_review")
        .unwrap();
    assert_eq!(publication["marks"][0]["edit"]["kind"], "grammar");
    assert_eq!(publication["marks"][1]["edit"]["kind"], "style");
    assert!(h.native.borrow().edits.is_empty());
    let id = publication["id"].as_u64().unwrap();
    h.engine
        .command(Command::ApplyWritingReview { id, index: 0 });
    h.engine
        .command(Command::ApplyWritingReview { id, index: 1 });
    assert_eq!(h.native.borrow().edits, ["bark"]);
    assert_eq!(
        h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
        "Private preceding paragraph.\n👩‍💻 The dogs bark at this point in time."
    );
}

#[cfg(target_os = "macos")]
#[test]
fn writing_review_disables_and_refuses_stale_or_unsupported_targets() {
    for scenario in ["disabled", "stale", "no replacement", "wrong readback"] {
        let mut h = harness(
            Config {
                writing_review: true,
                min_chars: 1000,
                ..Config::default()
            },
            None,
        );
        let text = "The dogs barks at night.";
        h.type_text(text, 0);
        if scenario == "no replacement" {
            let mut native = h.native.borrow_mut();
            let field = native.snapshot.as_mut().unwrap();
            field.can_replace = false;
            field.can_replace_emoji = true;
        }
        h.elapse(900);
        h.engine.tick();
        if scenario == "no replacement" {
            assert!(h.worker.borrow().submitted.is_empty());
            continue;
        }
        h.response("ready", "", false);
        h.response("result", r#"[["grammar","barks","bark"]]"#, true);
        let publication = h
            .engine
            .drain_events()
            .into_iter()
            .find(|e| e["type"] == "writing_review")
            .unwrap();
        let id = publication["id"].as_u64().unwrap();
        if scenario == "disabled" {
            let mut config = h.engine.config.clone();
            config.writing_review = false;
            h.engine.apply_config(config, false).unwrap();
            assert!(
                h.engine
                    .drain_events()
                    .iter()
                    .any(|e| e["type"] == "writing_review_clear")
            );
        } else if scenario == "stale" {
            h.native.borrow_mut().revision += 1;
        } else {
            h.native.borrow_mut().outcome = Outcome::WrongReadback;
        }
        h.engine
            .command(Command::ApplyWritingReview { id, index: 0 });
        h.engine
            .command(Command::ApplyWritingReview { id, index: 0 });
        assert_eq!(
            h.native.borrow().edits.len(),
            usize::from(scenario == "wrong readback")
        );
        assert_eq!(
            h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
            text
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn whatsapp_writing_review_applies_a_draft_range_once_and_waits_for_exact_readback() {
    let mut h = harness(
        Config {
            writing_review: true,
            min_chars: 1000,
            statistics_enabled: true,
            ..Config::default()
        },
        None,
    );
    let text = "👩‍💻 The dogs barks at night.";
    let before = whatsapp_field(text);
    h.native.borrow_mut().snapshot = Some(before.clone());
    h.engine.tick();
    h.elapse(900);
    h.engine.tick();
    h.response("ready", "", false);
    h.response("result", r#"[["grammar","barks","bark"]]"#, true);
    let publication = h
        .engine
        .drain_events()
        .into_iter()
        .find(|e| e["type"] == "writing_review")
        .unwrap();
    let id = publication["id"].as_u64().unwrap();
    let start = publication["marks"][0]["edit"]["start"].as_u64().unwrap() as usize;
    h.native.borrow_mut().outcome = Outcome::Dispatched;
    h.engine
        .command(Command::ApplyWritingReview { id, index: 0 });
    h.engine
        .command(Command::ApplyWritingReview { id, index: 0 });
    assert!(h.engine.pending_edit.is_some());
    assert!(locked(&h.storage).stats.is_empty());
    let mut selected = before.clone();
    selected.caret = start;
    selected.selection_length = 5;
    h.native.borrow_mut().snapshot = Some(selected);
    h.observe();
    assert!(h.engine.pending_edit.is_some());
    h.native.borrow_mut().snapshot = edit_snapshot(&before, start, 5, "bark");
    h.observe();
    assert!(h.engine.pending_edit.is_none());
    assert_eq!(h.native.borrow().edits, ["bark"]);
    assert_eq!(locked(&h.storage).stats, [("bark".into(), false)]);
    assert_eq!(
        h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
        "👩‍💻 The dogs bark at night."
    );
}

#[cfg(target_os = "macos")]
#[test]
fn writing_review_dismiss_removes_mark_without_retriggering() {
    let mut h = harness(
        Config {
            writing_review: true,
            min_chars: 1000,
            ..Config::default()
        },
        None,
    );
    h.type_text("The dogs barks at this point in time.", 0);
    h.elapse(900);
    h.engine.tick();
    h.response("ready", "", false);
    h.response(
        "result",
        r#"[["grammar","barks","bark"],["style","at this point in time","now"]]"#,
        true,
    );
    let pub1 = h
        .engine
        .drain_events()
        .into_iter()
        .find(|e| e["type"] == "writing_review")
        .unwrap();
    let id1 = pub1["id"].as_u64().unwrap();
    assert_eq!(pub1["marks"].as_array().unwrap().len(), 2);
    // Dismissing mark 0 re-emits only mark 1 with a fresh id.
    h.engine
        .command(Command::DismissWritingReview { id: id1, index: 0 });
    let pub2 = h
        .engine
        .drain_events()
        .into_iter()
        .find(|e| e["type"] == "writing_review")
        .unwrap();
    let id2 = pub2["id"].as_u64().unwrap();
    assert_ne!(id1, id2);
    assert_eq!(pub2["marks"].as_array().unwrap().len(), 1);
    assert_eq!(pub2["marks"][0]["edit"]["kind"], "style");
    // Dismissing the remaining mark clears the review and stays latched.
    h.engine
        .command(Command::DismissWritingReview { id: id2, index: 0 });
    assert!(
        h.engine
            .drain_events()
            .iter()
            .any(|e| e["type"] == "writing_review_clear")
    );
    h.elapse(1200);
    h.engine.tick();
    assert_eq!(h.worker.borrow().submitted.len(), 1);
}

#[cfg(target_os = "macos")]
#[test]
fn writing_review_schedules_for_loopback_ollama_and_openai_backends() {
    for backend in ["ollama", "openai"] {
        let mut h = harness(
            Config {
                backend: backend.into(),
                endpoint: "http://127.0.0.1:11434".into(),
                model: "gemma4:e2b".into(),
                writing_review: true,
                min_chars: 1000,
                ..Config::default()
            },
            None,
        );
        h.type_text("The dogs barks loudly.", 0);
        h.elapse(900);
        h.engine.tick();
        assert_eq!(
            h.worker.borrow().submitted.len(),
            1,
            "{backend} should submit writing review"
        );
        {
            let worker = h.worker.borrow();
            let (submitted_config, prefix, suffix, options) = &worker.submitted[0];
            assert_eq!(submitted_config.backend, backend);
            assert!(
                options.grammar_check
                    && options.writing_review
                    && prefix.is_empty()
                    && suffix.is_empty()
            );
        }
        h.response("ready", "", false);
        h.response("result", r#"[["grammar","barks","bark"]]"#, true);
        let publication = h
            .engine
            .drain_events()
            .into_iter()
            .find(|e| e["type"] == "writing_review")
            .unwrap();
        assert_eq!(publication["marks"][0]["edit"]["original"], "barks");
        assert_eq!(publication["marks"][0]["edit"]["replacement"], "bark");
    }
}
#[test]
fn anchored_alternatives_reacknowledge_retained_completion_before_acceptance() {
    for abstain in [false, true] {
        let mut config = Config::default();
        config.alternatives_enabled = true;
        let mut h = harness(config, None);
        h.offer(" arrives tomorrow");
        h.drawn(" arrives tomorrow", "completion");
        h.engine.drain_events();
        h.engine.command(Command::Action(Action::Alternatives));
        h.engine.tick();
        assert!(
            h.engine
                .drain_events()
                .iter()
                .any(|event| event["type"] == "suggestion"
                    && event["mode"] == "completion"
                    && event["text"] == " arrives tomorrow")
        );
        assert!(!h.invoke_hook(Action::Word));
        h.drawn(" arrives tomorrow", "completion");
        if abstain {
            h.prepared();
            h.response("ready", "", false);
            h.response("result", "[]", true);
        }
        assert!(h.invoke_hook(Action::Word));
        h.engine.tick();
        assert_eq!(h.native.borrow().edits, vec![" arrives "]);
        assert_eq!(h.engine.suggestion.text, "tomorrow");
    }
}
#[test]
fn anchored_alternatives_echo_completion_view_version_but_accept_native_user_revision() {
    let mut config = Config::default();
    config.alternatives_enabled = true;
    config.typo_suppression = false;
    config.typo_fixes = false;
    let mut h = harness(config, None);
    h.native.borrow_mut().revision = 41;
    h.offer(" arrives tomorrow");
    h.engine.drain_events();
    h.engine.command(Command::Action(Action::Alternatives));
    h.engine.tick();
    h.prepared();
    h.response("ready", "", false);
    h.response("result", "[\" is ready\", \" arrives tonight\"]", true);
    let event = h
        .engine
        .drain_events()
        .into_iter()
        .rev()
        .find(|event| {
            event["type"] == "suggestion"
                && event["mode"] == "completion"
                && event["choices_mode"] == "alternatives"
        })
        .unwrap();
    assert_ne!(event["revision"].as_u64().unwrap(), 41);
    h.acknowledge_offer(&event);
    let mut alternatives_ack = event.clone();
    alternatives_ack["mode"] = json!("alternatives");
    alternatives_ack["text"] = json!(" is ready\n arrives tonight");
    h.acknowledge_offer(&alternatives_ack);
    let claim = h
        .engine
        .claims
        .iter()
        .find(|claim| claim.mode == "alternatives")
        .unwrap();
    assert_eq!(claim.revision, 41);
    assert!(h.invoke_hook(Action::Choice(1)));
    h.engine.tick();
    assert_eq!(h.native.borrow().edits, [" arrives tonight"]);
    assert_eq!(
        h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
        "The update arrives tonight"
    );
    assert!(h.engine.pending_edit.is_none());
}

#[test]
fn delayed_old_receipts_cannot_authorize_or_revoke_a_newer_acknowledged_view() {
    for mode in ["completion", "alternatives"] {
        for negative in [false, true] {
            let mut config = Config::default();
            config.alternatives_enabled = true;
            config.typo_suppression = false;
            config.typo_fixes = false;
            let mut h = harness(config, None);
            let mut offers = Vec::new();
            for (completion, rows, visible) in [
                (
                    " arrives tomorrow",
                    "[\" short\",\" later\"]",
                    " short\n later",
                ),
                (
                    " ready for review",
                    "[\" current\",\" excluded row\",\"  café  café\"]",
                    " current\n  café  café",
                ),
            ] {
                h.offer(completion);
                if mode == "alternatives" {
                    h.engine.command(Command::Action(Action::Alternatives));
                    h.engine.tick();
                    h.prepared();
                    h.response("ready", "", false);
                    h.response("result", rows, true);
                }
                let mut event = h
                    .engine
                    .drain_events()
                    .into_iter()
                    .rev()
                    .find(|event| {
                        event["type"] == "suggestion" && event["mode"] == "completion"
                    })
                    .unwrap();
                if mode == "alternatives" {
                    assert_eq!(event["choices_mode"], "alternatives");
                    event["mode"] = json!(mode);
                    event["text"] = json!(visible);
                }
                if offers.is_empty() {
                    h.acknowledge_offer(&event);
                }
                offers.push(event);
            }
            let mut old = offers.remove(0);
            let current = offers.remove(0);
            assert_ne!(old["revision"], current["revision"]);
            assert_eq!(old["key"], current["key"]);
            assert_eq!(old["authority"], current["authority"]);
            if negative {
                old["text"] = json!("");
            }
            h.acknowledge_offer(&old);
            assert!(!h.invoke_hook(Action::All));
            assert!(!h.invoke_hook(Action::Choice(1)));
            assert!(h.native.borrow().edits.is_empty());

            h.acknowledge_offer(&current);
            h.acknowledge_offer(&old);
            let action = if mode == "alternatives" {
                Action::Choice(1)
            } else {
                Action::All
            };
            assert!(
                h.invoke_hook(action.clone()),
                "{mode}: delayed negative={negative} receipt revoked the current grant"
            );
            h.engine.tick();
            let expected = if mode == "alternatives" {
                "  café  café"
            } else {
                " ready for review"
            };
            assert_eq!(h.native.borrow().edits, [expected]);
            assert_eq!(
                h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
                format!("The update{expected}")
            );
            h.engine.command(Command::Action(action));
            h.engine.tick();
            assert_eq!(h.native.borrow().edits, [expected]);
            assert!(h.engine.drain_events().iter().any(|event| {
                event["type"] == "action_result" && event["handled"] == false
            }));
        }
    }
}

#[test]
fn on_demand_append_only_fields_allow_force_but_no_automatic_tools() {
    let mut c = Config::default();
    c.alternatives_enabled = true;
    c.alternatives_mode = "pause".into();
    let mut h = harness(c, None);
    {
        let mut n = h.native.borrow_mut();
        let s = n.snapshot.as_mut().unwrap();
        s.on_demand_only = true;
        s.can_replace = false;
    }
    h.observe();
    h.elapse(5000);
    h.engine.tick();
    assert!(h.preparation.borrow().pending.is_none());
    assert_eq!(h.worker.borrow().prepared, 0);
    h.offer(" arrives");
    h.drawn(" arrives", "completion");
    h.engine.command(Command::Action(Action::All));
    h.engine.tick();
    assert_eq!(h.native.borrow().edits, vec![" arrives"]);
}
#[test]
fn app_session_overrides_expire_without_persisting_and_pause_releases_then_resumes() {
    let mut c = Config::default();
    c.enabled = false;
    c.app_rules.insert(
        "app:writer".into(),
        BTreeMap::from([("enabled".into(), json!(true))]),
    );
    let mut h = harness(c, None);
    h.observe();
    assert_eq!(h.engine.status()["current_app_enabled"], true);
    h.engine.command(Command::ToggleApp {
        app: "writer".into(),
        domain: String::new(),
    });
    assert_eq!(h.engine.status()["current_app_enabled"], false);
    assert_eq!(h.engine.config.app_rules["app:writer"]["enabled"], true);
    h.elapse(300001);
    h.engine.tick();
    assert_eq!(h.engine.status()["current_app_enabled"], true);
    h.engine.command(Command::Pause { minutes: 1 });
    assert_eq!(h.worker.borrow().released, 1);
    assert!(!h.native.borrow().configured.global_enabled);
    h.elapse(60001);
    h.engine.tick();
    assert_eq!(h.engine.status()["enabled"], true);
    assert!(h.native.borrow().configured.global_enabled);
}
#[test]
fn battery_force_only_and_explicit_zero_residency_preserve_load_without_evaluation() {
    let mut c = Config::default();
    c.idle_release_seconds = 0;
    c.battery_on_demand = true;
    let mut h = harness(c, None);
    *h.power.borrow_mut() = system::PowerStatus {
        available: true,
        has_battery: true,
        on_battery: true,
        charging: Some(false),
        percent: Some(18),
    };
    h.observe();
    h.elapse(1000);
    h.engine.tick();
    assert_eq!(h.worker.borrow().prepared, 0);
    assert!(h.worker.borrow().submitted.is_empty());
    h.force();
    h.prepared();
    assert_eq!(h.worker.borrow().submitted.len(), 1);
    assert!(h.worker.borrow().proceeds.is_empty());
    h.engine.command(Command::Pause { minutes: 0 });
    h.power.borrow_mut().on_battery = false;
    h.elapse(5001);
    h.engine.tick();
    assert!(h.worker.borrow().prepared > 0);
    assert_eq!(h.worker.borrow().submitted.len(), 1);
}
#[test]
fn authored_provenance_never_marks_generated_or_initial_text_as_typing() {
    let mut c = Config::default();
    c.record_history = true;
    c.record_unaccepted = true;
    let mut h = harness(c, None);
    h.observe();
    h.native.borrow_mut().snapshot = Some(field("The update is"));
    h.observe();
    h.offer(" ready");
    h.drawn(" ready", "completion");
    h.engine.command(Command::Action(Action::All));
    h.engine.tick();
    let records = &locked(&h.storage).records;
    let record = records.last().unwrap();
    assert_eq!(record.2, "The update is ready");
    assert_eq!(record.3, vec![(10, 13)]);
}
#[test]
fn scoped_deletion_invalidates_derived_context_and_suppresses_unchanged_draft() {
    let mut c = Config::default();
    c.record_history = true;
    c.record_unaccepted = true;
    let mut h = harness(c, None);
    h.observe();
    h.offer(" ready");
    h.drawn(" ready", "completion");
    h.engine.command(Command::Action(Action::All));
    h.engine.tick();
    h.engine.command(Command::DeleteHistory {
        app: Some("writer".into()),
        domain: None,
    });
    assert_eq!(locked(&h.storage).deletes, 1);
    assert!(locked(&h.storage).records.is_empty());
    h.observe();
    h.engine.command(Command::Pause { minutes: 1 });
    assert!(locked(&h.storage).records.is_empty());
    assert!(h.worker.borrow().released >= 1);
}
#[test]
fn unknown_security_never_reads_text_and_history_unlock_failure_does_not_save_consent() {
    let mut h = harness(Config::default(), None);
    h.native.borrow_mut().secure = None;
    h.engine.tick();
    assert_eq!(h.native.borrow().capture_count, 0);
    locked(&h.storage).unlock_fail = true;
    let mut c = h.engine.config.clone();
    c.record_history = true;
    let pending = h
        .engine
        .begin_config_apply(
            SettingsDraft::from_configs(&h.engine.config, &c).unwrap(),
            true,
            false,
        )
        .unwrap();
    assert!(!h.engine.config.record_history);
    assert!(matches!(
        pending.try_recv().unwrap(),
        Some(ConfigApplyReceipt::Failed { .. })
    ));
}
#[test]
fn shutdown_retries_only_incomplete_owners_and_never_forgets_spelling_cleanup() {
    let mut h = harness(Config::default(), None);
    h.native.borrow_mut().stop_failures = 1;
    h.engine.begin_shutdown();
    assert!(h.engine.shutdown_step().is_err());
    assert_eq!(h.worker.borrow().stop_calls, 1);
    assert!(!h.engine.shutdown_step().unwrap());
    assert_eq!(h.native.borrow().stop_calls, 2);
    h.worker.borrow_mut().stopped = true;
    h.preparation.borrow_mut().stopped = true;
    assert!(h.engine.shutdown_step().unwrap());
    assert_eq!(h.native.borrow().stop_calls, 2);
    assert_eq!(h.worker.borrow().stop_calls, 1);
}
#[test]
fn nonmutating_shortcut_suspension_and_preview_are_distinct() {
    let mut h = harness(Config::default(), None);
    h.offer(" ready");
    let releases = h.worker.borrow().released;
    h.engine
        .command(Command::SuspendShortcuts { suspended: true });
    assert!(!h.native.borrow().shortcuts);
    assert_eq!(h.worker.borrow().released, releases);
    assert!(!h.invoke_hook(Action::Word));
    h.engine
        .command(Command::SuspendShortcuts { suspended: false });
    assert!(h.native.borrow().shortcuts);
    h.engine.command(Command::SuspendForPreview);
    assert_eq!(h.engine.status()["preview_suspended"], true);
    assert_eq!(h.worker.borrow().released, releases + 1);
    h.engine.command(Command::ResumeFromPreview);
    assert_eq!(h.engine.status()["preview"], false);
}
#[test]
fn authored_scalar_ranges_handle_unicode_replacement_and_bulk_paste_abstention() {
    let s = field("a🖋e\u{301}");
    let mut session = Session {
        key: s.authority(),
        id: "synthetic".into(),
        text: s.text.to_string(),
        authored: vec![false; 4],
        accepted: false,
    };
    update_authored(&mut session, "a🖋e\u{301}界", true);
    assert_eq!(authored_spans(&session.authored), vec![(4, 5)]);
    update_authored(&mut session, &"x".repeat(100), true);
    assert!(authored_spans(&session.authored).is_empty());
}
#[test]
fn correction_dismissal_and_replacement_require_current_authority() {
    let spell = Arc::new(Mutex::new(SpellState {
        ready: true,
        suspected: true,
        replacement: "update".into(),
        release: true,
        ..Default::default()
    }));
    let mut c = Config::default();
    c.typo_fixes = true;
    c.escape_behavior = "passthrough".into();
    let mut h = harness(c, Some(Arc::new(Dictionary(spell))));
    {
        let mut n = h.native.borrow_mut();
        let s = n.snapshot.as_mut().unwrap();
        s.inline_render = Some(InlineRender {
            font_name: "Fixture".into(),
            font_size: 14.,
            baseline: 34.,
            clip_rect: [0., 0., 500., 80.],
            ascent: 12.,
            descent: 3.,
            source: "native".into(),
            ..Default::default()
        });
    }
    h.observe();
    let events = h.engine.drain_events();
    assert!(events.iter().any(|e| e["mode"] == "correction"));
    h.drawn("update", "correction");
    h.engine.command(Command::Action(Action::Dismiss));
    h.observe();
    assert!(
        !h.engine
            .drain_events()
            .iter()
            .any(|e| e["mode"] == "correction")
    );
}
#[test]
fn docs_help_is_metadata_only_single_use_and_document_identity_revokes_it() {
    let mut h = harness(Config::default(), None);
    {
        let mut n = h.native.borrow_mut();
        n.snapshot = None;
        n.metadata = Some(Foreground {
            app_id: "writer".into(),
            domain: "docs.google.com".into(),
            window_id: "docs-window".into(),
            window_pid: 42,
            document_id: "doc-a".into(),
            ..Default::default()
        });
        n.docs = Some(
            json!({"token":"capability-a","app_id":"writer","support":"unknown","help_url":"https://support.google.com/docs/"}),
        );
    }
    h.engine.tick();
    let events = h.engine.drain_events();
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "docs_help" && e["hint"]["token"] == "capability-a")
    );
    assert!(!h.invoke_hook(Action::Word));
    h.engine.tick();
    assert_eq!(h.native.borrow().docs_reads, 1);
    assert!(h.worker.borrow().submitted.is_empty());
    h.engine.command(Command::EnableDocs {
        token: "capability-a".into(),
    });
    h.engine.command(Command::EnableDocs {
        token: "capability-a".into(),
    });
    assert_eq!(h.native.borrow().enables, 1);
    assert!(h.native.borrow().edits.is_empty());
    h.elapse(2001);
    h.engine.tick();
    h.engine.drain_events();
    h.native.borrow_mut().metadata.as_mut().unwrap().document_id = "doc-b".into();
    h.engine.tick();
    h.engine.command(Command::EnableDocs {
        token: "capability-a".into(),
    });
    assert_eq!(h.native.borrow().enables, 1);
    assert!(
        h.engine
            .drain_events()
            .iter()
            .any(|e| e["type"] == "docs_help" && e["hint"].is_null())
    );
}
#[test]
fn pending_spelling_cleanup_remains_owned_until_retry_can_finish() {
    let state = Arc::new(Mutex::new(SpellState::default()));
    let mut h = harness(Config::default(), Some(Arc::new(Dictionary(state.clone()))));
    h.worker.borrow_mut().stopped = true;
    h.preparation.borrow_mut().stopped = true;
    h.engine.begin_shutdown();
    assert!(!h.engine.shutdown_step().unwrap());
    assert!(Arc::strong_count(&state) > 1);
    locked(&state).release = true;
    // Join only the injected cleanup boundary to provide deterministic worker
    // completion; shutdown itself never waits for this service.
    for thread in std::mem::take(&mut h.engine.spelling_cleanup) {
        thread.join().unwrap();
    }
    assert!(locked(&state).close_calls > 0);
    assert!(h.engine.shutdown_step().unwrap());
}
#[derive(Clone)]
struct ContextTicket {
    snapshot: Snapshot,
    gate: Option<Arc<(Mutex<bool>, Condvar)>>,
    entered: Option<SyncSender<()>>,
    text: String,
}
impl platform::DetachedContextRead for ContextTicket {
    fn matches_snapshot(&self, s: &Snapshot) -> bool {
        self.snapshot.same_key(s) && self.snapshot.same_authority(s)
    }
    fn matches(&self) -> Result<bool> {
        Ok(true)
    }
    fn read(&self, authorized: &dyn Fn() -> bool, _: usize) -> Result<ContextRead> {
        if let Some(entered) = &self.entered {
            let _ = entered.try_send(());
        }
        if let Some(gate) = &self.gate {
            let state = locked(&gate.0);
            drop(
                gate.1
                    .wait_timeout_while(state, Duration::from_secs(2), |ready| !*ready)
                    .unwrap(),
            );
        }
        Ok(if authorized() {
            ContextRead {
                text: self.text.clone(),
                status: "ready".into(),
                source: "accessibility".into(),
            }
        } else {
            ContextRead::blocked("accessibility")
        })
    }
}
fn preparation(
    snapshot: Snapshot,
    token: u64,
    epoch: u64,
    ticket: Option<Box<dyn platform::DetachedContextRead>>,
) -> Preparation {
    let mut config = Config::default();
    config.screen_context = true;
    config.personalization_strength = 0;
    Preparation {
        token,
        epoch,
        snapshot,
        config,
        mode: "completion".into(),
        anchor: String::new(),
        references: Vec::new(),
        context_ticket: ticket,
        authorization_ticket: None,
        hard_disabled_apps: BTreeSet::new(),
        browser_apps: BTreeSet::new(),
    }
}
struct SyntheticSources;
impl BackgroundReaders for SyntheticSources {
    fn clipboard(
        &self,
        _: Arc<dyn Fn() -> bool + Send + Sync>,
        _: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<String> {
        panic!("clipboard must be independently opted in and authorized")
    }
    fn screen(
        &self,
        snapshot: &Snapshot,
        ticket: &dyn platform::DetachedContextRead,
        guard: &dyn Fn() -> bool,
        max: usize,
        ax: bool,
        _: bool,
    ) -> Result<ContextRead> {
        if !ax || !guard() || !ticket.matches_snapshot(snapshot) || !ticket.matches()? {
            return Ok(ContextRead::blocked("accessibility"));
        }
        let result = ticket.read(guard, max)?;
        if guard() && ticket.matches()? {
            Ok(result)
        } else {
            Ok(ContextRead::blocked("accessibility"))
        }
    }
}
#[test]
fn preparer_wakes_only_for_current_publications_after_releasing_the_queue() {
    let storage: SharedStorage = Arc::new(Mutex::new(Box::new(Memory(Arc::new(Mutex::new(
        Stored::default(),
    ))))));
    let epoch = Arc::new(AtomicU64::new(1));
    let mut service = AsyncPreparer::new(storage, epoch, Arc::new(SyntheticSources)).unwrap();
    let state = service.state.clone();
    let (published, receive) = mpsc::channel();
    service.set_wakeup(Some(Arc::new(move || {
        let deadline = Instant::now() + Duration::from_secs(1);
        let token = loop {
            if let Ok(state) = state.0.try_lock() {
                break state
                    .results
                    .back()
                    .map(|result| result.token)
                    .or_else(|| state.screen_result.as_ref().map(|result| result.0));
            }
            if Instant::now() >= deadline {
                break None;
            }
            thread::yield_now();
        };
        let _ = published.send(token);
    })));
    let snapshot = field("The update");
    let mut request = preparation(snapshot.clone(), 1, 1, None);
    request.config.screen_context = false;
    service.submit(request);
    assert_eq!(
        receive.recv_timeout(Duration::from_secs(2)).unwrap(),
        Some(1)
    );
    assert_eq!(service.poll().len(), 1);
    service.cancel();

    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let (entered, began) = mpsc::sync_channel(1);
    let mut config = Config::default();
    config.screen_context = true;
    service.prefetch(ContextPreparation {
        token: 2,
        epoch: 1,
        snapshot: snapshot.clone(),
        config: config.clone(),
        ticket: Box::new(ContextTicket {
            snapshot: snapshot.clone(),
            gate: Some(gate.clone()),
            entered: Some(entered),
            text: "Obsolete reference".into(),
        }),
    });
    began.recv_timeout(Duration::from_secs(1)).unwrap();
    service.cancel();
    service.prefetch(ContextPreparation {
        token: 3,
        epoch: 1,
        snapshot: snapshot.clone(),
        config,
        ticket: Box::new(ContextTicket {
            snapshot,
            gate: None,
            entered: None,
            text: "Current reference".into(),
        }),
    });
    *locked(&gate.0) = true;
    gate.1.notify_all();
    assert_eq!(
        receive.recv_timeout(Duration::from_secs(2)).unwrap(),
        Some(3)
    );
    drop(service);
    assert!(receive.try_recv().is_err());
}

#[test]
fn focused_context_prefetch_handoff_reaches_the_generation_consumer_once() {
    for completed_before_submit in [false, true] {
        let mut config = Config::default();
        config.screen_context = true;
        config.personalization_strength = 0;
        config.typo_suppression = false;
        config.typo_fixes = false;
        config.debounce_ms = 1000;
        let mut h = harness(config, None);
        let snapshot = field("Thank you for the launch review");
        let gate = Arc::new((Mutex::new(completed_before_submit), Condvar::new()));
        let (entered, receive) = mpsc::sync_channel(1);
        {
            let mut native = h.native.borrow_mut();
            native.snapshot = Some(snapshot.clone());
            native.context = Some(ContextTicket {
                snapshot,
                gate: Some(gate.clone()),
                entered: Some(entered),
                text: "The launch review confirmed Friday's release.".into(),
            });
        }
        let storage: SharedStorage = Arc::new(Mutex::new(Box::new(Memory(h.storage.clone()))));
        let service =
            AsyncPreparer::new(storage, h.engine.epoch.clone(), Arc::new(SyntheticSources))
                .unwrap();
        let state = service.state.clone();
        h.engine.preparer = Box::new(service);
        h.observe();
        receive.recv_timeout(Duration::from_secs(1)).unwrap();
        if completed_before_submit {
            let locked_state = locked(&state.0);
            let (ready_state, wait) = state
                .1
                .wait_timeout_while(locked_state, Duration::from_secs(1), |s| {
                    s.screen_result.is_none()
                })
                .unwrap();
            assert!(!wait.timed_out());
            drop(ready_state);
            *locked(&gate.0) = false;
        }
        let epoch = h.engine.current_epoch();
        h.force();
        assert_eq!(h.engine.current_epoch(), epoch);
        if !completed_before_submit {
            *locked(&gate.0) = true;
            gate.1.notify_all();
        }
        // Force also turns the owner; a completed handoff may already be consumed.
        if h.worker.borrow().submitted.is_empty() {
            let locked_state = locked(&state.0);
            let (locked_state, wait) = state
                .1
                .wait_timeout_while(locked_state, Duration::from_secs(1), |s| {
                    s.results.is_empty()
                })
                .unwrap();
            assert!(!wait.timed_out());
            drop(locked_state);
        }
        h.engine.tick();
        let submitted = h.worker.borrow();
        assert_eq!(submitted.submitted.len(), 1);
        assert!(submitted.submitted[0].3.context.contains("Friday"));
        drop(submitted);
        h.response("ready", "", false);
        assert_eq!(h.worker.borrow().proceeds, vec![1]);
        assert!(
            receive.try_recv().is_err(),
            "handoff repeated the native read"
        );
        *locked(&gate.0) = true;
        gate.1.notify_all();
        h.engine.preparer.request_stop();
    }
}
#[test]
fn focused_context_prefetch_handoff_refuses_stale_epoch_window_age_and_token() {
    for stale in ["epoch", "window", "age", "token"] {
        let stored = Arc::new(Mutex::new(Stored::default()));
        let storage: SharedStorage = Arc::new(Mutex::new(Box::new(Memory(stored))));
        let epoch = Arc::new(AtomicU64::new(1));
        let mut service =
            AsyncPreparer::new(storage, epoch.clone(), Arc::new(SyntheticSources)).unwrap();
        let snapshot = field("Thank you for the launch review");
        service.prefetch(ContextPreparation {
            token: 1,
            epoch: 1,
            snapshot: snapshot.clone(),
            config: preparation(snapshot.clone(), 1, 1, None).config,
            ticket: Box::new(ContextTicket {
                snapshot: snapshot.clone(),
                gate: None,
                entered: None,
                text: "OLD_PRIVATE_REFERENCE".into(),
            }),
        });
        let state = locked(&service.state.0);
        let (state, wait) = service
            .state
            .1
            .wait_timeout_while(state, Duration::from_secs(1), |s| s.screen_result.is_none())
            .unwrap();
        assert!(!wait.timed_out());
        drop(state);
        let mut next = snapshot;
        match stale {
            "window" => next.window_id = "another-window".into(),
            "epoch" => epoch.store(2, Ordering::Release),
            "age" => {
                locked(&service.state.0).screen_result.as_mut().unwrap().3 =
                    Instant::now() - Duration::from_secs(3);
            }
            "token" => {
                locked(&service.state.0).screen_result.as_mut().unwrap().0 = 99;
            }
            _ => unreachable!(),
        }
        let next_epoch = epoch.load(Ordering::Acquire);
        service.submit(preparation(
            next.clone(),
            2,
            next_epoch,
            Some(Box::new(ContextTicket {
                snapshot: next,
                gate: None,
                entered: None,
                text: "The launch review confirmed Monday's release.".into(),
            })),
        ));
        let state = locked(&service.state.0);
        let (mut state, wait) = service
            .state
            .1
            .wait_timeout_while(state, Duration::from_secs(1), |s| s.results.is_empty())
            .unwrap();
        assert!(!wait.timed_out());
        let prepared = state.results.pop_front().unwrap();
        drop(state);
        assert_eq!(prepared.token, 2);
        assert!(!prepared.options.context.contains("OLD_PRIVATE_REFERENCE"));
        assert!(prepared.options.context.contains("Monday"));
        service.request_stop();
    }
}
#[test]
fn focused_context_prefetch_handoff_only_delivers_to_latest_consumer() {
    let stored = Arc::new(Mutex::new(Stored::default()));
    let storage: SharedStorage = Arc::new(Mutex::new(Box::new(Memory(stored))));
    let epoch = Arc::new(AtomicU64::new(1));
    let mut service = AsyncPreparer::new(storage, epoch, Arc::new(SyntheticSources)).unwrap();
    let snapshot = field("Thank you for the launch review");
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let (entered, receive) = mpsc::sync_channel(1);
    let ticket = ContextTicket {
        snapshot: snapshot.clone(),
        gate: Some(gate.clone()),
        entered: Some(entered),
        text: "The launch review confirmed Friday's release.".into(),
    };
    service.prefetch(ContextPreparation {
        token: 1,
        epoch: 1,
        snapshot: snapshot.clone(),
        config: preparation(snapshot.clone(), 1, 1, None).config,
        ticket: Box::new(ticket.clone()),
    });
    receive.recv_timeout(Duration::from_secs(1)).unwrap();
    service.submit(preparation(
        snapshot.clone(),
        2,
        1,
        Some(Box::new(ticket.clone())),
    ));
    service.submit(preparation(snapshot, 3, 1, Some(Box::new(ticket))));
    *locked(&gate.0) = true;
    gate.1.notify_all();
    let state = locked(&service.state.0);
    let (state, wait) = service
        .state
        .1
        .wait_timeout_while(state, Duration::from_secs(1), |s| s.results.is_empty())
        .unwrap();
    assert!(!wait.timed_out());
    drop(state);
    let mut prepared = service.poll();
    assert_eq!(prepared.len(), 1);
    let prepared = prepared.pop().unwrap();
    assert_eq!(prepared.token, 3);
    assert!(prepared.options.context.contains("Friday"));
    assert!(service.poll().is_empty());
    assert!(
        receive.try_recv().is_err(),
        "latest consumer repeated collection"
    );
    service.request_stop();
}
#[test]
fn focused_context_prefetch_handoff_cancellation_never_releases_old_reference() {
    let stored = Arc::new(Mutex::new(Stored::default()));
    let storage: SharedStorage = Arc::new(Mutex::new(Box::new(Memory(stored))));
    let epoch = Arc::new(AtomicU64::new(1));
    let mut service =
        AsyncPreparer::new(storage, epoch.clone(), Arc::new(SyntheticSources)).unwrap();
    let snapshot = field("Thank you for the launch review");
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let (entered, receive) = mpsc::sync_channel(1);
    let ticket = ContextTicket {
        snapshot: snapshot.clone(),
        gate: Some(gate.clone()),
        entered: Some(entered),
        text: "The launch review confirmed Friday's release.".into(),
    };
    service.prefetch(ContextPreparation {
        token: 1,
        epoch: 1,
        snapshot: snapshot.clone(),
        config: preparation(snapshot.clone(), 1, 1, None).config,
        ticket: Box::new(ticket.clone()),
    });
    receive.recv_timeout(Duration::from_secs(1)).unwrap();
    service.submit(preparation(snapshot.clone(), 2, 1, Some(Box::new(ticket))));
    epoch.store(2, Ordering::Release);
    service.cancel();
    service.submit(preparation(snapshot, 3, 2, None));
    let state = locked(&service.state.0);
    let (state, wait) = service
        .state
        .1
        .wait_timeout_while(state, Duration::from_secs(1), |s| s.results.is_empty())
        .unwrap();
    assert!(!wait.timed_out());
    drop(state);
    let mut results = service.poll();
    assert_eq!(results.len(), 1);
    let prepared = results.pop().unwrap();
    assert_eq!(prepared.token, 3);
    assert!(prepared.options.context.is_empty());
    *locked(&gate.0) = true;
    gate.1.notify_all();
    service.request_stop();
}
#[test]
fn focused_context_prefetch_handoff_revalidates_consumer_authority() {
    struct RevokedTicket;
    impl platform::DetachedContextRead for RevokedTicket {
        fn matches_snapshot(&self, _: &Snapshot) -> bool {
            true
        }
        fn matches(&self) -> Result<bool> {
            Ok(false)
        }
        fn read(&self, _: &dyn Fn() -> bool, _: usize) -> Result<ContextRead> {
            panic!("revoked consumer must not collect")
        }
    }
    let stored = Arc::new(Mutex::new(Stored::default()));
    let storage: SharedStorage = Arc::new(Mutex::new(Box::new(Memory(stored))));
    let epoch = Arc::new(AtomicU64::new(1));
    let mut service = AsyncPreparer::new(storage, epoch, Arc::new(SyntheticSources)).unwrap();
    let snapshot = field("Thank you for the launch review");
    service.prefetch(ContextPreparation {
        token: 1,
        epoch: 1,
        snapshot: snapshot.clone(),
        config: preparation(snapshot.clone(), 1, 1, None).config,
        ticket: Box::new(ContextTicket {
            snapshot: snapshot.clone(),
            gate: None,
            entered: None,
            text: "The launch review confirmed Friday's release.".into(),
        }),
    });
    let state = locked(&service.state.0);
    let (state, wait) = service
        .state
        .1
        .wait_timeout_while(state, Duration::from_secs(1), |s| s.screen_result.is_none())
        .unwrap();
    assert!(!wait.timed_out());
    drop(state);
    service.submit(preparation(snapshot, 2, 1, Some(Box::new(RevokedTicket))));
    let state = locked(&service.state.0);
    let (mut state, wait) = service
        .state
        .1
        .wait_timeout_while(state, Duration::from_secs(1), |s| s.results.is_empty())
        .unwrap();
    assert!(!wait.timed_out());
    let prepared = state.results.pop_front().unwrap();
    drop(state);
    assert_eq!(
        prepared.context_diagnostic.screen,
        ContextCollectorOutcome::Stale
    );
    assert!(prepared.options.context.is_empty());
    service.request_stop();
}
#[test]
fn personalization_post_authorization_releases_store_and_refuses_revoked_learning() {
    use std::sync::atomic::AtomicUsize;

    struct PostAuthorization {
        snapshot: Snapshot,
        calls: Arc<AtomicUsize>,
        entered: SyncSender<()>,
        decision: Arc<(Mutex<Option<bool>>, Condvar)>,
    }
    impl platform::DetachedContextRead for PostAuthorization {
        fn matches_snapshot(&self, snapshot: &Snapshot) -> bool {
            self.snapshot.same_key(snapshot) && self.snapshot.same_authority(snapshot)
        }
        fn matches(&self) -> Result<bool> {
            if self.calls.fetch_add(1, Ordering::AcqRel) == 0 {
                return Ok(true);
            }
            let _ = self.entered.try_send(());
            let (decision, wait) = self
                .decision
                .1
                .wait_timeout_while(
                    locked(&self.decision.0),
                    Duration::from_secs(3),
                    |decision| decision.is_none(),
                )
                .unwrap();
            ensure!(
                !wait.timed_out(),
                "synthetic post-authorization was not released"
            );
            Ok(decision.unwrap())
        }
        fn read(&self, _: &dyn Fn() -> bool, _: usize) -> Result<ContextRead> {
            panic!("personalization authorization must not read screen or clipboard")
        }
    }

    const TEXT: &str = "We discussed observability and instrumentation during the planning meeting. The observability review needs more instrumentation examples before the next team meeting.";
    for revocation in ["none", "ticket", "epoch"] {
        let directory = tempfile::tempdir().unwrap();
        let mut history =
            HistoryStore::with_path_and_key(directory.path().join("local.sqlite3"), [b'a'; 32]);
        history.unlock().unwrap();
        assert!(
            history
                .record_identified_at(
                    "synthetic-authored",
                    "writer",
                    "",
                    TEXT,
                    &[(0, TEXT.chars().count())],
                    chrono::Utc::now(),
                )
                .unwrap()
        );
        let expected = history
            .personalization("writer", "", TEXT, 50, &|_, _| true)
            .unwrap();
        assert!(
            !expected.is_empty(),
            "fixture must contribute real learned features"
        );
        let storage: SharedStorage = Arc::new(Mutex::new(Box::new(history)));
        let epoch = Arc::new(AtomicU64::new(1));
        let mut service = AsyncPreparer::new(
            storage.clone(),
            epoch.clone(),
            Arc::new(NativeBackgroundReaders),
        )
        .unwrap();
        let decision = Arc::new((Mutex::new(None), Condvar::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let (entered, receive) = mpsc::sync_channel(1);
        let snapshot = field(TEXT);
        let mut request = preparation(snapshot.clone(), 1, 1, None);
        request.config.record_history = true;
        request.config.use_history = true;
        request.config.personalization_strength = 50;
        request.config.screen_context = false;
        request.config.screenshot_context = false;
        request.config.clipboard_context = false;
        let config = request.config.clone();
        request.authorization_ticket = Some(Box::new(PostAuthorization {
            snapshot: snapshot.clone(),
            calls: calls.clone(),
            entered,
            decision: decision.clone(),
        }));
        service.submit(request);
        receive.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(calls.load(Ordering::Acquire), 2);

        // Exercise a real encrypted history flush while the preparation's
        // native-authorization boundary is deliberately still blocked.
        let concurrent_flush = match storage.try_lock() {
            Ok(mut store) => {
                store
                    .record(
                        "synthetic-parallel-flush",
                        "writer",
                        "",
                        TEXT,
                        &[(0, TEXT.chars().count())],
                    )
                    .unwrap();
                true
            }
            Err(std::sync::TryLockError::WouldBlock) => false,
            Err(std::sync::TryLockError::Poisoned(_)) => {
                panic!("synthetic history storage was poisoned")
            }
        };
        if revocation == "epoch" {
            epoch.store(2, Ordering::Release);
            service.cancel();
            let mut latest = preparation(snapshot.clone(), 2, 2, None);
            latest.config = config;
            latest.authorization_ticket = Some(Box::new(ContextTicket {
                snapshot,
                gate: None,
                entered: None,
                text: String::new(),
            }));
            service.submit(latest);
        }
        *locked(&decision.0) = Some(revocation != "ticket");
        decision.1.notify_all();
        let (state, wait) = service
            .state
            .1
            .wait_timeout_while(locked(&service.state.0), Duration::from_secs(2), |state| {
                state.results.is_empty()
            })
            .unwrap();
        assert!(!wait.timed_out());
        drop(state);
        let results = service.poll();
        service.request_stop();
        drop(service);
        assert!(
            concurrent_flush,
            "post-authorization validation held SharedStorage across its native wait"
        );
        assert_eq!(results.len(), 1);
        let prepared = &results[0];
        assert_eq!(prepared.token, if revocation == "epoch" { 2 } else { 1 });
        match revocation {
            "none" => assert_eq!(prepared.options.personalization, expected),
            "ticket" => assert!(prepared.options.personalization.is_empty()),
            "epoch" => {
                assert_eq!(prepared.epoch, 2);
                assert!(!prepared.options.personalization.is_empty());
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn obsolete_blocked_window_reader_does_not_hold_latest_preparation_or_reuse_reference() {
    let stored = Arc::new(Mutex::new(Stored::default()));
    let storage: SharedStorage = Arc::new(Mutex::new(Box::new(Memory(stored))));
    let epoch = Arc::new(AtomicU64::new(1));
    let mut service =
        AsyncPreparer::new(storage, epoch.clone(), Arc::new(SyntheticSources)).unwrap();
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let (entered, receive) = mpsc::sync_channel(1);
    let snapshot = field("Thank you for the launch review");
    service.submit(preparation(
        snapshot.clone(),
        1,
        1,
        Some(Box::new(ContextTicket {
            snapshot: snapshot.clone(),
            gate: Some(gate.clone()),
            entered: Some(entered),
            text: "OLD_PRIVATE_REFERENCE".into(),
        })),
    ));
    receive.recv_timeout(Duration::from_secs(1)).unwrap();
    epoch.store(2, Ordering::Release);
    service.cancel();
    service.submit(preparation(snapshot, 2, 2, None));
    let state = locked(&service.state.0);
    let (mut state, wait) = service
        .state
        .1
        .wait_timeout_while(state, Duration::from_secs(1), |s| s.results.is_empty())
        .unwrap();
    assert!(!wait.timed_out());
    let latest = state.results.pop_front().unwrap();
    drop(state);
    assert_eq!(latest.token, 2);
    assert!(latest.options.context.is_empty());
    *locked(&gate.0) = true;
    gate.1.notify_all();
    service.request_stop();
    drop(service);
}
#[test]
fn screen_wait_diagnostic_distinguishes_timeout_from_unmatched_token_without_readiness() {
    for unmatched_token in [false, true] {
        let stored = Arc::new(Mutex::new(Stored::default()));
        let storage: SharedStorage = Arc::new(Mutex::new(Box::new(Memory(stored))));
        let epoch = Arc::new(AtomicU64::new(1));
        let mut service =
            AsyncPreparer::new(storage, epoch, Arc::new(SyntheticSources)).unwrap();
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (entered, receive) = mpsc::sync_channel(1);
        let snapshot = field("Thank you for the launch review");
        service.submit(preparation(
            snapshot.clone(),
            1,
            1,
            Some(Box::new(ContextTicket {
                snapshot,
                gate: Some(gate.clone()),
                entered: Some(entered),
                text: "SYNTHETIC_PRIVATE_REFERENCE".into(),
            })),
        ));
        receive.recv_timeout(Duration::from_secs(1)).unwrap();
        if unmatched_token {
            locked(&service.state.0).screen_result = Some((
                99,
                1,
                ContextRead {
                    text: "SYNTHETIC_PRIVATE_WRONG_TOKEN".into(),
                    status: "ready".into(),
                    source: "accessibility".into(),
                },
                Instant::now(),
            ));
            service.state.1.notify_all();
        }
        let state = locked(&service.state.0);
        let (mut state, wait) = service
            .state
            .1
            .wait_timeout_while(state, Duration::from_secs(1), |s| s.results.is_empty())
            .unwrap();
        assert!(!wait.timed_out());
        let prepared = state.results.pop_front().unwrap();
        drop(state);
        *locked(&gate.0) = true;
        gate.1.notify_all();
        service.request_stop();
        assert!(prepared.options.context.is_empty());
        assert_eq!(prepared.context_status, "unavailable");
        assert_eq!(
            prepared.context_diagnostic.screen,
            if unmatched_token {
                ContextCollectorOutcome::TokenStale
            } else {
                ContextCollectorOutcome::TimedOut
            }
        );
        assert_eq!(
            prepared.context_diagnostic.attachment,
            ContextAttachmentOutcome::NoReferences
        );
    }
}
#[test]
fn history_and_statistics_commands_return_results_without_enabling_recording() {
    let mut h = harness(Config::default(), None);
    h.engine.command(Command::HistoryInfo);
    h.engine.command(Command::HistoryCounts { unlock: true });
    h.engine.command(Command::Statistics {
        period: "week".into(),
        group_by: "day".into(),
    });
    h.engine.command(Command::ClearStatistics);
    let events = h.engine.drain_events();
    for kind in [
        "history_info",
        "history_counts",
        "statistics",
        "statistics_cleared",
    ] {
        assert!(events.iter().any(|e| e["type"] == kind));
    }
    assert!(!h.engine.config.record_history);
    assert!(!locked(&h.storage).unlocked);
}
#[test]
fn withdrawn_history_and_statistics_consent_filter_already_queued_acceptances() {
    let mut c = Config::default();
    c.record_history = true;
    let mut h = harness(c, None);
    h.offer(" ready");
    h.drawn(" ready", "completion");
    h.engine.command(Command::Action(Action::All));
    let mut c = h.engine.config.clone();
    c.record_history = false;
    c.statistics_enabled = false;
    h.engine
        .begin_config_apply(
            SettingsDraft::from_configs(&h.engine.config, &c).unwrap(),
            false,
            false,
        )
        .unwrap();
    h.engine.tick();
    assert!(locked(&h.storage).records.is_empty());
    assert!(locked(&h.storage).stats.is_empty());
}
#[test]
fn uncertain_generated_observation_never_becomes_authored_learning() {
    let mut c = Config::default();
    c.record_history = true;
    c.record_unaccepted = true;
    let mut h = harness(c, None);
    h.observe();
    h.native.borrow_mut().snapshot = Some(field("The update X"));
    h.observe();
    h.offer(" ready");
    h.drawn(" ready", "completion");
    h.native.borrow_mut().outcome = Outcome::Indeterminate;
    h.engine.command(Command::Action(Action::All));
    h.engine.tick();
    h.native.borrow_mut().snapshot = Some(field("The update X ready"));
    h.observe();
    h.engine.command(Command::Pause { minutes: 1 });
    let records = locked(&h.storage);
    assert_eq!(records.records.last().unwrap().3, vec![(10, 12)]);
    assert!(records.stats.is_empty());
}
#[test]
fn dispatched_text_matching_later_user_typing_is_not_native_acceptance() {
    let mut h = harness(Config::default(), None);
    h.offer(" ready");
    h.drawn(" ready", "completion");
    h.native.borrow_mut().outcome = Outcome::Dispatched;
    h.engine.command(Command::Action(Action::All));
    h.engine.tick();
    {
        let mut n = h.native.borrow_mut();
        n.revision += 1;
        n.snapshot = Some(field("The update ready"));
    }
    h.observe();
    assert!(locked(&h.storage).stats.is_empty());
    assert_eq!(h.native.borrow().edits.len(), 1);
}
#[cfg(target_os = "macos")]
#[test]
fn word_acceptance_keeps_painted_remainder_when_native_caret_geometry_lags() {
    let mut h = harness(Config::default(), None);
    h.native.borrow_mut().outcome = Outcome::AppliedNoGeometry;
    h.offer(" arrives tomorrow before noon");
    for (remainder, advance, draft) in [
        (" arrives tomorrow before noon", "", "The update arrives "),
        (
            "tomorrow before noon",
            " arrives ",
            "The update arrives tomorrow ",
        ),
        (
            "before noon",
            " arrives tomorrow ",
            "The update arrives tomorrow before ",
        ),
        (
            "noon",
            " arrives tomorrow before ",
            "The update arrives tomorrow before noon ",
        ),
    ] {
        let offer = h
            .engine
            .drain_events()
            .into_iter()
            .rev()
            .find(|e| e["type"] == "suggestion" && e["mode"] == "completion")
            .expect("the remaining words must be repainted");
        assert_eq!(offer["text"], remainder);
        assert_eq!(offer["advance"].as_str().unwrap_or(""), advance);
        h.acknowledge_offer(&offer);
        assert!(h.invoke_hook(Action::Word));
        h.engine.tick();
        let native = h.native.borrow();
        let snapshot = native.snapshot.as_ref().unwrap();
        assert_eq!(snapshot.text.as_ref(), draft);
        assert_eq!(snapshot.caret, draft.len());
        assert!(!snapshot.inline_safe());
        assert_eq!(h.worker.borrow().submitted.len(), 1);
        assert!(h.preparation.borrow().pending.is_none());
    }
    assert_eq!(h.native.borrow().finished, [true; 4]);
    assert_eq!(locked(&h.storage).stats.len(), 4);
}
#[test]
fn native_startup_failure_retains_settings_and_shutdown_then_explicit_retry_recovers() {
    let mut h = harness_start(Config::default(), None, 1);
    assert_eq!(h.engine.status()["state"], "error");
    h.engine.tick();
    assert_eq!(h.native.borrow().capture_count, 0);
    assert!(!h.engine.drain_events().iter().any(|e| e["type"] == "error"));
    h.engine.command(Command::Action(Action::Settings));
    assert!(
        h.engine
            .drain_events()
            .iter()
            .any(|e| e["type"] == "settings")
    );
    assert!(!h.native.borrow().shortcuts);
    h.engine.command(Command::RetryNative);
    h.observe();
    assert_eq!(h.engine.status()["native_started"], true);
    assert!(h.native.borrow().capture_count > 0);
    assert_eq!(h.native.borrow().start_calls, 2);
    h.worker.borrow_mut().stopped = true;
    h.preparation.borrow_mut().stopped = true;
    assert!(h.engine.shutdown_step().unwrap());
}
#[test]
fn unavailable_factory_keeps_settings_data_and_owned_preview_without_modal_startup_error() {
    let mut config = Config::default();
    config.typo_suppression = false;
    config.typo_fixes = false;
    let native = native_state(&config, 0);
    let calls = Rc::new(RefCell::new(0usize));
    let attempts = calls.clone();
    let reason = "Wayland input method is not available; select the input method and retry.";
    let factory: NativeFactory = Box::new(move |_| {
        *attempts.borrow_mut() += 1;
        Err(anyhow!(reason))
    });
    let h = harness_native(config, None, native, Some(factory));
    let mut controller = Controller::with_engine(h.engine).unwrap();
    assert_eq!(controller.status()["native_available"], false);
    assert_eq!(controller.status()["native_started"], false);
    assert_eq!(controller.status()["state"], "error");
    assert_eq!(controller.status()["message"], reason);
    assert_eq!(controller.status()["native_status"]["message"], reason);
    assert_eq!(controller.status()["native_unavailable_reason"], reason);
    assert!(controller.native_event_source().is_none());
    assert!(
        !controller
            .present_native("missing", "hidden", false)
            .unwrap()
    );
    assert!(
        !controller
            .show_native_menu(vec![("settings".into(), "Settings".into(), true)])
            .unwrap()
    );
    controller.hide_native().unwrap();
    for _ in 0..3 {
        *h.time.borrow_mut() += Duration::from_millis(200);
        let events = controller.poll();
        assert!(!events.iter().any(|e| e["type"] == "error"));
    }
    assert_eq!(*calls.borrow(), 1);
    assert_eq!(h.native.borrow().capture_count, 0);
    for action in [
        Action::Force,
        Action::All,
        Action::Alternatives,
        Action::Synonyms,
    ] {
        controller.send(Command::Action(action)).unwrap();
    }
    controller.send(Command::Action(Action::Settings)).unwrap();
    controller.send(Command::Action(Action::Quit)).unwrap();
    controller.send(Command::HistoryInfo).unwrap();
    controller
        .send(Command::HistoryCounts { unlock: false })
        .unwrap();
    controller
        .send(Command::Statistics {
            period: "all".into(),
            group_by: "app".into(),
        })
        .unwrap();
    let events = controller.poll();
    for kind in [
        "settings",
        "quit",
        "history_info",
        "history_counts",
        "statistics",
    ] {
        assert!(events.iter().any(|e| e["type"] == kind));
    }
    assert_eq!(
        events
            .iter()
            .filter(|e| e["type"] == "action_result" && e["handled"] == false)
            .count(),
        4
    );
    assert_eq!(h.native.borrow().capture_count, 0);
    assert!(h.native.borrow().edits.is_empty());
    assert!(h.worker.borrow().submitted.is_empty());
    let mut updated = controller.config();
    updated.statistics_enabled = false;
    controller
        .apply_settings(
            SettingsDraft::from_configs(&controller.config(), &updated).unwrap(),
            false,
        )
        .unwrap();
    controller.poll();
    assert!(!controller.config().statistics_enabled);
    assert_eq!(*calls.borrow(), 2);
    assert_eq!(controller.status()["native_unavailable_reason"], reason);
    controller.send(Command::SuspendForPreview).unwrap();
    controller.poll();
    assert_eq!(controller.status()["preview_suspended"], true);
    let preview_worker = Rc::new(RefCell::new(WorkerState::default()));
    let mut preview = crate::preview::PreviewSession::with_worker(
        controller.config(),
        Box::new(Inference(preview_worker.clone())),
        Box::new(Time(h.time.clone())),
    )
    .unwrap();
    preview.set_owner_released(controller.status()["preview_suspended"].as_bool().unwrap());
    preview.update("Dear team", 9, 0).unwrap();
    *h.time.borrow_mut() += Duration::from_secs(1);
    preview.poll();
    assert_eq!(preview_worker.borrow().submitted.len(), 1);
    let options = preview_worker.borrow().submitted[0].3.clone();
    assert!(options.context.is_empty() && options.personalization.is_empty());
    preview_worker.borrow_mut().events.extend([
        WorkerEvent {
            id: 1,
            kind: "ready".into(),
            text: String::new(),
            final_: false,
            model_loaded: true,
            message: String::new(),
            metrics: None,
        },
        WorkerEvent {
            id: 1,
            kind: "result".into(),
            text: ", thank you".into(),
            final_: true,
            model_loaded: true,
            message: String::new(),
            metrics: None,
        },
    ]);
    assert_eq!(preview.poll()["suggestion"], ", thank you");
    assert_eq!(preview.accept_visible(true, ", thank you"), ", thank you");
    preview.update("Dear team, thank you", 20, 0).unwrap();
    assert_eq!(preview.poll()["accepted"], 1);
    preview_worker.borrow_mut().stopped = true;
    assert!(preview.close().unwrap());
    {
        let saved = locked(&h.storage);
        assert!(saved.records.is_empty() && saved.stats.is_empty());
    }
    assert_eq!(h.native.borrow().capture_count, 0);
    assert_eq!(*calls.borrow(), 2);
    assert!(!controller.shutdown().unwrap());
    h.worker.borrow_mut().stopped = true;
    h.preparation.borrow_mut().stopped = true;
    assert!(controller.shutdown().unwrap());
    assert_eq!(h.native.borrow().stop_calls, 0);
    assert_eq!(*calls.borrow(), 2);
}
#[test]
fn explicit_factory_retry_restores_retained_ui_binding_only_then_arms_real_hooks() {
    let mut config = Config::default();
    config.typo_suppression = false;
    config.typo_fixes = false;
    let native = native_state(&config, 1);
    let result = native.clone();
    let calls = Rc::new(RefCell::new(0usize));
    let attempts = calls.clone();
    let factory: NativeFactory = Box::new(move |_| {
        *attempts.borrow_mut() += 1;
        if *attempts.borrow() == 1 {
            Err(anyhow!("No supported native input service."))
        } else {
            Ok(Box::new(Native(result.clone())))
        }
    });
    let h = harness_native(config, None, native, Some(factory));
    let mut controller = Controller::with_engine(h.engine).unwrap();
    let (sender, receiver) = mpsc::channel();
    controller.bind_native_ui(Some(Arc::new(move |action| {
        let _ = sender.send(action);
    })));
    assert!(h.native.borrow().ui_callback.is_none());
    assert!(!controller.poll().iter().any(|e| e["type"] == "error"));
    assert_eq!(*calls.borrow(), 1);
    controller.send(Command::RetryNative).unwrap();
    controller.poll();
    assert_eq!(*calls.borrow(), 2);
    assert_eq!(controller.status()["native_available"], true);
    assert_eq!(controller.status()["native_started"], false);
    assert_eq!(h.native.borrow().capture_count, 0);
    assert!(!h.native.borrow().shortcuts);
    assert!(h.native.borrow().wake.is_some());
    h.native.borrow().ui_callback.clone().unwrap()("settings".into());
    assert_eq!(receiver.try_recv().unwrap(), "settings");
    assert!(
        !controller
            .present_native("missing", "hidden", false)
            .unwrap()
    );
    controller.send(Command::RetryNative).unwrap();
    controller.poll();
    assert_eq!(*calls.borrow(), 2);
    assert_eq!(controller.status()["native_started"], true);
    assert_eq!(controller.status()["native_unavailable_reason"], "");
    assert!(h.native.borrow().capture_count > 0);
    assert!(h.native.borrow().shortcuts);
    assert_eq!(h.native.borrow().start_calls, 2);
    assert_eq!(
        h.native.borrow().configured.global_enabled,
        controller.config().global_enabled
    );
    h.worker.borrow_mut().stopped = true;
    h.preparation.borrow_mut().stopped = true;
    assert!(controller.shutdown().unwrap());
    assert!(h.native.borrow().ui_callback.is_none());
    assert_eq!(h.native.borrow().stop_calls, 1);
}
#[test]
fn failed_policy_reconfiguration_never_reads_under_the_previous_policy() {
    let mut h = harness(Config::default(), None);
    h.native.borrow_mut().configure_failures = 2;
    h.engine
        .begin_config_apply(SettingsDraft::new(&h.engine.config).unwrap(), false, false)
        .unwrap();
    h.engine.tick();
    assert_eq!(h.engine.status()["state"], "error");
    assert_eq!(h.native.borrow().capture_count, 0);
    assert!(!h.native.borrow().shortcuts);
    h.engine.command(Command::RetryNative);
    h.observe();
    assert!(h.native.borrow().capture_count > 0);
}

fn receive_config(controller: &Controller, pending: &PendingConfigApply) -> ConfigApplyReceipt {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        controller.poll();
        if let Some(receipt) = pending.try_recv().unwrap() {
            return receipt;
        }
        assert!(
            Instant::now() < deadline,
            "configuration receipt did not arrive"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

fn wait_validation(controller: &Controller, worker: &Rc<RefCell<WorkerState>>, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while worker.borrow().validation_configs.len() < count {
        controller.poll();
        assert!(Instant::now() < deadline, "fresh validation did not begin");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn loopback_configuration_waits_for_retirement_and_saves_without_server_validation() {
    for backend in ["ollama", "openai"] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.json");
        let mut h = harness(
            Config {
                global_enabled: false,
                ..Config::default()
            },
            None,
        );
        h.engine.readers = Box::new(PersistedServices(path.clone()));
        let controller = Controller::with_engine(h.engine).unwrap();
        for (endpoint, model) in [
            ("http://127.0.0.1:9", "unavailable-first"),
            ("http://127.0.0.1:10", "unavailable-second"),
        ] {
            let before = controller.config();
            h.worker.borrow_mut().hold_release = true;
            let mut draft = SettingsDraft::new(&before).unwrap();
            draft.set("backend", json!(backend)).unwrap();
            draft.set("endpoint", json!(endpoint)).unwrap();
            draft.set("model", json!(model)).unwrap();
            let pending = controller.apply_settings(draft, true).unwrap();
            controller.poll();
            assert!(pending.try_recv().unwrap().is_none());
            assert_eq!(controller.config(), before);
            h.worker.borrow_mut().hold_release = false;
            let ConfigApplyReceipt::Saved { config } = receive_config(&controller, &pending)
            else {
                panic!("loopback settings must save without a server");
            };
            assert_eq!(config.backend, backend);
            assert_eq!(config.endpoint, endpoint);
            assert_eq!(config.model, model);
            assert_eq!(
                serde_json::from_slice::<Config>(&std::fs::read(&path).unwrap()).unwrap(),
                config
            );
            assert!(h.worker.borrow().validation_configs.is_empty());
            assert_eq!(h.worker.borrow().prepared, 0);
            assert!(h.worker.borrow().submitted.is_empty());
            assert!(pending.try_recv().is_err());
        }
    }
}

#[test]
fn ordinary_model_intent_supersedes_pending_work_before_equal_or_invalid_exit() {
    for replacement in [json!("auto"), json!(false)] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.json");
        let mut h = harness(
            Config {
                model_id: String::new(),
                model_path: "/owned/custom.gguf".into(),
                ..Config::default()
            },
            None,
        );
        h.engine.readers = Box::new(PersistedServices(path.clone()));
        h.worker.borrow_mut().validation_enabled = true;
        let controller = Controller::with_engine(h.engine).unwrap();
        let baseline = controller.config();
        let save = controller
            .apply_settings(SettingsDraft::new(&baseline).unwrap(), true)
            .unwrap();
        assert!(matches!(
            save.try_recv().unwrap(),
            Some(ConfigApplyReceipt::Saved { .. })
        ));
        let mut first = SettingsDraft::new(&baseline).unwrap();
        first.set("acceleration", json!("cpu")).unwrap();
        let pending = controller.apply_settings(first, true).unwrap();
        wait_validation(&controller, &h.worker, 1);
        let mut latest = SettingsDraft::new(&controller.config()).unwrap();
        latest.set("acceleration", replacement.clone()).unwrap();
        let latest = controller.apply_settings(latest, true).unwrap();
        assert!(matches!(
            pending.try_recv().unwrap(),
            Some(ConfigApplyReceipt::Superseded)
        ));
        assert!(pending.try_recv().is_err());
        match latest.try_recv().unwrap().unwrap() {
            ConfigApplyReceipt::Saved { config } => {
                assert_eq!(replacement, json!("auto"));
                assert_eq!(config, baseline);
            }
            ConfigApplyReceipt::Failed {
                stage: ConfigApplyStage::Validation,
                ..
            } => {
                assert_eq!(replacement, json!(false));
            }
            other => panic!("unexpected newer-intent receipt: {other:?}"),
        }
        h.worker.borrow_mut().events.extend([
            WorkerEvent::new("prepared", 10001),
            WorkerEvent::new("done", 10001),
        ]);
        controller.poll();
        assert_eq!(controller.config(), baseline);
        assert_eq!(
            serde_json::from_slice::<Config>(&std::fs::read(path).unwrap()).unwrap(),
            baseline
        );
        assert_eq!(h.worker.borrow().validation_configs.len(), 1);
    }
}

#[test]
fn deletion_during_model_validation_suppresses_only_the_exact_retained_scope() {
    for save_unrelated in [false, true] {
        for (app, host, matches_scope) in [
            (Some("writer"), None, true),
            (None, Some("EXAMPLE.test."), true),
            (None, Some("child.example.test"), false),
        ] {
            let mut h = harness(
                Config {
                    record_history: true,
                    record_unaccepted: true,
                    ..Config::default()
                },
                None,
            );
            h.native.borrow_mut().snapshot.as_mut().unwrap().domain = "example.test".into();
            h.observe();
            h.worker.borrow_mut().validation_enabled = true;
            let controller = Controller::with_engine(h.engine).unwrap();
            let pending = controller
                .select_model("/owned/pending.gguf".into(), "writing".into(), None)
                .unwrap();
            wait_validation(&controller, &h.worker, 1);
            if save_unrelated {
                let mut draft = SettingsDraft::new(&controller.config()).unwrap();
                draft
                    .set("custom_instructions", json!("  exact e\u{301}\n  "))
                    .unwrap();
                let saved = controller.apply_settings(draft, true).unwrap();
                assert!(matches!(
                    saved.try_recv().unwrap(),
                    Some(ConfigApplyReceipt::Saved { .. })
                ));
            }
            controller
                .send(Command::DeleteHistory {
                    app: app.map(str::to_owned),
                    domain: host.map(str::to_owned),
                })
                .unwrap();
            controller.poll();
            assert!(matches!(
                pending.try_recv().unwrap(),
                Some(ConfigApplyReceipt::Cancelled)
            ));
            let writes = locked(&h.storage).recorded_ids.len();
            let captures = h.native.borrow().capture_count;
            *h.time.borrow_mut() += Duration::from_millis(101);
            controller.poll();
            assert!(h.native.borrow().capture_count > captures);
            controller.send(Command::Pause { minutes: 1 }).unwrap();
            controller.poll();
            let new_writes = locked(&h.storage).recorded_ids.len() - writes;
            assert_eq!(new_writes, usize::from(!matches_scope));
        }
    }
}

#[test]
fn retention_after_pending_model_validation_suppresses_unchanged_session() {
    for complete in [false, true] {
        let mut h = harness(
            Config {
                record_history: true,
                record_unaccepted: true,
                ..Config::default()
            },
            None,
        );
        h.offer(" ready");
        h.drawn(" ready", "completion");
        h.engine.command(Command::Action(Action::All));
        h.engine.tick();
        let id = locked(&h.storage).recorded_ids.last().unwrap().clone();
        let writes = locked(&h.storage).recorded_ids.len();
        locked(&h.storage).retention_ids.push(id);
        h.worker.borrow_mut().validation_enabled = true;
        let controller = Controller::with_engine(h.engine).unwrap();
        let pending = controller
            .select_model("/owned/pending.gguf".into(), "writing".into(), None)
            .unwrap();
        wait_validation(&controller, &h.worker, 1);
        let mut draft = SettingsDraft::new(&controller.config()).unwrap();
        draft.set("history_retention_days", json!(1)).unwrap();
        let applied = controller.apply_settings(draft, false).unwrap();
        assert!(matches!(
            applied.try_recv().unwrap(),
            Some(ConfigApplyReceipt::Applied { .. })
        ));
        if complete {
            h.worker.borrow_mut().events.extend([
                WorkerEvent::new("prepared", 10001),
                WorkerEvent::new("done", 10001),
            ]);
            assert!(matches!(
                receive_config(&controller, &pending),
                ConfigApplyReceipt::Saved { .. }
            ));
        } else {
            controller
                .cancel_config_apply(pending.operation_id())
                .unwrap();
            controller.poll();
        }
        *h.time.borrow_mut() += Duration::from_millis(101);
        controller.poll();
        controller.send(Command::Pause { minutes: 1 }).unwrap();
        controller.poll();
        assert_eq!(locked(&h.storage).retention_calls, 1);
        assert_eq!(locked(&h.storage).recorded_ids.len(), writes);
    }
}

#[test]
fn unchanged_explicit_save_reports_persistence_failure_exactly_once() {
    let root = tempfile::tempdir().unwrap();
    let blocker = root.path().join("not-a-directory");
    std::fs::write(&blocker, b"owned fixture").unwrap();
    let mut h = harness(Config::default(), None);
    h.engine.readers = Box::new(PersistedServices(blocker.join("config.json")));
    let controller = Controller::with_engine(h.engine).unwrap();
    let baseline = controller.config();
    let pending = controller
        .apply_settings(SettingsDraft::new(&baseline).unwrap(), true)
        .unwrap();
    assert!(matches!(
        pending.try_recv().unwrap(),
        Some(ConfigApplyReceipt::Failed {
            stage: ConfigApplyStage::Persistence,
            ..
        })
    ));
    assert_eq!(controller.config(), baseline);
    assert!(pending.try_recv().is_err());
    controller
        .cancel_config_apply(pending.operation_id())
        .unwrap();
    assert!(
        controller
            .poll()
            .iter()
            .all(|event| event["type"] != "error")
    );
}

#[test]
fn model_validation_owns_worker_without_capture_and_rebases_unrelated_save() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config.json");
    let mut h = harness(Config::default(), None);
    h.engine.readers = Box::new(PersistedServices(path.clone()));
    h.worker.borrow_mut().validation_enabled = true;
    let controller = Controller::with_engine(h.engine).unwrap();
    let pending = controller
        .select_model(
            "/owned/custom-model.gguf".into(),
            "continuation".into(),
            None,
        )
        .unwrap();
    wait_validation(&controller, &h.worker, 1);
    assert!(!path.exists());
    assert!(h.worker.borrow().submitted.is_empty());
    assert!(h.worker.borrow().proceeds.is_empty());
    assert_eq!(h.native.borrow().capture_count, 0);
    let mut edit = SettingsDraft::new(&controller.config()).unwrap();
    edit.set(
        "custom_instructions",
        json!("  português e\u{301}\nexact bytes  "),
    )
    .unwrap();
    let independent = controller.apply_settings(edit, true).unwrap();
    assert!(matches!(
        independent.try_recv().unwrap(),
        Some(ConfigApplyReceipt::Saved { .. })
    ));
    h.worker.borrow_mut().events.extend([
        WorkerEvent::new("prepared", 10001),
        WorkerEvent::new("done", 10001),
    ]);
    let ConfigApplyReceipt::Saved { config } = receive_config(&controller, &pending) else {
        panic!("expected saved model");
    };
    assert_eq!(config.model_path, "/owned/custom-model.gguf");
    assert_eq!(
        config.custom_instructions,
        "  português e\u{301}\nexact bytes  "
    );
    assert_eq!(
        serde_json::from_slice::<Config>(&std::fs::read(path).unwrap()).unwrap(),
        config
    );
    assert_eq!(h.worker.borrow().validation_configs.len(), 1);
    assert!(pending.try_recv().is_err());
}

#[test]
fn superseded_cancelled_and_stopped_operations_ignore_late_validation_events() {
    let h = harness(Config::default(), None);
    h.worker.borrow_mut().validation_enabled = true;
    let mut controller = Controller::with_engine(h.engine).unwrap();
    let original = controller.config();
    let first = controller
        .select_model("/owned/first.gguf".into(), "continuation".into(), None)
        .unwrap();
    wait_validation(&controller, &h.worker, 1);
    let second = controller
        .select_model("/owned/second.gguf".into(), "continuation".into(), None)
        .unwrap();
    assert!(matches!(
        first.try_recv().unwrap(),
        Some(ConfigApplyReceipt::Superseded)
    ));
    h.worker.borrow_mut().events.extend([
        WorkerEvent::new("prepared", 10001),
        WorkerEvent::new("done", 10001),
    ]);
    wait_validation(&controller, &h.worker, 2);
    controller.poll();
    assert!(second.try_recv().unwrap().is_none());
    assert_eq!(controller.config(), original);
    controller
        .cancel_config_apply(first.operation_id())
        .unwrap();
    assert!(second.try_recv().unwrap().is_none());
    controller
        .cancel_config_apply(second.operation_id())
        .unwrap();
    assert!(matches!(
        second.try_recv().unwrap(),
        Some(ConfigApplyReceipt::Cancelled)
    ));
    assert!(second.try_recv().is_err());
    let third = controller
        .select_model("/owned/third.gguf".into(), "continuation".into(), None)
        .unwrap();
    let _ = controller.shutdown().unwrap();
    assert!(matches!(
        third.try_recv().unwrap(),
        Some(ConfigApplyReceipt::Stopped)
    ));
    assert_eq!(controller.config(), original);
}

#[test]
fn ordinary_zero_prepare_and_done_without_prepared_never_validate_a_model() {
    for fresh_supported in [false, true] {
        let h = harness(Config::default(), None);
        h.worker.borrow_mut().validation_enabled = fresh_supported;
        let controller = Controller::with_engine(h.engine).unwrap();
        let original = controller.config();
        let pending = controller
            .select_model("/owned/rejected.gguf".into(), "continuation".into(), None)
            .unwrap();
        if fresh_supported {
            wait_validation(&controller, &h.worker, 1);
            h.worker
                .borrow_mut()
                .events
                .push(WorkerEvent::new("done", 10001));
        }
        assert!(matches!(
            receive_config(&controller, &pending),
            ConfigApplyReceipt::Failed {
                stage: ConfigApplyStage::Preparation,
                ..
            }
        ));
        assert_eq!(controller.config(), original);
        assert_eq!(h.worker.borrow().prepared, 0);
    }
}

#[test]
fn identical_model_selection_revalidates_and_catalogue_mismatch_never_prepares() {
    let root = tempfile::tempdir().unwrap();
    let bad = root.path().join("mismatch.gguf");
    std::fs::write(&bad, b"not catalogue bytes").unwrap();
    let config = Config {
        model_id: String::new(),
        model_path: "/owned/same.gguf".into(),
        ..Config::default()
    };
    let h = harness(config.clone(), None);
    h.worker.borrow_mut().validation_enabled = true;
    h.worker.borrow_mut().validation_auto = true;
    let controller = Controller::with_engine(h.engine).unwrap();
    let same = controller
        .select_model(config.model_path.clone(), config.prompt_style.clone(), None)
        .unwrap();
    assert!(matches!(
        receive_config(&controller, &same),
        ConfigApplyReceipt::Saved { .. }
    ));
    assert_eq!(h.worker.borrow().validation_configs.len(), 1);
    let mismatch = controller
        .select_model(
            bad.to_string_lossy().into_owned(),
            "writing".into(),
            Some("tiny".into()),
        )
        .unwrap();
    assert!(matches!(
        receive_config(&controller, &mismatch),
        ConfigApplyReceipt::Failed {
            stage: ConfigApplyStage::Integrity,
            ..
        }
    ));
    assert_eq!(h.worker.borrow().validation_configs.len(), 1);
    assert_eq!(controller.config().model_path, config.model_path);
}

#[test]
fn preview_ownership_refuses_model_selection_and_spelling_policy_is_exact() {
    let state = Arc::new(Mutex::new(SpellState::default()));
    let config = Config {
        spelling_language: "pt-BR".into(),
        ..Config::default()
    };
    let h = harness(config, Some(Arc::new(Dictionary(state.clone()))));
    assert_eq!(locked(&state).language, "pt-BR");
    let controller = Controller::with_engine(h.engine).unwrap();
    controller.send(Command::SuspendForPreview).unwrap();
    controller.poll();
    let pending = controller
        .select_model("/owned/model.gguf".into(), "writing".into(), None)
        .unwrap();
    assert!(matches!(
        pending.try_recv().unwrap(),
        Some(ConfigApplyReceipt::Failed {
            stage: ConfigApplyStage::Ownership,
            ..
        })
    ));
    let mut draft = SettingsDraft::new(&controller.config()).unwrap();
    draft.set("spelling_language", json!("pt-PT")).unwrap();
    assert!(matches!(
        controller
            .apply_settings(draft, false)
            .unwrap()
            .try_recv()
            .unwrap(),
        Some(ConfigApplyReceipt::Applied { .. })
    ));
    assert_eq!(locked(&state).language, "pt-PT");
    assert!(h.worker.borrow().validation_configs.is_empty());
}

#[test]
fn failed_regional_policy_save_preserves_committed_dictionary_and_configuration() {
    let root = tempfile::tempdir().unwrap();
    let blocker = root.path().join("not-a-directory");
    std::fs::write(&blocker, b"owned fixture").unwrap();
    let state = Arc::new(Mutex::new(SpellState::default()));
    let mut h = harness(
        Config {
            spelling_language: "pt-BR".into(),
            typo_fixes: true,
            ..Config::default()
        },
        Some(Arc::new(Dictionary(state.clone()))),
    );
    h.engine.readers = Box::new(PersistedServices(blocker.join("config.json")));
    let controller = Controller::with_engine(h.engine).unwrap();
    let before = controller.config();
    let mut draft = SettingsDraft::new(&before).unwrap();
    draft.set("spelling_language", json!("pt-PT")).unwrap();
    let pending = controller.apply_settings(draft, true).unwrap();
    assert!(matches!(
        pending.try_recv().unwrap(),
        Some(ConfigApplyReceipt::Failed {
            stage: ConfigApplyStage::Persistence,
            ..
        })
    ));
    assert_eq!(controller.config(), before);
    assert_eq!(locked(&state).language, "pt-BR");
    assert_eq!(locked(&state).close_calls, 0);
}

#[test]
fn invalid_domain_deletion_has_no_side_effect_and_unicode_domain_is_canonical() {
    let h = harness(Config::default(), None);
    let controller = Controller::with_engine(h.engine).unwrap();
    controller
        .send(Command::DeleteHistory {
            app: None,
            domain: Some("https://example.test/path".into()),
        })
        .unwrap();
    let invalid = controller.poll();
    assert!(invalid.iter().any(|event| event["type"] == "error"));
    assert_eq!(locked(&h.storage).deletes, 0);
    assert_eq!(h.worker.borrow().released, 0);
    controller
        .send(Command::DeleteHistory {
            app: None,
            domain: Some("BÜCHER.example.".into()),
        })
        .unwrap();
    let deleted = controller
        .poll()
        .into_iter()
        .find(|event| event["type"] == "history_deleted")
        .unwrap();
    assert_eq!(deleted["domain"], "xn--bcher-kva.example");
    assert_eq!(locked(&h.storage).deletes, 1);
}

#[test]
fn metadata_only_wake_preserves_native_input_time_and_unknown_is_not_zero() {
    for observed_input in [false, true] {
        let mut h = harness(Config::default(), None);
        let input_at = h.engine.now();
        if observed_input {
            h.native.borrow_mut().input_at = Some(input_at);
        }
        h.elapse(7);
        let wake = h.native.borrow().wake.clone().unwrap();
        wake();
        h.elapse(4);
        h.force();
        let controller = Controller::with_engine(h.engine).unwrap();
        let snapshot = controller.diagnostics();
        let trace = snapshot.traces.last().unwrap();
        assert_eq!(trace.input_wait_us, observed_input.then_some(11000));
    }
}

#[test]
fn native_confirmation_finalizes_original_trace_after_view_replacement() {
    let mut h = harness(
        Config {
            trailing_space: false,
            ..Config::default()
        },
        None,
    );
    let (before, receipt) = client_offer(&mut h);
    let trace_id = h.engine.diagnostic_traces[PresentationLane::Inline as usize].unwrap();
    let accepted_at = h.engine.now();
    h.engine.clear(false, true);
    h.offer(" elsewhere");
    let replacement = h.engine.diagnostic_traces[PresentationLane::Inline as usize].unwrap();
    assert_ne!(trace_id, replacement);
    let after = field("The update is ready");
    h.native.borrow_mut().host_events.push(client_applied(
        &before,
        &after,
        &receipt,
        accepted_at,
    ));
    h.engine.consume_host_events();
    let controller = Controller::with_engine(h.engine).unwrap();
    let snapshot = controller.diagnostics();
    assert_eq!(
        snapshot
            .traces
            .iter()
            .find(|trace| trace.trace_id == trace_id)
            .unwrap()
            .outcome,
        Some(crate::diagnostics::Outcome::Accepted)
    );
    assert_eq!(
        snapshot
            .traces
            .iter()
            .find(|trace| trace.trace_id == replacement)
            .unwrap()
            .outcome,
        None
    );
}

#[test]
fn ready_turn_retains_standalone_preparation_causes_without_capture() {
    let h = harness(Config::default(), None);
    let now = h.engine.now();
    for (index, reason) in [
        crate::diagnostics::TerminalReason::Completed,
        crate::diagnostics::TerminalReason::Failed,
        crate::diagnostics::TerminalReason::Released,
    ]
    .into_iter()
    .enumerate()
    {
        h.worker
            .borrow_mut()
            .terminal_reports
            .push_back(TerminalReport {
                request_id: index as u64 + 1,
                preparing: true,
                metrics: None,
                cancelled: reason == crate::diagnostics::TerminalReason::Released,
                failed: reason == crate::diagnostics::TerminalReason::Failed,
                reason,
                submitted: now,
                ready: None,
                proceed: None,
                first_result: None,
                terminal: now + Duration::from_micros(23),
            });
    }
    let controller = Controller::with_engine(h.engine).unwrap();
    controller.engine.borrow().wake.signal();
    controller.poll_ready();
    assert_eq!(h.native.borrow().capture_count, 0);
    let snapshot = controller.diagnostics();
    assert!(snapshot.traces.is_empty());
    assert_eq!(snapshot.preparations.len(), 3);
    assert_eq!(snapshot.unmatched_reports, 0);
    assert_eq!(snapshot.preparations[0].terminal_us, Some(23));
    assert!(snapshot.preparations[1].failed);
    assert!(snapshot.preparations[2].cancelled);
}

#[test]
fn publication_receipt_is_not_paint_and_old_lane_view_cannot_paint_replacement() {
    let mut h = harness(Config::default(), None);
    h.force();
    h.prepared();
    h.response("ready", "", false);
    h.response("result", " ready", false);
    let offered = h
        .engine
        .drain_events()
        .into_iter()
        .filter(|event| event["type"] == "suggestion")
        .last()
        .unwrap();
    h.acknowledge_offer(&offered);
    let controller = Controller::with_engine(h.engine).unwrap();
    let trace = offered["diagnostic"]["trace_id"].as_u64().unwrap();
    let view = offered["diagnostic"]["view_serial"].as_u64().unwrap();
    assert!(
        controller
            .diagnostics()
            .traces
            .iter()
            .find(|item| item.trace_id == trace)
            .unwrap()
            .first_draw_us
            .is_none()
    );
    let reporter = controller.paint_reporter();
    reporter(PaintObservation {
        trace_id: trace,
        lane: PresentationLane::Chooser,
        view_serial: view,
        painted_at: *h.time.borrow(),
    });
    assert!(
        controller
            .diagnostics()
            .traces
            .iter()
            .find(|item| item.trace_id == trace)
            .unwrap()
            .first_draw_us
            .is_none()
    );
    let notification = h.native.borrow().wake.clone().unwrap();
    notification();
    reporter(PaintObservation {
        trace_id: trace,
        lane: PresentationLane::Inline,
        view_serial: view,
        painted_at: *h.time.borrow(),
    });
    assert!(
        controller
            .diagnostics()
            .traces
            .iter()
            .find(|item| item.trace_id == trace)
            .unwrap()
            .first_draw_us
            .is_none()
    );
    assert_eq!(controller.diagnostics().rejected_draws, 2);
}

#[test]
fn history_use_does_not_imply_recording_and_source_denials_are_independent() {
    let config = Config {
        use_history: true,
        record_history: false,
        screen_context: true,
        clipboard_context: true,
        screenshot_context: false,
        screenshot_appearance: true,
        ..Config::default()
    };
    let h = harness(config, None);
    let controller = Controller::with_engine(h.engine).unwrap();
    let mut draft = SettingsDraft::new(&controller.config()).unwrap();
    draft.set("app_rules", json!({"app:writer":{"screen_context":false,"clipboard_context":false,"screenshot_context":true}})).unwrap();
    let pending = controller.apply_settings(draft, false).unwrap();
    assert!(matches!(
        pending.try_recv().unwrap(),
        Some(ConfigApplyReceipt::Applied { .. })
    ));
    controller.send(Command::Action(Action::Force)).unwrap();
    controller.poll();
    let request = h.preparation.borrow_mut().pending.take().unwrap();
    assert!(!request.config.screen_context);
    assert!(!request.config.clipboard_context);
    assert!(!request.config.screenshot_context);
    assert!(request.config.screenshot_appearance);
    assert!(request.config.use_history);
    assert!(!request.config.record_history);
    controller.send(Command::HistoryInfo).unwrap();
    assert!(
        controller
            .poll()
            .iter()
            .any(|event| event["type"] == "history_info" && event["result"]["count"] == 0)
    );
}

#[test]
fn model_save_failure_retires_prepared_owner_without_installing_candidate() {
    let root = tempfile::tempdir().unwrap();
    let blocker = root.path().join("not-directory");
    std::fs::write(&blocker, b"owned fixture").unwrap();
    let mut h = harness(Config::default(), None);
    h.engine.readers = Box::new(PersistedServices(blocker.join("settings.json")));
    h.worker.borrow_mut().validation_enabled = true;
    h.worker.borrow_mut().validation_auto = true;
    let controller = Controller::with_engine(h.engine).unwrap();
    let before = controller.config();
    let pending = controller
        .select_model("/owned/prepared.gguf".into(), "continuation".into(), None)
        .unwrap();
    assert!(matches!(
        receive_config(&controller, &pending),
        ConfigApplyReceipt::Failed {
            stage: ConfigApplyStage::Persistence,
            ..
        }
    ));
    assert_eq!(controller.config(), before);
    assert_eq!(h.worker.borrow().validation_configs.len(), 1);
    assert!(h.worker.borrow().released >= 2);
    assert!(h.worker.borrow().submitted.is_empty());
    assert!(!blocker.join("settings.json").exists());
}

#[test]
fn retention_zero_does_nothing_and_deleted_session_cannot_requeue_itself() {
    let config = Config {
        record_history: true,
        record_unaccepted: true,
        ..Config::default()
    };
    let mut h = harness(config, None);
    h.offer(" ready");
    h.drawn(" ready", "completion");
    h.engine.command(Command::Action(Action::All));
    h.engine.tick();
    assert_eq!(locked(&h.storage).retention_calls, 0);
    let id = locked(&h.storage).recorded_ids.last().unwrap().clone();
    let writes = locked(&h.storage).recorded_ids.len();
    let statistics = locked(&h.storage).stats.len();
    locked(&h.storage).retention_ids.push(id);
    let controller = Controller::with_engine(h.engine).unwrap();
    let mut draft = SettingsDraft::new(&controller.config()).unwrap();
    draft.set("history_retention_days", json!(1)).unwrap();
    assert!(matches!(
        controller
            .apply_settings(draft, false)
            .unwrap()
            .try_recv()
            .unwrap(),
        Some(ConfigApplyReceipt::Applied { .. })
    ));
    let events = controller.poll();
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "history_retained" && event["deleted_count"] == 1)
    );
    controller.send(Command::Pause { minutes: 1 }).unwrap();
    controller.poll();
    assert_eq!(locked(&h.storage).retention_calls, 1);
    assert_eq!(locked(&h.storage).recorded_ids.len(), writes);
    assert_eq!(locked(&h.storage).stats.len(), statistics);
}

#[test]
fn retained_ghost_and_alternative_work_have_independent_diagnostic_lanes() {
    let config = Config {
        alternatives_enabled: true,
        ..Config::default()
    };
    let mut h = harness(config, None);
    h.offer(" ready tomorrow");
    h.drawn(" ready tomorrow", "completion");
    h.type_text("The update ready", 10);
    h.drawn(" tomorrow", "completion");
    h.engine.command(Command::Action(Action::Alternatives));
    h.engine.tick();
    h.prepared();
    h.response("ready", "", false);
    h.response("result", "tomorrow\nsoon", true);
    let controller = Controller::with_engine(h.engine).unwrap();
    let snapshot = controller.diagnostics();
    assert!(
        snapshot
            .traces
            .iter()
            .any(|trace| trace.kind == WorkKind::RetainedGhost
                && trace.lane == PresentationLane::Inline
                && trace.request_id.is_none())
    );
    assert!(
        snapshot
            .traces
            .iter()
            .any(|trace| trace.kind == WorkKind::Alternative
                && trace.lane == PresentationLane::Chooser
                && trace.request_id == Some(2))
    );
    assert!(
        snapshot
            .traces
            .iter()
            .any(|trace| trace.kind == WorkKind::Generated && trace.request_id == Some(1))
    );
}

#[test]
fn identical_pending_publication_preserves_its_receipt_until_final_and_done() {
    let mut h = harness(Config::default(), None);
    h.force();
    h.prepared();
    h.response("ready", "", false);
    h.response("result", " ready tomorrow", false);
    let offered = h
        .engine
        .drain_events()
        .into_iter()
        .find(|event| event["type"] == "suggestion")
        .unwrap();
    // Both repeated streaming output and finalization must retain this
    // exact publication even before the overlay acknowledges its receipt.
    h.response("result", " ready tomorrow", false);
    h.response("result", " ready tomorrow", true);
    h.response("done", "", false);
    assert!(
        h.engine
            .drain_events()
            .iter()
            .all(|event| event["type"] != "suggestion")
    );
    h.acknowledge_offer(&offered);
    h.engine.command(Command::Action(Action::All));
    assert_eq!(
        h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
        "The update ready tomorrow"
    );
}

#[test]
fn generated_final_space_refreshes_payload_once_before_native_acknowledgment() {
    let mut h = harness(
        Config {
            trailing_space: false,
            ..Config::default()
        },
        None,
    );
    h.force();
    h.prepared();
    h.response("ready", "", false);
    h.response("result", " ready tomorrow", false);
    let original = h
        .engine
        .drain_events()
        .into_iter()
        .find(|event| event["type"] == "suggestion")
        .unwrap();
    h.acknowledge_offer(&original);
    h.response("result", " ready tomorrow ", false);
    h.response("result", " ready tomorrow ", true);
    h.response("done", "", false);
    let publications: Vec<_> = h
        .engine
        .drain_events()
        .into_iter()
        .filter(|event| event["type"] == "suggestion")
        .collect();
    assert_eq!(publications.len(), 1);
    let final_offer = &publications[0];
    assert_eq!(final_offer["text"], " ready tomorrow ");
    assert_eq!(final_offer["key"], original["key"]);
    assert_eq!(final_offer["authority"], original["authority"]);
    assert_ne!(final_offer["revision"], original["revision"]);
    h.acknowledge_offer(&original);
    h.engine.command(Command::Action(Action::All));
    assert_eq!(
        h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
        "The update"
    );
    h.acknowledge_offer(final_offer);
    h.engine.command(Command::Action(Action::All));
    assert_eq!(
        h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
        "The update ready tomorrow"
    );
}

#[test]
fn identical_final_preserves_current_cropped_ack_without_republication() {
    let mut h = harness(Config::default(), None);
    h.force();
    h.prepared();
    h.response("ready", "", false);
    h.response("result", " ready tomorrow", false);
    h.drawn(" ready", "completion");
    h.engine.drain_events();
    h.response("result", " ready tomorrow", true);
    assert!(
        h.engine
            .drain_events()
            .iter()
            .all(|event| event["type"] != "suggestion")
    );
    h.engine.command(Command::Action(Action::All));
    assert_eq!(
        h.native.borrow().snapshot.as_ref().unwrap().text.as_ref(),
        "The update ready "
    );
}

#[test]
fn disabling_retention_cancels_pending_release_without_deleting() {
    let config = Config {
        history_retention_days: 1,
        ..Config::default()
    };
    let h = harness(config, None);
    h.worker.borrow_mut().hold_release = true;
    let controller = Controller::with_engine(h.engine).unwrap();
    controller.poll();
    assert_eq!(locked(&h.storage).retention_calls, 0);
    assert_eq!(h.native.borrow().capture_count, 0);
    let mut draft = SettingsDraft::new(&controller.config()).unwrap();
    draft.set("history_retention_days", json!(0)).unwrap();
    assert!(matches!(
        controller
            .apply_settings(draft, false)
            .unwrap()
            .try_recv()
            .unwrap(),
        Some(ConfigApplyReceipt::Applied { .. })
    ));
    h.worker.borrow_mut().hold_release = false;
    controller.poll();
    assert_eq!(locked(&h.storage).retention_calls, 0);
}

#[test]
fn unavailable_browser_domain_denies_scoped_sources_and_instruction_generation() {
    let mut config = Config {
        use_history: true,
        record_history: true,
        clipboard_context: true,
        ..Config::default()
    };
    config.app_rules.insert(
        "domain:private.test".into(),
        BTreeMap::from([
            ("use_history".into(), json!(false)),
            ("record_history".into(), json!(false)),
            ("clipboard_context".into(), json!(false)),
            (
                "custom_instructions".into(),
                json!("Private-site instruction"),
            ),
        ]),
    );
    let h = harness(config, None);
    {
        let mut native = h.native.borrow_mut();
        let snapshot = native.snapshot.as_mut().unwrap();
        snapshot.app_id = "custom-browser-app".into();
        let metadata = Foreground {
            app_id: snapshot.app_id.clone(),
            executable: "chrome".into(),
            window_id: snapshot.window_id.clone(),
            window_pid: snapshot.window_pid,
            ..Default::default()
        };
        native.metadata = Some(metadata);
    }
    let controller = Controller::with_engine(h.engine).unwrap();
    controller.send(Command::Action(Action::Force)).unwrap();
    controller.poll();
    let status = controller.status();
    assert_eq!(status["current_browser"], true);
    assert_eq!(status["current_domain_available"], false);
    assert_eq!(
        status["current_preferences"]["use_history"]["origin"],
        "domain_unavailable"
    );
    assert_eq!(
        status["current_preferences"]["record_history"]["value"],
        false
    );
    assert_eq!(
        status["current_preferences"]["clipboard_context"]["value"],
        false
    );
    assert!(h.preparation.borrow().pending.is_none());
    assert!(h.worker.borrow().submitted.is_empty());
    assert!(
        controller
            .diagnostics()
            .traces
            .iter()
            .any(|trace| trace.outcome == Some(crate::diagnostics::Outcome::PrivacyDenied))
    );
}

#[test]
fn invalid_new_model_intent_supersedes_inflight_selection() {
    let h = harness(Config::default(), None);
    h.worker.borrow_mut().validation_enabled = true;
    let controller = Controller::with_engine(h.engine).unwrap();
    let before = controller.config();
    let pending = controller
        .select_model("/owned/first.gguf".into(), "continuation".into(), None)
        .unwrap();
    wait_validation(&controller, &h.worker, 1);
    let invalid = controller
        .select_model("/owned/second.gguf".into(), "not-a-template".into(), None)
        .unwrap();
    assert!(matches!(
        pending.try_recv().unwrap(),
        Some(ConfigApplyReceipt::Superseded)
    ));
    assert!(matches!(
        invalid.try_recv().unwrap(),
        Some(ConfigApplyReceipt::Failed {
            stage: ConfigApplyStage::Validation,
            ..
        })
    ));
    h.worker.borrow_mut().events.extend([
        WorkerEvent::new("prepared", 10001),
        WorkerEvent::new("done", 10001),
    ]);
    controller.poll();
    assert_eq!(controller.config(), before);
}
