//! Main-thread native controller. Hooks only claim cached presentations and enqueue
//! transactions; model evaluation and optional-data preparation have owned workers.
use crate::{
    config::{self, Config},
    core::{self, Authority, Snapshot, SnapshotKey, SuggestionState},
    features, models,
    platform::{self, Action, EditOutcome, NativeBridge},
    process_client::WorkerClient,
    providers::GenerationOptions,
    spelling::{SpellingResult, SpellingService},
    storage::HistoryStore,
    system,
    worker::WorkerEvent,
};
use anyhow::{Result, anyhow, ensure};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use unicode_normalization::UnicodeNormalization;

mod config_apply;
mod native_client;
mod preparer;
mod whatsapp_diag;
mod writing_review;
use crate::config::ScopedPreference;
pub use crate::diagnostics::PresentationLane;
use crate::diagnostics::{
    CaptureTiming, DiagnosticBook, DiagnosticSnapshot, Outcome, Stage, TerminalReport, WorkKind,
};
use crate::process_client::ReleaseTicket;
use crate::ui::settings::SettingsDraft;
pub use config_apply::{
    ConfigApplyReceipt, ConfigApplyStage, ConfigOperationId, PendingConfigApply,
};
pub use preparer::{
    AsyncPreparer, BackgroundReaders, ContextAttachmentOutcome, ContextCollectorOutcome,
    ContextPreparation, ContextPreparationDiagnostic, ContextUpdate, NativeBackgroundReaders,
    Preparation, Prepared, Preparer,
};
use whatsapp_diag::{
    DiagnosticMode, DiagnosticNativeEditOutcome, DiagnosticRevocation, DiagnosticStage,
    DiagnosticTerminalSummary, WHATSAPP_APP_ID, WhatsAppRuntimeDiagnostic,
};
#[cfg(test)]
use preparer::context_attachment_outcome;
#[cfg(test)]
use whatsapp_diag::DiagnosticWorker;

#[derive(Default)]
struct WakeSignal {
    callback: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    pending: AtomicBool,
}
impl WakeSignal {
    fn signal(&self) {
        if !self.pending.swap(true, Ordering::AcqRel) {
            let callback = locked(&self.callback).clone();
            if let Some(callback) = callback {
                callback();
            }
        }
    }
    fn rearm(&self) {
        self.pending.store(false, Ordering::Release);
    }
    fn take(&self) -> bool {
        self.pending.swap(false, Ordering::AcqRel)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PaintObservation {
    pub trace_id: u64,
    pub lane: PresentationLane,
    pub view_serial: u64,
    pub painted_at: Instant,
}
pub type PaintReporter = Arc<dyn Fn(PaintObservation) + Send + Sync>;

// PresentationResult is matched directly across platform UI modules; keeping it
// inline avoids breaking cfg-gated Linux/Windows call sites.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum Command {
    Action(Action),
    ApplyWritingReview {
        id: u64,
        index: usize,
    },
    DismissWritingReview {
        id: u64,
        index: usize,
    },
    PresentationResult {
        key: SnapshotKey,
        authority: Authority,
        /// Echo the presentation's version unchanged, not the current native revision.
        revision: u64,
        visible_text: String,
        mode: String,
    },
    Pause {
        minutes: u32,
    },
    Resume,
    ToggleApp {
        app: String,
        domain: String,
    },
    DownloadModel {
        id: String,
        accept_license: bool,
    },
    CancelDownload,
    DeleteHistory {
        app: Option<String>,
        domain: Option<String>,
    },
    HistoryCounts {
        unlock: bool,
    },
    Statistics {
        period: String,
        group_by: String,
    },
    ClearStatistics,
    EnableDocs {
        token: String,
    },
    Models,
    HistoryInfo,
    SetHistoryEnabled {
        enabled: bool,
    },
    SuspendForPreview,
    ResumeFromPreview,
    SuspendShortcuts {
        suspended: bool,
    },
    RetryNative,
}

/// Deterministic time boundary. Native input timestamps use the same monotonic epoch.
pub trait Clock {
    fn now(&self) -> Instant;
}
pub struct MonotonicClock;
impl Clock for MonotonicClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// Consumer-owned inference boundary, also used by the isolated Welcome preview.
pub trait Worker {
    fn prepare(&mut self, config: &Config) -> Result<u64>;
    fn submit(
        &mut self,
        config: &Config,
        prefix: &str,
        suffix: &str,
        options: &GenerationOptions,
    ) -> Result<u64>;
    fn proceed(&mut self, id: u64) -> Result<()>;
    fn poll(&mut self) -> Vec<WorkerEvent>;
    fn cancel(&mut self) -> Result<()>;
    fn release(&mut self) -> Result<ReleaseTicket>;
    fn release_complete(&self, _ticket: ReleaseTicket) -> bool {
        false
    }
    fn prepare_for_validation(
        &mut self,
        _config: &Config,
        _ticket: ReleaseTicket,
    ) -> Result<std::num::NonZeroU64> {
        Err(anyhow!("Fresh provider validation is unavailable."))
    }
    fn set_wakeup(&mut self, _callback: Option<Arc<dyn Fn() + Send + Sync>>) {}
    fn take_terminal_report(&mut self) -> Option<TerminalReport> {
        None
    }
    fn lost_terminal_reports(&self) -> u64 {
        0
    }
    fn set_idle_timeout(&mut self, seconds: u32);
    fn status(&self) -> Value;
    fn request_stop(&mut self) -> Result<()>;
    fn is_stopped(&mut self) -> bool;
}
impl Worker for WorkerClient {
    fn prepare(&mut self, c: &Config) -> Result<u64> {
        WorkerClient::prepare(self, c)
    }
    fn submit(&mut self, c: &Config, p: &str, s: &str, o: &GenerationOptions) -> Result<u64> {
        WorkerClient::submit(self, c, p, s, o)
    }
    fn proceed(&mut self, id: u64) -> Result<()> {
        WorkerClient::proceed(self, id)
    }
    fn poll(&mut self) -> Vec<WorkerEvent> {
        WorkerClient::poll(self)
    }
    fn cancel(&mut self) -> Result<()> {
        WorkerClient::cancel(self)
    }
    fn release(&mut self) -> Result<ReleaseTicket> {
        WorkerClient::release(self)
    }
    fn release_complete(&self, ticket: ReleaseTicket) -> bool {
        WorkerClient::release_complete(self, ticket)
    }
    fn prepare_for_validation(
        &mut self,
        config: &Config,
        ticket: ReleaseTicket,
    ) -> Result<std::num::NonZeroU64> {
        WorkerClient::prepare_for_validation(self, config, ticket)
    }
    fn set_wakeup(&mut self, callback: Option<Arc<dyn Fn() + Send + Sync>>) {
        WorkerClient::set_wakeup(self, callback);
    }
    fn take_terminal_report(&mut self) -> Option<TerminalReport> {
        WorkerClient::take_terminal_report(self)
    }
    fn lost_terminal_reports(&self) -> u64 {
        WorkerClient::lost_terminal_reports(self)
    }
    fn set_idle_timeout(&mut self, s: u32) {
        WorkerClient::set_idle_timeout(self, s);
    }
    fn status(&self) -> Value {
        WorkerClient::status(self)
    }
    fn request_stop(&mut self) -> Result<()> {
        WorkerClient::request_stop(self)
    }
    fn is_stopped(&mut self) -> bool {
        WorkerClient::is_stopped(self)
    }
}

/// Storage is independently injected: deterministic tests never open a profile/keychain.
pub trait Storage: Send {
    fn unlock(&mut self) -> Result<()>;
    fn lock(&mut self);
    fn record(
        &mut self,
        id: &str,
        app: &str,
        domain: &str,
        text: &str,
        spans: &[(usize, usize)],
    ) -> Result<()>;
    fn acceptance(&mut self, app: &str, text: &str, completion: bool) -> Result<()>;
    fn personalization(
        &self,
        app: &str,
        domain: &str,
        prefix: &str,
        strength: u32,
        allowed: &dyn Fn(&str, &str) -> bool,
    ) -> Result<String>;
    fn delete(&mut self, app: Option<&str>, domain: Option<&str>, unlock: bool) -> Result<usize>;
    fn counts(&self, unlock: bool) -> Result<Value>;
    fn info(&self) -> Result<Value>;
    fn statistics(&self, period: &str, group: &str) -> Result<Value>;
    fn clear_statistics(&mut self) -> Result<()>;
    fn retain_since(
        &mut self,
        _cutoff: chrono::DateTime<chrono::Utc>,
    ) -> Result<crate::storage::RetentionResult> {
        Err(anyhow!("Authenticated retention is unavailable."))
    }
}
impl Storage for HistoryStore {
    fn unlock(&mut self) -> Result<()> {
        HistoryStore::unlock(self)
    }
    fn lock(&mut self) {
        HistoryStore::lock(self);
    }
    fn record(
        &mut self,
        id: &str,
        app: &str,
        domain: &str,
        text: &str,
        spans: &[(usize, usize)],
    ) -> Result<()> {
        self.record_identified_at(id, app, domain, text, spans, chrono::Utc::now())
            .map(|_| ())
    }
    fn acceptance(&mut self, app: &str, text: &str, completion: bool) -> Result<()> {
        self.record_statistics(app, text, completion)
    }
    fn personalization(
        &self,
        app: &str,
        domain: &str,
        prefix: &str,
        strength: u32,
        allowed: &dyn Fn(&str, &str) -> bool,
    ) -> Result<String> {
        HistoryStore::personalization(self, app, domain, prefix, strength, allowed)
    }
    fn delete(&mut self, app: Option<&str>, domain: Option<&str>, unlock: bool) -> Result<usize> {
        self.delete_with_unlock(app, domain, unlock)
    }
    fn counts(&self, unlock: bool) -> Result<Value> {
        self.history_counts(unlock)
    }
    fn info(&self) -> Result<Value> {
        self.history_info()
    }
    fn statistics(&self, period: &str, group: &str) -> Result<Value> {
        HistoryStore::statistics(self, period_days(period)?, group)
    }
    fn clear_statistics(&mut self) -> Result<()> {
        HistoryStore::clear_statistics(self)
    }
    fn retain_since(
        &mut self,
        cutoff: chrono::DateTime<chrono::Utc>,
    ) -> Result<crate::storage::RetentionResult> {
        HistoryStore::retain_since(self, cutoff)
    }
}
fn period_days(period: &str) -> Result<u32> {
    match period {
        "today" | "day" => Ok(1),
        "week" => Ok(7),
        "month" => Ok(30),
        "year" => Ok(365),
        "all" => Ok(0),
        _ => Err(anyhow!("Unknown statistics period.")),
    }
}
pub type SharedStorage = Arc<Mutex<Box<dyn Storage>>>;
fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
fn first(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}
fn last(text: &str, n: usize) -> &str {
    let start = text
        .char_indices()
        .rev()
        .nth(n.saturating_sub(1))
        .map_or(0, |(i, _)| i);
    if n == 0 { "" } else { &text[start..] }
}
fn domain(text: &str) -> String {
    config::normalize_domain(text).unwrap_or_default()
}
fn rules<'a>(
    c: &'a Config,
    app: &str,
    host: &str,
) -> impl Iterator<Item = &'a BTreeMap<String, Value>> {
    c.scoped_rules(app, host)
}
fn rule_bool(c: &Config, app: &str, host: &str, name: &str, initial: bool) -> bool {
    rules(c, app, host).fold(initial, |value, rule| {
        rule.get(name).and_then(Value::as_bool).unwrap_or(value)
    })
}
fn excluded(c: &Config, app: &str, name: &str) -> bool {
    let app = core::casefold(app);
    let name = core::casefold(name);
    c.excluded_apps
        .iter()
        .filter(|s| !(cfg!(target_os = "macos") && c.terminal_completion && terminal_exclusion(s)))
        .any(|s| {
            let s = core::casefold(s);
            app.contains(&s) || name.contains(&s)
        })
}
fn terminal_exclusion(s: &str) -> bool {
    [
        "terminal",
        "iterm",
        "powershell",
        "cmd.exe",
        "windowsterminal",
        "konsole",
        "gnome-terminal",
        "kitty",
        "wezterm",
        "alacritty",
    ]
    .contains(&s.to_lowercase().as_str())
}
fn preference(c: &Config, kind: ScopedPreference, app: &str, host: &str) -> bool {
    c.resolve_preference(
        kind,
        app,
        host,
        platform::policy::is_browser(&[app]) && c.has_domain_denial(kind),
    )
    .value
}
fn history_use_allowed(c: &Config, app: &str, host: &str) -> bool {
    !app.is_empty()
        && !excluded(c, app, "")
        && preference(c, ScopedPreference::UseHistory, app, host)
        && rule_bool(c, app, host, "enabled", c.enabled)
}
fn history_access_configured(c: &Config) -> bool {
    recording_configured(c)
        || c.use_history
        || c.app_rules
            .values()
            .any(|r| r.get("use_history") == Some(&Value::Bool(true)))
}
fn scope_context(c: &mut Config, app: &str, host: &str, browser: bool) {
    let resolve = |kind| {
        c.resolve_preference(
            kind,
            app,
            host,
            (browser || platform::policy::is_browser(&[app])) && c.has_domain_denial(kind),
        )
        .value
    };
    let values = [
        resolve(ScopedPreference::ClipboardContext),
        resolve(ScopedPreference::ScreenContext),
        resolve(ScopedPreference::ScreenshotContext),
        resolve(ScopedPreference::ScreenshotAppearance),
    ];
    [
        c.clipboard_context,
        c.screen_context,
        c.screenshot_context,
        c.screenshot_appearance,
    ] = values;
}
fn recording_configured(c: &Config) -> bool {
    c.record_history
        || c.app_rules
            .values()
            .any(|r| r.get("record_history") == Some(&Value::Bool(true)))
}

pub trait Spelling: Send + Sync {
    fn assess(&self, snapshot: &Snapshot) -> Option<SpellingResult>;
    fn set_language(&self, language: &str) -> Result<()>;
    fn invalidate(&self);
    fn close(&self) -> bool;
    fn is_stopped(&self) -> bool;
}
impl Spelling for SpellingService {
    fn set_language(&self, language: &str) -> Result<()> {
        SpellingService::set_language(self, language)
    }
    fn assess(&self, s: &Snapshot) -> Option<SpellingResult> {
        SpellingService::assess(self, s)
    }
    fn invalidate(&self) {
        SpellingService::invalidate(self);
    }
    fn close(&self) -> bool {
        SpellingService::close(self)
    }
    fn is_stopped(&self) -> bool {
        SpellingService::is_stopped(self)
    }
}

/// Main-owner native readers. Clipboard/reference filtering and encrypted history
/// are prepared separately; these methods must obey the passed revocable guard.
pub trait Readers {
    fn context_ticket(
        &mut self,
        snapshot: &Snapshot,
        bridge: &mut dyn NativeBridge,
    ) -> Result<Option<Box<dyn platform::DetachedContextRead>>> {
        bridge.context_ticket(snapshot)
    }
    fn power(&mut self) -> system::PowerStatus;
    fn persist(&mut self, config: &Config) -> Result<()>;
}
pub struct NativeReaders;
impl Readers for NativeReaders {
    fn power(&mut self) -> system::PowerStatus {
        system::power_status()
    }
    fn persist(&mut self, c: &Config) -> Result<()> {
        config::save_config(c)
    }
}

#[derive(Clone)]
enum PresentationEvidence {
    Rendered,
    NativePreedit(platform::NativePreedit),
    NativeChoices(platform::NativeChoices),
}

#[derive(Clone)]
struct Claim {
    key: SnapshotKey,
    authority: Authority,
    revision: u64,
    epoch: u64,
    visible: String,
    mode: String,
    choices: features::ChoiceMap,
    evidence: PresentationEvidence,
}
#[derive(Clone, Copy)]
struct CompletionOffer {
    epoch: u64,
    revision: u64,
    serial: u64,
}
#[derive(Clone, Copy)]
enum ContinuationLifetime {
    RenewalUntil(Instant),
    WhatsAppFieldUntil(Instant),
}
const WHATSAPP_TAB_SETTLE: Duration = Duration::from_millis(650);
/// Bounded wait for a dispatched WhatsApp word to confirm and its remainder to
/// repaint; kept below the native input gate's two-second replay deadline.
const DEFERRED_ACCEPT_LIMIT: Duration = Duration::from_millis(1200);
/// How long after a BroTypist word edit in WhatsApp extra Tabs are absorbed.
const WHATSAPP_TAB_HOLD: Duration = Duration::from_millis(1200);
// Proof of an already verified edit, never authority to insert a future offer.
struct ContinuationGuard {
    snapshot: Snapshot,
    revision: u64,
    lifetime: ContinuationLifetime,
}
impl ContinuationGuard {
    fn valid_at(&self, now: Instant) -> bool {
        match self.lifetime {
            ContinuationLifetime::RenewalUntil(expires_at)
            | ContinuationLifetime::WhatsAppFieldUntil(expires_at) => now < expires_at,
        }
    }
    fn is_field_reservation(&self) -> bool {
        matches!(self.lifetime, ContinuationLifetime::WhatsAppFieldUntil(_))
    }
}
#[derive(Default)]
struct Armed {
    claims: Vec<Arc<Claim>>,
    origin: Option<Arc<(Snapshot, u64, u64)>>,
    continuation: Option<Arc<ContinuationGuard>>,
    /// WhatsApp completion words remain, but their claim awaits edit
    /// confirmation or repaint. Tab waits for it instead of reaching the host.
    deferred_accept: bool,
    /// After a BroTypist word edit in WhatsApp, extra accept-word Tabs are held
    /// until then instead of typing Tab characters into the draft.
    tab_hold_until: Option<Instant>,
    active: bool,
    alternatives: bool,
    synonyms: bool,
    escape_passthrough: bool,
    inflight: bool,
}
struct Input {
    action: Action,
    claim: Option<Arc<Claim>>,
    origin: Option<Arc<(Snapshot, u64, u64)>>,
    continuation: Option<Arc<ContinuationGuard>>,
    deferred: bool,
    transaction: bool,
}
#[derive(Clone)]
struct Lease {
    snapshot: Snapshot,
    epoch: u64,
    revision: u64,
}
impl Lease {
    fn matches(&self, s: &Snapshot, epoch: u64) -> bool {
        self.epoch == epoch && self.snapshot.same_key(s) && self.snapshot.same_authority(s)
    }
}
struct Request {
    id: u64,
    lease: Lease,
    generation: u64,
    mode: String,
    length: String,
    pending_text: Option<String>,
    final_: bool,
    proceeded: bool,
    reference_expires: Option<Instant>,
    provider_identity: Vec<String>,
    prompt_style: String,
}
struct PendingPreparation {
    token: u64,
    lease: Lease,
    mode: String,
    anchor: String,
    config: Config,
    native_pending: bool,
}
struct Choices {
    snapshot: Snapshot,
    values: Vec<String>,
    mode: String,
    start: usize,
    length: usize,
    anchored: bool,
}
const PENDING_EDIT_CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(2);

enum CaptureObservation {
    Snapshot(Box<Snapshot>),
    Deferred {
        edit_at: Instant,
        revision: u64,
        epoch: u64,
    },
}

struct PendingEdit {
    before: Snapshot,
    expected: Snapshot,
    text: String,
    start: usize,
    length: usize,
    remainder: Option<SuggestionState>,
    previous_advance: Option<(Snapshot, String)>,
    at: Instant,
    revision: u64,
    mode: String,
    trace_id: Option<u64>,
}
struct Session {
    key: Authority,
    id: String,
    text: String,
    authored: Vec<bool>,
    accepted: bool,
}
enum Record {
    History {
        id: String,
        app: String,
        domain: String,
        text: String,
        spans: Vec<(usize, usize)>,
    },
    Stats {
        app: String,
        text: String,
        completion: bool,
    },
}
struct Download {
    cancel: models::DownloadCancellation,
    thread: JoinHandle<()>,
    receiver: Receiver<Value>,
}
struct ModelMigration {
    cancel: models::DownloadCancellation,
    thread: Option<JoinHandle<Result<Option<String>>>>,
    provider: Vec<String>,
    model_id: String,
    intent_generation: u64,
}
impl ModelMigration {
    fn start(config: &Config, intent_generation: u64) -> Result<Self> {
        let cancel = models::DownloadCancellation::new();
        let worker_cancel = cancel.clone();
        let mut selected = config.clone();
        let thread = thread::Builder::new()
            .name("brotypist-model-storage".into())
            .spawn(move || {
                config::migrate_model_storage(&mut selected, &worker_cancel)
                    .map(|changed| changed.then_some(selected.model_path))
            })?;
        Ok(Self {
            cancel,
            thread: Some(thread),
            provider: config.provider_identity(),
            model_id: config.model_id.clone(),
            intent_generation,
        })
    }
}
impl Drop for ModelMigration {
    fn drop(&mut self) {
        self.cancel.set();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
const MODEL_STORAGE_WARNING: &str = "Couldn’t update model storage. Existing model kept.";

/// UI handle is intentionally !Send. Native bridge construction, poll and edits
/// remain on their toolkit owner thread. send never captures or evaluates text.
pub struct Controller {
    engine: Rc<RefCell<Engine>>,
    sender: SyncSender<Command>,
    receiver: Receiver<Command>,
}
impl Controller {
    pub fn start(mut config: Config) -> Result<Self> {
        config.validate()?;
        let storage: SharedStorage = Arc::new(Mutex::new(Box::new(HistoryStore::open()?)));
        let epoch = Arc::new(AtomicU64::new(1));
        let preparer = AsyncPreparer::new(
            storage.clone(),
            epoch.clone(),
            Arc::new(NativeBackgroundReaders),
        )?;
        let spelling = (config.typo_suppression || config.typo_fixes).then(native_spelling);
        let mut engine = Engine::with_native_factory(
            config,
            Box::new(WorkerClient::new()?),
            storage,
            Box::new(preparer),
            spelling,
            Box::new(NativeReaders),
            Box::new(MonotonicClock),
            epoch,
            Box::new(platform::create_bridge),
        )?;
        engine.set_spelling_factory(Box::new(native_spelling));
        engine.start_model_migration();
        Self::with_engine(engine)
    }
    pub fn with_engine(engine: Engine) -> Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(128);
        Ok(Self {
            engine: Rc::new(RefCell::new(engine)),
            sender,
            receiver,
        })
    }
    pub fn diagnostics(&self) -> DiagnosticSnapshot {
        locked(&self.engine.borrow().diagnostics).snapshot()
    }
    pub fn export_diagnostics(&self) -> Result<std::path::PathBuf> {
        system::export_request_diagnostics(&self.diagnostics())
    }
    pub fn paint_reporter(&self) -> PaintReporter {
        let book = self.engine.borrow().diagnostics.clone();
        Arc::new(move |observation| {
            locked(&book).record_draw(
                observation.trace_id,
                observation.lane,
                observation.view_serial,
                observation.painted_at,
            );
        })
    }
    pub fn set_wakeup(&self, callback: Option<Arc<dyn Fn() + Send + Sync>>) {
        let mut engine = self.engine.borrow_mut();
        *locked(&engine.wake.callback) = callback;
        engine.wake.rearm();
        let wake = engine.wake.clone();
        let callback: Arc<dyn Fn() + Send + Sync> = Arc::new(move || wake.signal());
        engine.worker.set_wakeup(Some(callback.clone()));
        engine.preparer.set_wakeup(Some(callback));
    }
    pub fn send(&self, command: Command) -> Result<()> {
        self.sender
            .try_send(command)
            .map_err(|_| anyhow!("Controller command queue is unavailable or full."))?;
        self.engine.borrow().wake.signal();
        Ok(())
    }
    pub fn poll(&self) -> Vec<Value> {
        let mut engine = self.engine.borrow_mut();
        engine.wake.rearm();
        engine.pump_client_confirmations();
        self.process_commands(&mut engine);
        engine.periodic_turn();
        engine.drain_events()
    }
    fn process_commands(&self, engine: &mut Engine) {
        // Bound each owner turn by the command queue's capacity.
        for command in self.receiver.try_iter().take(128) {
            if matches!(&command, Command::PresentationResult { .. }) && !engine.stopping {
                let fresh = engine.capture_observation(None);
                engine.observe_capture(fresh);
            }
            engine.command(command);
        }
    }
    /// Process renderer acknowledgements without scheduling or consuming publications.
    /// In particular, leave the worker/preparer's pending wake intact.
    pub fn flush_commands(&self) -> Vec<Value> {
        let mut engine = self.engine.borrow_mut();
        engine.pump_client_confirmations();
        self.process_commands(&mut engine);
        engine.drain_events()
    }
    /// Consume actionable publications without routine capture, prefetch, model
    /// preparation, power checks or debounce scheduling.
    pub fn poll_ready(&self) -> Vec<Value> {
        let mut engine = self.engine.borrow_mut();
        if !engine.wake.take() {
            return Vec::new();
        }
        engine.pump_client_confirmations();
        self.process_commands(&mut engine);
        engine.consume_ready();
        engine.drain_events()
    }
    pub fn status(&self) -> Value {
        self.engine.borrow().status()
    }
    /// Explicit, content-free export from the actual GUI controller owner.
    pub fn export_whatsapp_diagnostic(&self) -> Result<()> {
        self.engine
            .try_borrow_mut()
            .map_err(|_| anyhow!("Controller is busy."))?
            .export_whatsapp_diagnostic()
    }
    pub fn config(&self) -> Config {
        self.engine.borrow().config.clone()
    }
    pub fn shutdown(&mut self) -> Result<bool> {
        let mut engine = self.engine.borrow_mut();
        engine.begin_shutdown();
        engine.shutdown_step()
    }
    /// Native menu tracking runs a nested toolkit loop, so this must disable
    /// hooks immediately rather than wait for the queued-command poll.
    pub fn suspend_shortcuts(&self, suspended: bool) -> Result<()> {
        let mut engine = self
            .engine
            .try_borrow_mut()
            .map_err(|_| anyhow!("Controller is busy."))?;
        engine.suspend_shortcuts(suspended);
        Ok(())
    }
    pub fn native_event_source(&self) -> Option<(i32, bool)> {
        self.engine
            .borrow()
            .bridge
            .as_ref()
            .and_then(|bridge| bridge.native_event_source())
    }
    pub fn bind_native_ui(&self, callback: Option<Arc<dyn Fn(String) + Send + Sync>>) {
        self.engine.borrow_mut().bind_native_ui(callback);
    }
    pub fn show_native_menu(&self, rows: Vec<(String, String, bool)>) -> Result<bool> {
        let mut engine = self.engine.borrow_mut();
        if !engine.native_ready {
            return Ok(false);
        }
        engine
            .bridge
            .as_mut()
            .map_or(Ok(false), |bridge| bridge.show_native_menu(rows))
    }
    pub fn present_native(&self, anchor: &str, text: &str, paused: bool) -> Result<bool> {
        let mut engine = self.engine.borrow_mut();
        if !engine.native_ready {
            return Ok(false);
        }
        engine.bridge.as_mut().map_or(Ok(false), |bridge| {
            bridge.present_native(anchor, text, paused)
        })
    }
    pub fn set_native_panel_environment(
        &self,
        width: i32,
        height: i32,
        scale: i32,
        dark: bool,
    ) -> Result<()> {
        self.engine
            .borrow_mut()
            .bridge
            .as_mut()
            .map_or(Ok(()), |bridge| {
                bridge.set_native_panel_environment(width, height, scale, dark)
            })
    }
    pub fn present_choices(
        &self,
        key: &SnapshotKey,
        authority: &Authority,
        revision: u64,
        anchor: &str,
        mode: &str,
        values: &[String],
    ) -> Result<bool> {
        self.engine
            .borrow_mut()
            .present_choices(key, authority, revision, anchor, mode, values)
    }

    pub fn hide_native(&self) -> Result<()> {
        self.engine
            .borrow_mut()
            .bridge
            .as_mut()
            .map_or(Ok(()), |bridge| bridge.hide_native())
    }
}

pub type NativeFactory = Box<dyn FnMut(&Config) -> Result<Box<dyn NativeBridge>>>;

/// Injectable single-owner state machine. Tests drive tick with a logical clock
/// and real consumer contracts, without product OS mocks or a model sidecar.
pub struct Engine {
    pub config: Config,
    bridge: Option<Box<dyn NativeBridge>>,
    worker: Box<dyn Worker>,
    storage: SharedStorage,
    native_factory: NativeFactory,
    native_unavailable_reason: String,
    input_callback: Arc<dyn Fn() + Send + Sync>,
    native_ui_callback: Option<Arc<dyn Fn(String) + Send + Sync>>,
    preparer: Box<dyn Preparer>,
    spelling: Option<Arc<dyn Spelling>>,
    readers: Box<dyn Readers>,
    clock: Box<dyn Clock>,
    epoch: Arc<AtomicU64>,
    armed: Arc<Mutex<Armed>>,
    inputs: Receiver<Input>,
    input_pending: Arc<AtomicBool>,
    shortcut_callback: platform::ShortcutHandler,
    hooks_started: bool,
    native_ready: bool,
    events: VecDeque<Value>,
    candidate: Option<Snapshot>,
    candidate_revision: u64,
    candidate_since: Instant,
    capture_after: Instant,
    input_revision: u64,
    suggestion: SuggestionState,
    completion_offer: Option<CompletionOffer>,
    continuation: Option<Arc<ContinuationGuard>>,
    completion_serial: u64,
    request: Option<Request>,
    preparing: Option<PendingPreparation>,
    serial: u64,
    choices: Option<Choices>,
    correction: Option<(Snapshot, SpellingResult)>,
    writing_review: writing_review::State,
    claims: Vec<Arc<Claim>>,
    native_client: native_client::State,
    attempted: Option<(SnapshotKey, Authority, String)>,
    failed_correction: Option<(SnapshotKey, Authority)>,
    pending_edit: Option<PendingEdit>,
    deferred_accept: Option<Instant>,
    /// The unaccepted words of the offer the user saw. A held Tab may accept
    /// only these, never a later generated offer.
    deferred_remainder: Option<String>,
    /// Field of the last BroTypist WhatsApp word edit and its Tab-hold window.
    whatsapp_tab_hold: Option<(Instant, Snapshot, u64)>,
    completion_counted: bool,
    temporary: BTreeMap<String, (bool, Instant)>,
    escape_app: String,
    advance: Option<(SnapshotKey, Authority, Snapshot, String)>,
    redraw_pending: bool,
    uncertain_provenance: Option<(Authority, u64)>,
    paused_until: Instant,
    timed_pause: bool,
    field_pause: Option<(Authority, Instant)>,
    app: String,
    host: String,
    browser_apps: BTreeSet<String>,
    context_status: String,
    error: String,
    records: VecDeque<Record>,
    session: Option<Session>,
    session_serial: u64,
    context_prefetched: Option<(SnapshotKey, Authority, u64, Instant)>,
    history_suppressed: Option<(Authority, String)>,
    on_battery: bool,
    power_after: Instant,
    resident: Option<Vec<String>>,
    model_activity: Option<(u64, Authority, u64, usize)>,
    docs: Option<(Value, platform::Foreground, u64)>,
    docs_after: Instant,
    download: Option<Download>,
    model_migration: Option<ModelMigration>,
    download_status: Option<Value>,
    spelling_cleanup: Vec<JoinHandle<()>>,
    spelling_factory: Option<Box<dyn Fn() -> Arc<dyn Spelling>>>,
    preview: bool,
    shortcuts_suspended: bool,
    stopping: bool,
    done: BTreeSet<&'static str>,
    config_apply: Option<config_apply::Operation>,
    config_retiring: Option<ReleaseTicket>,
    config_release_failed: bool,
    config_release_retry_after: Option<Instant>,
    config_promoting: bool,
    config_integrity_cleanup: Vec<JoinHandle<Result<()>>>,
    model_intent_generation: u64,
    migration_apply: Option<PendingConfigApply>,
    wake: Arc<WakeSignal>,
    diagnostics: Arc<Mutex<DiagnosticBook>>,
    diagnostic_views: [u64; 2],
    diagnostic_traces: [Option<u64>; 2],
    last_capture: Option<CaptureTiming>,
    lost_terminal_reports: u64,
    retention_after: Instant,
    retention_pending: Option<(ReleaseTicket, chrono::DateTime<chrono::Utc>, Instant)>,
    retention_observation: Option<(String, Authority, String)>,
    whatsapp_diagnostic: WhatsAppRuntimeDiagnostic,
}
impl Drop for Engine {
    fn drop(&mut self) {
        if let Some(d) = &self.download {
            d.cancel.set();
        }
        if let Some(m) = &self.model_migration {
            m.cancel.set();
        }
        if let Some(op) = self.config_apply.take() {
            op.cancel_on_drop();
        }
        self.preparer.request_stop();
    }
}
impl Engine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: Config,
        bridge: Box<dyn NativeBridge>,
        worker: Box<dyn Worker>,
        storage: SharedStorage,
        preparer: Box<dyn Preparer>,
        spelling: Option<Arc<dyn Spelling>>,
        readers: Box<dyn Readers>,
        clock: Box<dyn Clock>,
        epoch: Arc<AtomicU64>,
    ) -> Result<Self> {
        Self::build(
            config,
            Some(bridge),
            worker,
            storage,
            preparer,
            spelling,
            readers,
            clock,
            epoch,
            Box::new(platform::create_bridge),
            String::new(),
        )
    }
    /// Construction failure is an explicit absence, never a writable fallback.
    /// The factory stays on the native owner thread and runs again only on an
    /// explicit RetryNative/settings operation.
    #[allow(clippy::too_many_arguments)]
    pub fn with_native_factory(
        mut config: Config,
        worker: Box<dyn Worker>,
        storage: SharedStorage,
        preparer: Box<dyn Preparer>,
        spelling: Option<Arc<dyn Spelling>>,
        readers: Box<dyn Readers>,
        clock: Box<dyn Clock>,
        epoch: Arc<AtomicU64>,
        mut factory: NativeFactory,
    ) -> Result<Self> {
        config.validate()?;
        let (bridge, reason) = match factory(&config) {
            Ok(bridge) => (Some(bridge), String::new()),
            Err(error) => (None, error.to_string()),
        };
        Self::build(
            config, bridge, worker, storage, preparer, spelling, readers, clock, epoch, factory,
            reason,
        )
    }
    #[allow(clippy::too_many_arguments)]
    fn build(
        mut config: Config,
        mut bridge: Option<Box<dyn NativeBridge>>,
        mut worker: Box<dyn Worker>,
        storage: SharedStorage,
        preparer: Box<dyn Preparer>,
        spelling: Option<Arc<dyn Spelling>>,
        readers: Box<dyn Readers>,
        clock: Box<dyn Clock>,
        epoch: Arc<AtomicU64>,
        native_factory: NativeFactory,
        mut native_unavailable_reason: String,
    ) -> Result<Self> {
        config.validate()?;
        worker.set_idle_timeout(config.idle_release_seconds);
        let configured = if let Some(bridge) = &mut bridge {
            match bridge.configure(&config) {
                Ok(()) => true,
                Err(_) => {
                    native_unavailable_reason = "Native configuration could not be applied.".into();
                    false
                }
            }
        } else {
            false
        };
        let spelling = spelling.or_else(|| {
            (config.typo_suppression || config.typo_fixes)
                .then(|| Arc::new(SpellingService::new(None, None)) as Arc<dyn Spelling>)
        });
        if let Some(service) = &spelling {
            service.set_language(&config.spelling_language)?;
        }
        let now = clock.now();
        let armed = Arc::new(Mutex::new(Armed::default()));
        let input_pending = Arc::new(AtomicBool::new(false));
        let wake_signal = Arc::new(WakeSignal::default());
        let diagnostics = Arc::new(Mutex::new(DiagnosticBook::new()));
        let hook_diagnostics = diagnostics.clone();
        let hook_wake = wake_signal.clone();
        let (sender, inputs) = mpsc::sync_channel(32);
        let cache = armed.clone();
        let hook_epoch = epoch.clone();
        let shortcut_callback: platform::ShortcutHandler = Arc::new(move |action| {
            let Ok(mut cache) = cache.try_lock() else {
                return false;
            };
            let claim_index = match &action {
                Action::Word | Action::All => primary_claim_index(&cache.claims, false),
                Action::Choice(index) => cache.claims.iter().position(|c| {
                    matches!(c.mode.as_str(), "emoji" | "synonyms" | "alternatives")
                        && c.choices.original_index(*index).is_some()
                }),
                Action::Dismiss | Action::Bypass => primary_claim_index(&cache.claims, true),
                _ => None,
            };
            let claim = claim_index.map(|i| cache.claims[i].clone());
            let deferred = action == Action::Word
                && claim.is_none()
                && cache.active
                && (cache.deferred_accept
                    || cache
                        .tab_hold_until
                        .is_some_and(|until| Instant::now() < until));
            let continuation =
                if action == Action::Word && claim.is_none() && cache.active && !deferred {
                    cache
                        .continuation
                        .as_ref()
                        .filter(|guard| guard.valid_at(Instant::now()))
                        .cloned()
                } else {
                    None
                };
            let guarded = continuation.is_some() || deferred;
            let mut origin = None;
            let consume = match action {
                Action::Word => claim.is_some() || guarded,
                Action::All | Action::Choice(_) => claim.is_some(),
                Action::Bypass => true,
                Action::Dismiss => claim.is_some() && !cache.escape_passthrough,
                Action::Force | Action::Alternatives | Action::Synonyms | Action::AppToggle => {
                    if !cache.active
                        || (action == Action::Alternatives && !cache.alternatives)
                        || (action == Action::Synonyms && !cache.synonyms)
                    {
                        return false;
                    }
                    origin = cache.origin.clone();
                    origin.is_some()
                }
                Action::Toggle | Action::Settings | Action::Quit => true,
            };
            if !consume && !(action == Action::Dismiss && (claim.is_some() || cache.inflight)) {
                return false;
            }
            let transaction = consume && action != Action::Bypass;
            if sender
                .try_send(Input {
                    action: action.clone(),
                    claim,
                    origin,
                    continuation,
                    deferred,
                    transaction,
                })
                .is_err()
            {
                return false;
            }
            if !guarded {
                cache.claims.clear();
                cache.continuation = None;
            }
            if matches!(action, Action::Dismiss | Action::Bypass) {
                hook_epoch.fetch_add(1, Ordering::AcqRel);
            }
            drop(cache);
            if !guarded {
                locked(&hook_diagnostics).invalidate_all_views();
            }
            hook_wake.signal();
            consume
        });
        let hooks_started = configured
            && bridge
                .as_mut()
                .is_some_and(|bridge| bridge.start_shortcuts(shortcut_callback.clone()).is_ok());
        if configured && !hooks_started {
            native_unavailable_reason =
                "Native shortcuts could not start. Check permissions, then retry.".into();
        }
        let cache = armed.clone();
        let wake = input_pending.clone();
        let input_epoch = epoch.clone();
        let notification_wake = wake_signal.clone();
        let input_diagnostics = diagnostics.clone();
        let input_callback: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            wake.store(true, Ordering::Release);
            input_epoch.fetch_add(1, Ordering::AcqRel);
            if let Ok(mut c) = cache.try_lock() {
                c.claims.clear();
                c.continuation = None;
            }
            locked(&input_diagnostics).invalidate_all_views();
            notification_wake.signal();
        });
        if let Some(bridge) = &mut bridge {
            bridge.set_input_callback(Some(input_callback.clone()));
            bridge.set_shortcuts_enabled(hooks_started);
        }
        let mut engine = Self {
            config,
            bridge,
            worker,
            storage,
            preparer,
            spelling,
            readers,
            clock,
            epoch,
            armed,
            inputs,
            input_pending,
            shortcut_callback,
            hooks_started,
            native_ready: hooks_started,
            native_factory,
            native_unavailable_reason,
            input_callback,
            native_ui_callback: None,
            events: VecDeque::new(),
            candidate: None,
            candidate_revision: 0,
            candidate_since: now,
            capture_after: now,
            input_revision: 0,
            suggestion: SuggestionState::new(),
            completion_offer: None,
            continuation: None,
            completion_serial: 0,
            request: None,
            preparing: None,
            serial: 0,
            choices: None,
            correction: None,
            writing_review: writing_review::State::default(),
            claims: Vec::new(),
            native_client: native_client::State::default(),
            advance: None,
            redraw_pending: false,
            attempted: None,
            failed_correction: None,
            pending_edit: None,
            deferred_accept: None,
            deferred_remainder: None,
            whatsapp_tab_hold: None,
            completion_counted: false,
            temporary: BTreeMap::new(),
            escape_app: String::new(),
            uncertain_provenance: None,
            paused_until: now,
            timed_pause: false,
            field_pause: None,
            app: String::new(),
            host: String::new(),
            browser_apps: BTreeSet::new(),
            context_status: "off".into(),
            error: String::new(),
            records: VecDeque::new(),
            session: None,
            session_serial: 0,
            history_suppressed: None,
            on_battery: false,
            power_after: now,
            resident: None,
            model_activity: None,
            docs: None,
            docs_after: now,
            download: None,
            model_migration: None,
            download_status: None,
            spelling_cleanup: Vec::new(),
            spelling_factory: None,
            context_prefetched: None,
            preview: false,
            shortcuts_suspended: false,
            stopping: false,
            done: BTreeSet::new(),
            config_apply: None,
            config_retiring: None,
            config_release_failed: false,
            config_release_retry_after: None,
            config_promoting: false,
            config_integrity_cleanup: Vec::new(),
            model_intent_generation: 0,
            migration_apply: None,
            wake: wake_signal,
            diagnostics,
            diagnostic_views: [0, 0],
            diagnostic_traces: [None, None],
            last_capture: None,
            lost_terminal_reports: 0,
            retention_after: now,
            retention_pending: None,
            retention_observation: None,
            whatsapp_diagnostic: WhatsAppRuntimeDiagnostic::default(),
        };
        if history_access_configured(&engine.config) {
            let result = locked(&engine.storage).unlock();
            if result.is_err() {
                engine.error = "Encrypted history could not be unlocked.".into();
            }
        }
        if !engine.hooks_started {
            engine.error = engine.native_unavailable_reason.clone();
        }
        engine.refresh_arming();
        Ok(engine)
    }
    fn bind_native_ui(&mut self, callback: Option<Arc<dyn Fn(String) + Send + Sync>>) {
        self.native_ui_callback = callback;
        if let Some(bridge) = &mut self.bridge {
            bridge.bind_native_ui(self.native_ui_callback.clone());
        }
    }
    fn secure_input(&self) -> Option<bool> {
        self.bridge
            .as_ref()
            .and_then(|bridge| bridge.secure_input_enabled())
    }
    fn user_revision(&self) -> Option<u64> {
        self.bridge
            .as_ref()
            .map(|bridge| bridge.user_input_revision())
    }
    fn native_input_revision(&self) -> Option<u64> {
        self.bridge.as_ref().map(|bridge| bridge.input_revision())
    }
    fn input_claim_valid(&self) -> bool {
        self.bridge
            .as_ref()
            .is_none_or(|bridge| bridge.input_claim_valid())
    }
    fn set_native_shortcuts(&mut self, enabled: bool) {
        if let Some(bridge) = &mut self.bridge {
            bridge.set_shortcuts_enabled(enabled);
        }
    }
    fn finish_input(&mut self, accepted: bool) -> Result<()> {
        self.bridge
            .as_mut()
            .ok_or_else(|| anyhow!("Native input is unavailable."))?
            .finish_input(accepted)
    }
    pub fn set_spelling_factory(&mut self, factory: Box<dyn Fn() -> Arc<dyn Spelling>>) {
        self.spelling_factory = Some(factory);
    }
    fn now(&self) -> Instant {
        self.clock.now()
    }
    fn active(&self) -> bool {
        !self.stopping
            && self.config_apply.is_none()
            && self.config_retiring.is_none()
            && self.retention_pending.is_none()
            && !self.config_release_failed
            && !self.preview
            && self.config.global_enabled
            && self.now() >= self.paused_until
    }
    fn current_epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }
    fn bump_epoch(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
    }
    fn emit(&mut self, mut event: Value) {
        if event["type"] == "clear" {
            locked(&self.diagnostics).invalidate_all_views();
        }
        if event["type"] == "suggestion" {
            let lane = if matches!(event["mode"].as_str(), Some("completion" | "correction")) {
                PresentationLane::Inline
            } else {
                PresentationLane::Chooser
            };
            event["diagnostic"] = self.publish_diagnostic(lane);
            if lane == PresentationLane::Inline
                && event["choices"].as_array().is_some_and(|v| !v.is_empty())
            {
                event["choices_diagnostic"] = self.publish_diagnostic(PresentationLane::Chooser);
            }
        }
        if self.events.len() == 128 {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }
    fn begin_diagnostic(&mut self, kind: WorkKind, lane: PresentationLane) {
        let index = lane as usize;
        self.finish_diagnostic(lane, Outcome::Superseded);
        self.diagnostic_views[index] = self.diagnostic_views[index]
            .checked_add(1)
            .expect("diagnostic view exhausted");
        self.diagnostic_traces[index] = self.last_capture.and_then(|timing| {
            locked(&self.diagnostics).begin(kind, lane, self.diagnostic_views[index], timing)
        });
    }
    fn publish_diagnostic(&mut self, lane: PresentationLane) -> Value {
        let index = lane as usize;
        if self.diagnostic_traces[index].is_none() {
            self.begin_diagnostic(WorkKind::LocalTool, lane);
        }
        let Some(trace) = self.diagnostic_traces[index] else {
            return Value::Null;
        };
        self.diagnostic_views[index] = self.diagnostic_views[index]
            .checked_add(1)
            .expect("diagnostic view exhausted");
        let view = self.diagnostic_views[index];
        if locked(&self.diagnostics).publish(trace, lane, view, self.now()) {
            json!({"trace_id": trace, "lane": lane, "view_serial": view})
        } else {
            Value::Null
        }
    }
    fn diagnostic_stage(&self, mode: &str, stage: Stage) {
        let lane = if mode == "completion" {
            PresentationLane::Inline
        } else {
            PresentationLane::Chooser
        };
        if let Some(trace) = self.diagnostic_traces[lane as usize] {
            locked(&self.diagnostics).record_stage(trace, stage, self.now());
        }
    }
    fn finish_trace(&mut self, trace: Option<u64>, outcome: Outcome) {
        if let Some(trace) = trace {
            locked(&self.diagnostics).finish(trace, outcome, self.now());
            for current in &mut self.diagnostic_traces {
                if *current == Some(trace) {
                    *current = None;
                }
            }
        }
    }
    fn finish_diagnostic(&mut self, lane: PresentationLane, outcome: Outcome) {
        if let Some(trace) = self.diagnostic_traces[lane as usize].take() {
            // A native client may have committed before its confirmation arrives.
            // Revoking a view must not preempt that exact receipt's accounting.
            if !self.client_holds_trace(trace) {
                self.finish_trace(Some(trace), outcome);
            }
        }
    }
    fn finish_diagnostics(&mut self, outcome: Outcome) {
        self.finish_diagnostic(PresentationLane::Inline, outcome);
        self.finish_diagnostic(PresentationLane::Chooser, outcome);
        locked(&self.diagnostics).invalidate_all_views();
    }
    fn drain_diagnostic_reports(&mut self) {
        while let Some(report) = self.worker.take_terminal_report() {
            if !report.preparing
                && self.whatsapp_diagnostic.last_request_id == Some(report.request_id)
            {
                self.whatsapp_diagnostic.last_request_terminal = Some(DiagnosticTerminalSummary {
                    request_id: report.request_id,
                    no_offer: report.metrics.map(|metrics| metrics.no_offer),
                    cancelled: report.cancelled,
                    failed: report.failed,
                    reason: report.reason,
                });
            }
            locked(&self.diagnostics).attach_terminal(report);
        }
        let lost = self.worker.lost_terminal_reports();
        locked(&self.diagnostics)
            .note_lost_reports(lost.saturating_sub(self.lost_terminal_reports));
        self.lost_terminal_reports = lost;
    }
    pub fn drain_events(&mut self) -> Vec<Value> {
        self.events.drain(..).collect()
    }
    fn fail(&mut self, operation: &str) {
        self.error = format!("{operation} could not be completed.");
        self.emit(json!({"type":"error","operation":operation,"message":self.error}));
    }
    fn temporary_value(&self, scope: &str) -> Option<bool> {
        self.temporary
            .get(scope)
            .filter(|(_, at)| self.now() < *at)
            .map(|(value, _)| *value)
    }
    fn allowed(&self, app: &str, host: &str, name: &str) -> bool {
        if app.is_empty() || app == self.escape_app || excluded(&self.config, app, name) {
            return false;
        }
        let app_override = self.temporary_value(&format!("app:{app}"));
        if app_override == Some(false) {
            return false;
        }
        let enabled = self
            .config
            .app_rules
            .get(&format!("app:{app}"))
            .and_then(|r| r.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(self.config.enabled);
        let enabled = app_override.unwrap_or(enabled);
        if host.is_empty() {
            return enabled;
        }
        let normalized_host = domain(host);
        if normalized_host.is_empty() {
            return enabled;
        }
        let domain_key = format!("domain:{normalized_host}");
        let enabled = self
            .config
            .app_rules
            .get(&domain_key)
            .and_then(|r| r.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(enabled);
        self.temporary_value(&domain_key).unwrap_or(enabled)
    }
    fn record_allowed(&self, app: &str, host: &str) -> bool {
        if host.is_empty()
            && self.browser_apps.contains(app)
            && self.config.app_rules.iter().any(|(k, r)| {
                k.starts_with("domain:") && r.get("record_history") == Some(&Value::Bool(false))
            })
        {
            return false;
        }
        self.allowed(app, host, "")
            && self
                .config
                .resolve_preference(
                    ScopedPreference::RecordHistory,
                    app,
                    host,
                    self.browser_apps.contains(app)
                        && self
                            .config
                            .has_domain_denial(ScopedPreference::RecordHistory),
                )
                .value
    }
    fn native_config(&self) -> Config {
        let mut config = self.config.clone();
        for (scope, (enabled, at)) in &self.temporary {
            if self.now() < *at {
                config
                    .app_rules
                    .entry(scope.clone())
                    .or_default()
                    .insert("enabled".into(), json!(enabled));
            }
        }
        if !self.escape_app.is_empty() {
            config
                .app_rules
                .entry(format!("app:{}", self.escape_app))
                .or_default()
                .insert("enabled".into(), json!(false));
        }
        if !self.active() {
            config.global_enabled = false;
        }
        config
    }
    fn configure_native(&mut self) {
        self.clear_continuation();
        self.native_ready = false;
        self.disarm();
        self.set_native_shortcuts(false);
        let config = self.native_config();
        let Some(bridge) = &mut self.bridge else {
            self.refresh_arming();
            return;
        };
        if bridge.configure(&config).is_err() {
            self.clear(true, true);
            self.fail("Native configuration");
        } else {
            self.native_ready = self.hooks_started;
        }
        self.set_native_shortcuts(self.native_ready && !self.shortcuts_suspended && !self.stopping);
        self.refresh_arming();
    }
    fn foreground(&mut self) -> Option<platform::Foreground> {
        let mut info = self.bridge.as_mut()?.foreground().ok().flatten()?;
        info.domain = domain(&info.domain);
        if !self.escape_app.is_empty() && info.app_id != self.escape_app {
            self.escape_app.clear();
            self.configure_native();
        }
        self.app = info.app_id.clone();
        self.host = info.domain.clone();
        let browser = platform::policy::is_browser(&[&info.app_id, &info.executable]);
        if browser {
            self.browser_apps.insert(info.app_id.clone());
        }
        if browser
            && info.domain.is_empty()
            && self.config.app_rules.iter().any(|(k, r)| {
                k.starts_with("domain:") && r.get("enabled") == Some(&Value::Bool(false))
            })
        {
            return None;
        }
        let allowed = self.allowed(&info.app_id, &info.domain, &info.executable);
        if info.app_id == WHATSAPP_APP_ID {
            self.whatsapp_diagnostic.state.app_allowed = allowed;
        }
        allowed.then_some(info)
    }
    fn capture(&mut self) -> Option<Snapshot> {
        match self.capture_observation(None)? {
            CaptureObservation::Snapshot(snapshot) => Some(*snapshot),
            CaptureObservation::Deferred { .. } => None,
        }
    }
    fn capture_observation(
        &mut self,
        initial_foreground: Option<platform::Foreground>,
    ) -> Option<CaptureObservation> {
        let started = self.now();
        self.pump_client_confirmations();
        if !self.native_ready || !self.active() || self.secure_input() != Some(false) {
            return None;
        }
        let before = match initial_foreground {
            Some(fg) => fg,
            None => self.foreground()?,
        };
        if !self.native_ready || self.secure_input() != Some(false) {
            return None;
        }
        let revision = self.user_revision()?;
        let confirmed_before = self.native_client.confirmed;
        let mut captured = self.bridge.as_mut()?.capture();
        self.pump_client_confirmations();
        if matches!(&captured, Ok(None)) && self.native_client.confirmed != confirmed_before {
            // A real edit completed while a pending client capture was refused.
            // Re-read once; never replay the edit or synthesize a snapshot.
            captured = self.bridge.as_mut()?.capture();
            self.pump_client_confirmations();
        }
        let mut snapshot = match captured {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => return self.defer_pending_capture(revision),
            Err(_) => return None,
        };
        // Share the existing Arc<TextRevision> (and its OnceLock<TextIndex>) when
        // text is unchanged across routine polls.
        if let Some(previous) = &self.candidate
            && previous.text.as_ref() == snapshot.text.as_ref() {
                snapshot.text = previous.text.clone();
            }
        let after = self.foreground()?;
        if snapshot.protected
            || !snapshot.valid_range()
            || !self.native_ready
            || !self.active()
            || self.secure_input() != Some(false)
            || before.app_id != after.app_id
            || before.domain != after.domain
            || before.window_id != after.window_id
            || before.window_pid != after.window_pid
            || before.document_id != after.document_id
            || snapshot.app_id != after.app_id
            || domain(&snapshot.domain) != after.domain
            || (!after.window_id.is_empty() && snapshot.window_id != after.window_id)
            || !self.allowed(&snapshot.app_id, &snapshot.domain, "")
            || Some(revision) != self.user_revision()
        {
            return None;
        }
        if snapshot
            .inline_render
            .as_ref()
            .is_some_and(|r| r.source.contains("+vision"))
            && !preference(
                &self.config,
                ScopedPreference::ScreenshotAppearance,
                &snapshot.app_id,
                &snapshot.domain,
            )
        {
            snapshot.inline_render = None;
        }
        self.candidate_revision = revision;
        if snapshot.app_id == WHATSAPP_APP_ID {
            self.whatsapp_stage(DiagnosticStage::Captured);
            if snapshot.inline_safe() {
                let count = &mut self.whatsapp_diagnostic.counters.inline_safe_captures;
                *count = count.saturating_add(1);
            }
        }
        let finished = self.now();
        let input_notified = self
            .bridge
            .as_ref()
            .and_then(|bridge| bridge.input_timestamp());
        self.last_capture = Some(CaptureTiming {
            input_notified: input_notified.filter(|at| *at <= started),
            started,
            finished,
        });
        for trace in self.diagnostic_traces.into_iter().flatten() {
            locked(&self.diagnostics).record_capture(trace, started, finished);
        }
        Some(CaptureObservation::Snapshot(Box::new(snapshot)))
    }
    fn pending_capture_current(&self, edit_at: Instant, revision: u64) -> bool {
        self.native_ready
            && self.active()
            && !self.shortcuts_suspended
            && self.secure_input() == Some(false)
            && self.user_revision() == Some(revision)
            && !self
                .bridge
                .as_ref()
                .is_some_and(|bridge| bridge.client_owns_actions())
            && self.pending_edit.as_ref().is_some_and(|edit| {
                edit.mode == "completion"
                    && edit.at == edit_at
                    && edit.revision == revision
                    && self.now() < edit.at + PENDING_EDIT_CONFIRMATION_TIMEOUT
            })
    }
    fn defer_pending_capture(&mut self, revision: u64) -> Option<CaptureObservation> {
        let edit_at = self.pending_edit.as_ref()?.at;
        if !self.pending_capture_current(edit_at, revision) {
            return None;
        }
        // Foreground/privacy refusal is not a transient text capture. The
        // backend additionally proves the exact posted field and native policy.
        self.foreground()?;
        if !self.pending_capture_current(edit_at, revision) {
            return None;
        }
        // A failed AX capture may itself advance the notification epoch. Fence
        // the fresh proof, not the epoch from before that failed capture.
        let epoch = self.current_epoch();
        let edit = self.pending_edit.as_ref()?;
        let proved = self
            .bridge
            .as_mut()?
            .pending_edit_capture_is_transient(&edit.before, revision);
        if !proved
            || !self.pending_capture_current(edit_at, revision)
            || self.current_epoch() != epoch
        {
            return None;
        }
        Some(CaptureObservation::Deferred {
            edit_at,
            revision,
            epoch,
        })
    }
    fn observe_capture(&mut self, observation: Option<CaptureObservation>) {
        match observation {
            Some(CaptureObservation::Snapshot(snapshot)) => self.observe(Some(*snapshot)),
            Some(CaptureObservation::Deferred {
                edit_at,
                revision,
                epoch,
            }) if self.pending_capture_current(edit_at, revision)
                && self.current_epoch() == epoch => {}
            _ => self.observe(None),
        }
        // A deferred observation neither fabricates a candidate nor confirms an
        // edit. Normal captures continue, and pending_edit still blocks work.
    }
    fn disarm(&mut self) {
        self.claims.clear();
        let mut a = locked(&self.armed);
        a.claims.clear();
        a.continuation = None;
    }
    fn clear_continuation(&mut self) {
        self.continuation = None;
        self.whatsapp_tab_hold = None;
        let mut armed = locked(&self.armed);
        armed.continuation = None;
        armed.tab_hold_until = None;
    }
    fn finish_continuation_work(&mut self) {
        if !self
            .continuation
            .as_ref()
            .is_some_and(|guard| guard.is_field_reservation())
        {
            self.clear_continuation();
        }
    }
    fn continuation_scope_matches(&self, guard: &ContinuationGuard, s: &Snapshot) -> bool {
        guard.valid_at(self.now())
            && Some(guard.revision) == self.user_revision()
            && guard.snapshot.same_key(s)
            && guard.snapshot.same_authority(s)
    }
    fn completion_eligible(&self, s: &Snapshot) -> bool {
        s.inline_safe()
            && s.eligible(self.config.min_chars as usize)
            && (self.config.complete_inside_text || s.line_suffix().trim().is_empty())
            && (self.config.completion_length != "word" || features::mid_word(s.prefix()))
    }
    fn continuation_allowed(&self, guard: &ContinuationGuard, s: &Snapshot) -> bool {
        if !self.active()
            || !self.native_ready
            || self.shortcuts_suspended
            || self.secure_input() != Some(false)
            || self
                .bridge
                .as_ref()
                .is_some_and(|bridge| bridge.client_owns_actions())
            || self.field_paused(s)
            || self.pending_edit.is_some()
            || !s.has_anchor()
            || self
                .uncertain_provenance
                .as_ref()
                .is_some_and(|(authority, revision)| {
                    authority_matches(authority, s) && Some(*revision) == self.user_revision()
                })
        {
            return false;
        }
        if guard.is_field_reservation() {
            // Verified WhatsApp Tab intent is independent of model work and
            // render geometry. The owner still requires this exact safe draft.
            return s.eligible(1);
        }
        if self.correction.is_some() {
            return false;
        }
        if !self.suggestion.text.is_empty()
            && self
                .suggestion
                .snapshot
                .as_ref()
                .is_some_and(|offered| offered.same_key(s) && offered.same_authority(s))
        {
            return s.eligible(1)
                && (s.inline_safe()
                    || self.completion_advance(&s.key(), &s.authority()).is_some());
        }
        if s.on_demand_only
            || !self.completion_eligible(s)
            || (self.on_battery && self.config.battery_on_demand)
        {
            return false;
        }
        if let Some(preparing) = &self.preparing {
            return preparing.mode == "completion"
                && preparing.lease.matches(s, self.current_epoch())
                && Some(preparing.lease.revision) == self.user_revision();
        }
        if let Some(request) = &self.request {
            return request.mode == "completion"
                && request.lease.matches(s, self.current_epoch())
                && Some(request.lease.revision) == self.user_revision();
        }
        !self.attempted(s, "completion")
    }
    fn consume_continuation(&mut self, guard: &Arc<ContinuationGuard>) -> bool {
        if !self
            .continuation
            .as_ref()
            .is_some_and(|owned| Arc::ptr_eq(owned, guard))
        {
            return false;
        }
        // Internal renewal handoffs may advance the epoch after admission while
        // explicitly retaining this same guard. Unlike a rendered Claim, it
        // authorizes no text: prove its exact scope again in the current epoch.
        let epoch = self.current_epoch();
        let current = self.capture();
        let valid = self
            .continuation
            .as_ref()
            .is_some_and(|owned| Arc::ptr_eq(owned, guard))
            && current.as_ref().is_some_and(|s| {
                self.continuation_scope_matches(guard, s) && self.continuation_allowed(guard, s)
            })
            && self.input_claim_valid()
            && self.current_epoch() == epoch;
        if !valid {
            self.clear_continuation();
        } else if guard.is_field_reservation()
            && self.suggestion.text.is_empty()
            && self.preparing.is_none()
            && self.request.is_none()
        {
            // Let the rapid-Tab burst drain before requesting another offer.
            // Gap presses never extend the fixed native Tab reservation.
            self.candidate_since = self.now();
        }
        // Do not disarm: a real paint may have arrived since this key was
        // admitted, and only a subsequent key may accept that new claim.
        valid
    }
    fn clear_docs(&mut self) {
        if self.docs.take().is_some() {
            self.emit(json!({"type":"docs_help","hint":null}));
        }
    }
    #[track_caller]
    fn clear(&mut self, hide: bool, cancel: bool) {
        self.clear_state(hide, cancel, false);
        if let Some(s) = &self.spelling {
            s.invalidate();
        }
    }
    #[track_caller]
    fn clear_work(&mut self, hide: bool, cancel: bool) {
        self.clear_work_state(hide, cancel, false);
        if let Some(s) = &self.spelling {
            s.invalidate();
        }
    }
    #[track_caller]
    fn clear_work_state(&mut self, hide: bool, cancel: bool, preserve_context: bool) {
        // Model turnover cannot revoke field-session intent. Scope, policy and
        // edit callers continue to use the strong clear/clear_state boundary.
        let reservation = self
            .continuation
            .take()
            .filter(|guard| guard.is_field_reservation());
        let hold = self.whatsapp_tab_hold.take();
        self.clear_state(hide, cancel, preserve_context);
        self.continuation = reservation.filter(|guard| {
            self.candidate.as_ref().is_some_and(|s| {
                self.continuation_scope_matches(guard, s) && self.continuation_allowed(guard, s)
            })
        });
        self.restore_tab_hold(hold);
    }
    /// The Tab hold shares the field reservation's lifetime across internal
    /// work handoffs; it never outlives a revoked reservation.
    fn restore_tab_hold(&mut self, hold: Option<(Instant, Snapshot, u64)>) {
        if self.continuation.is_none() {
            return;
        }
        if let Some(hold) = hold {
            locked(&self.armed).tab_hold_until = Some(hold.0);
            self.whatsapp_tab_hold = Some(hold);
        }
    }
    #[track_caller]
    fn clear_state(&mut self, hide: bool, cancel: bool, preserve_context: bool) {
        self.clear_writing_review(!preserve_context);
        self.clear_continuation();
        self.finish_diagnostics(if cancel {
            Outcome::Cancelled
        } else {
            Outcome::Superseded
        });
        let whatsapp = self.whatsapp_relevant();
        if whatsapp {
            self.whatsapp_stage(DiagnosticStage::Cleared);
            self.whatsapp_step("clear", std::panic::Location::caller().line());
        }
        if whatsapp && cancel {
            let counters = &mut self.whatsapp_diagnostic.counters;
            counters.cancellation_calls = counters.cancellation_calls.saturating_add(1);
            if self.preparing.is_some() || self.request.is_some() {
                counters.inflight_cancellations = counters.inflight_cancellations.saturating_add(1);
            }
        }
        if !preserve_context {
            self.bump_epoch();
        }
        if cancel && self.config_apply.is_none() {
            let _ = self.worker.cancel();
            if whatsapp {
                self.whatsapp_worker();
            }
        }
        if !preserve_context {
            self.preparer.cancel();
        }
        self.preparing = None;
        self.request = None;
        self.suggestion.invalidate();
        self.completion_offer = None;
        self.choices = None;
        self.correction = None;
        if let Some(edit) = self.pending_edit.take() {
            self.finish_trace(edit.trace_id, Outcome::Cancelled);
        }
        if !preserve_context {
            self.context_prefetched = None;
        }
        self.advance = None;
        self.redraw_pending = false;
        self.disarm();
        self.clear_docs();
        self.context_status = if self.config.screen_context
            || self.config.screenshot_context
            || self.config.clipboard_context
        {
            "blocked"
        } else {
            "off"
        }
        .into();
        if let Some(bridge) = &mut self.bridge {
            let _ = bridge.hide_native();
        }
        self.emit(json!({"type":"clear","hide_accessory":hide}));
        if whatsapp {
            self.whatsapp_state();
        }
    }
    fn revoke_inflight(&mut self, hide: bool, current: Option<&Snapshot>) {
        let whatsapp = self.whatsapp_relevant();
        if self
            .request
            .as_ref()
            .is_some_and(|request| request.mode == writing_review::MODE)
        {
            self.clear_writing_review(true);
        }
        let reservation = self
            .continuation
            .take()
            .filter(|guard| guard.is_field_reservation());
        let hold = self.whatsapp_tab_hold.take();
        self.clear(hide, true);
        self.continuation = reservation.filter(|guard| {
            current.is_some_and(|s| {
                self.continuation_scope_matches(guard, s) && self.continuation_allowed(guard, s)
            })
        });
        self.restore_tab_hold(hold);
        // Revoked native evidence is not a completed or dismissed attempt.
        // A fresh eligible capture may start new work after the usual debounce.
        self.attempted = None;
        self.candidate_since = self.now();
        if whatsapp {
            self.whatsapp_diagnostic.last_stage = DiagnosticStage::Revoked;
            self.whatsapp_state();
        }
    }
    fn attempted(&self, s: &Snapshot, mode: &str) -> bool {
        self.attempted.as_ref().is_some_and(|(key, authority, m)| {
            *key == s.key() && *authority == s.authority() && m == mode
        })
    }
    fn mark_attempt(&mut self, s: &Snapshot, mode: &str) {
        self.attempted = Some((s.key(), s.authority(), mode.into()));
    }
    fn field_paused(&self, s: &Snapshot) -> bool {
        self.field_pause
            .as_ref()
            .is_some_and(|(a, at)| authority_matches(a, s) && self.now() < *at)
    }
    fn observe(&mut self, snapshot: Option<Snapshot>) {
        let Some(snapshot) = snapshot else {
            self.clear_continuation();
            if self.candidate.is_some() || self.preparing.is_some() || self.request.is_some() {
                self.finish_session();
                self.clear(true, true);
            }
            self.candidate = None;
            self.attempted = None;
            if let Some(edit) = self.pending_edit.take() {
                self.finish_trace(edit.trace_id, Outcome::Cancelled);
            }
            return;
        };
        if self
            .continuation
            .as_ref()
            .is_some_and(|guard| !self.continuation_scope_matches(guard, &snapshot))
        {
            self.clear_continuation();
        }
        if self.observe_pending_edit(&snapshot) {
            // The selected-only phase belongs to the dispatched emoji, not a
            // new user draft. Capture has already checked global authority.
            return;
        }
        if self
            .uncertain_provenance
            .as_ref()
            .is_some_and(|(authority, _)| *authority != snapshot.authority())
        {
            self.uncertain_provenance = None;
        }
        if snapshot.selection_length != 0 {
            self.finish_session();
        } else if snapshot.eligible(1) {
            self.observe_session(&snapshot);
        }
        let previous = self.candidate.clone();
        if previous
            .as_ref()
            .is_some_and(|p| p.same_key(&snapshot) && p.same_authority(&snapshot))
        {
            // A delayed native value/selection notification can revoke the
            // epoch without changing this draft or its user-input revision.
            // Retire that work before the same-key fast path; otherwise its
            // later rejection leaves the attempted latch blocking this draft.
            let epoch = self.current_epoch();
            if self
                .preparing
                .as_ref()
                .is_some_and(|p| p.lease.epoch != epoch)
                || self
                    .request
                    .as_ref()
                    .is_some_and(|request| request.lease.epoch != epoch)
            {
                if snapshot.app_id == WHATSAPP_APP_ID {
                    self.whatsapp_diagnostic.last_revocation = DiagnosticRevocation::Epoch;
                    let count = &mut self.whatsapp_diagnostic.counters.revoked_epochs;
                    *count = count.saturating_add(1);
                }
                self.revoke_inflight(false, Some(&snapshot));
            }
            let changed = previous.as_ref().is_some_and(|p| p != &snapshot);
            self.candidate = Some(snapshot.clone());
            if changed
                || self.redraw_pending
                || self
                    .claims
                    .iter()
                    .any(|c| c.revision != self.candidate_revision)
            {
                self.refresh_writing_review_geometry(&snapshot);
                self.disarm();
                self.redraw_pending = false;
                if self.correction.is_some() {
                    self.publish_correction_geometry(&snapshot);
                } else if !self.suggestion.text.is_empty() {
                    self.suggestion.snapshot = Some(snapshot.clone());
                    self.publish_completion();
                } else if self.choices.is_some() {
                    if let Some(c) = &mut self.choices {
                        c.snapshot = snapshot.clone();
                    }
                    self.publish_choices();
                }
                self.publish_caret(&snapshot);
            }
            return;
        }
        if let Some(p) = previous
            .as_ref()
            .filter(|p| p.app_id == WHATSAPP_APP_ID && p.field_id == snapshot.field_id)
        {
            let changed = if p.text != snapshot.text {
                "new draft: text changed"
            } else if p.caret != snapshot.caret {
                "new draft: caret moved"
            } else if p.selection_length != snapshot.selection_length {
                "new draft: selection changed"
            } else if p.multiline != snapshot.multiline {
                "new draft: multiline flag flipped"
            } else if p.can_replace != snapshot.can_replace {
                "new draft: can_replace flipped"
            } else if p.can_replace_emoji != snapshot.can_replace_emoji {
                "new draft: can_replace_emoji flipped"
            } else if p.on_demand_only != snapshot.on_demand_only {
                "new draft: on_demand_only flipped"
            } else if p.protected != snapshot.protected {
                "new draft: protected flipped"
            } else if !p.same_authority(&snapshot) {
                "new draft: window authority changed"
            } else {
                "new draft: other"
            };
            self.whatsapp_step(changed, line!());
        }
        self.bump_epoch();
        self.clear_writing_review(false);
        self.attempted = None;
        self.failed_correction = None;
        let now = self.now();
        self.candidate_since = now;
        if previous
            .as_ref()
            .is_some_and(|p| p.app_id == snapshot.app_id && p.field_id == snapshot.field_id)
            && let Some(at) = self
                .bridge
                .as_ref()
                .and_then(|bridge| bridge.input_timestamp())
                && at <= now && now.duration_since(at) <= Duration::from_millis(200) {
                    self.candidate_since = at;
                }
        let advance = self.correction.is_none() && self.suggestion.advance(&snapshot);
        self.candidate = Some(snapshot.clone());
        if advance {
            self.begin_diagnostic(WorkKind::RetainedGhost, PresentationLane::Inline);
            let _ = self.worker.cancel();
            self.request = None;
            self.preparing = None;
            self.preparer.cancel();
            self.disarm();
            self.publish_completion();
        } else {
            self.clear(false, true);
        }
        self.publish_caret(&snapshot);
    }
    fn publish_caret(&mut self, s: &Snapshot) {
        if s.has_anchor() {
            self.emit(json!({"type":"caret","rect":s.caret_rect,"field_rect":s.field_rect,"native_anchor":s.native_anchor}));
        } else {
            self.emit(json!({"type":"clear","hide_accessory":true}));
        }
    }
    fn presentation_event(
        &self,
        s: &Snapshot,
        text: &str,
        mode: &str,
        choices: &[String],
    ) -> Value {
        json!({"type":"suggestion","key":s.key(),"authority":s.authority(),"revision":self.candidate_revision,"text":text,"mode":mode,
            "rect":s.anchor_rect(),"field_rect":s.field_rect,"field_anchor":s.caret_rect.is_none(),"native_anchor":s.native_anchor,
            "inline":mode == "completion" || mode == "correction","render":s.inline_render,"choices":choices})
    }
    fn completion_advance(
        &self,
        key: &SnapshotKey,
        authority: &Authority,
    ) -> Option<(&Snapshot, &str)> {
        self.advance
            .as_ref()
            .filter(|(k, a, geometry, _)| k == key && a == authority && geometry.inline_safe())
            .map(|(_, _, geometry, text)| (geometry, text.as_str()))
    }
    fn publish_completion(&mut self) {
        self.claims.retain(|c| c.mode != "completion");
        self.completion_offer = None;
        self.refresh_arming();
        let Some(s) = self.suggestion.snapshot.clone() else {
            return;
        };
        let fallback = (!s.inline_safe())
            .then(|| self.completion_advance(&s.key(), &s.authority()))
            .flatten();
        let (geometry, accepted) = if let Some(fallback) = fallback {
            fallback
        } else {
            self.advance = None;
            (&s, "")
        };
        if self.suggestion.text.is_empty() || !geometry.inline_safe() {
            self.emit(json!({"type":"clear"}));
            return;
        }
        let choices = self
            .choices
            .as_ref()
            .filter(|c| c.anchored && c.snapshot.same_key(&s) && c.snapshot.same_authority(&s))
            .map_or(&[][..], |c| c.values.as_slice());
        let mut event = self.presentation_event(&s, &self.suggestion.text, "completion", choices);
        event["rect"] = json!(geometry.anchor_rect());
        event["field_rect"] = json!(geometry.field_rect);
        event["native_anchor"] = json!(geometry.native_anchor);
        event["render"] = json!(geometry.inline_render);
        if !accepted.is_empty() {
            event["advance"] = json!(accepted);
        }
        if !choices.is_empty() {
            event["choices_mode"] = json!("alternatives");
        }
        self.completion_serial = self
            .completion_serial
            .checked_add(1)
            .expect("completion presentation sequence exhausted");
        // Overlays echo this existing field. Bind their acknowledgement to
        // this emitted view, independently of the native user-input revision.
        event["revision"] = json!(self.completion_serial);
        self.completion_offer = Some(CompletionOffer {
            epoch: self.current_epoch(),
            revision: self.candidate_revision,
            serial: self.completion_serial,
        });
        self.emit(event);
        self.whatsapp_stage(DiagnosticStage::Offered);
    }
    fn publish_choices(&mut self) {
        self.claims
            .retain(|c| !matches!(c.mode.as_str(), "alternatives" | "synonyms" | "emoji"));
        self.refresh_arming();
        let Some(c) = &self.choices else {
            return;
        };
        if c.anchored {
            self.publish_completion();
            return;
        }
        if !c.snapshot.has_anchor() || c.values.is_empty() {
            return;
        }
        let event = self.presentation_event(&c.snapshot, &c.values[0], &c.mode, &c.values);
        self.emit(event);
        self.whatsapp_stage(DiagnosticStage::Offered);
    }
    fn set_choices(
        &mut self,
        s: Snapshot,
        mut values: Vec<String>,
        mode: &str,
        start: usize,
        length: usize,
        anchored: bool,
    ) {
        let replacement_allowed = if mode == "emoji" {
            self.can_replace_emoji(&s)
        } else {
            self.can_replace(&s)
        };
        if (mode == "emoji" || mode == "synonyms" || length != 0 || start != s.caret)
            && !replacement_allowed
        {
            return;
        }
        values.truncate(5);
        if values.is_empty() {
            return;
        }
        if !anchored {
            self.finish_diagnostic(PresentationLane::Inline, Outcome::Superseded);
            self.suggestion.invalidate();
            self.completion_counted = false;
            self.disarm();
        }
        self.choices = Some(Choices {
            snapshot: s,
            values,
            mode: mode.into(),
            start,
            length,
            anchored,
        });
        self.publish_choices();
    }
    fn can_replace(&self, s: &Snapshot) -> bool {
        s.can_replace
            && self
                .bridge
                .as_ref()
                .is_some_and(|bridge| bridge.atomic_replacement_supported())
    }
    fn can_replace_emoji(&self, s: &Snapshot) -> bool {
        (s.can_replace || s.can_replace_emoji)
            && self
                .bridge
                .as_ref()
                .is_some_and(|bridge| bridge.atomic_replacement_supported())
    }
    fn assess(&self, s: &Snapshot) -> Option<SpellingResult> {
        self.spelling
            .as_ref()
            .and_then(|service| service.assess(s))
            .filter(|r| r.matches(s))
    }
    fn typo_active(&self, s: &Snapshot) -> bool {
        self.config.typo_suppression || (self.config.typo_fixes && self.can_replace(s))
    }
    fn completion_blocked(&self, s: &Snapshot) -> Option<bool> {
        if !self.typo_active(s) {
            return Some(false);
        }
        if self
            .correction
            .as_ref()
            .is_some_and(|(before, _)| before.same_key(s) && before.same_authority(s))
        {
            return Some(true);
        }
        self.assess(s)
            .map(|r| r.suspected && self.config.typo_suppression)
    }
    fn show_correction(&mut self, s: &Snapshot, result: SpellingResult) -> bool {
        if !self.config.typo_fixes
            || result.replacement.is_empty()
            || !self.can_replace(s)
            || !result.matches(s)
        {
            return false;
        }
        if self.attempted(s, "correction") && self.correction.is_none() {
            return false;
        }
        if self
            .correction
            .as_ref()
            .is_some_and(|(before, _)| before.same_key(s) && before.same_authority(s))
        {
            return true;
        }
        if self
            .failed_correction
            .as_ref()
            .is_some_and(|(k, a)| *k == s.key() && *a == s.authority())
        {
            return false;
        }
        let rect = self
            .bridge
            .as_mut()
            .and_then(|bridge| {
                bridge
                    .range_rect(s, result.start, result.length)
                    .ok()
                    .flatten()
            })
            .filter(valid_rect);
        if rect.is_none() || !s.inline_safe() || s.inline_render.is_none() {
            self.failed_correction = Some((s.key(), s.authority()));
            return false;
        }
        self.clear_work(false, true);
        self.mark_attempt(s, "correction");
        self.correction = Some((s.clone(), result));
        self.publish_correction(s, rect);
        true
    }
    fn publish_correction_geometry(&mut self, s: &Snapshot) {
        let Some((_, result)) = &self.correction else {
            return;
        };
        let rect = self
            .bridge
            .as_mut()
            .and_then(|bridge| {
                bridge
                    .range_rect(s, result.start, result.length)
                    .ok()
                    .flatten()
            })
            .filter(valid_rect);
        self.publish_correction(s, rect);
    }
    fn publish_correction(&mut self, s: &Snapshot, rect: Option<core::Rect>) {
        self.claims.retain(|c| c.mode != "correction");
        let Some((_, result)) = self.correction.clone() else {
            return;
        };
        let Some(rect) = rect else {
            self.correction = None;
            self.emit(json!({"type":"clear"}));
            return;
        };
        if !s.inline_safe() || s.inline_render.is_none() || !result.matches(s) {
            self.correction = None;
            self.emit(json!({"type":"clear"}));
            return;
        }
        self.correction = Some((s.clone(), result.clone()));
        let mut event = self.presentation_event(s, &result.replacement, "correction", &[]);
        event["correction"] = json!({"start":result.start,"length":result.length,"word":result.word,"replacement":result.replacement,"language":result.language,"rect":rect});
        self.emit(event);
    }
    fn length(&self) -> String {
        if self.on_battery && self.config.battery_shorter {
            features::shorter_length(&self.config.completion_length)
        } else {
            self.config.completion_length.clone()
        }
    }
    fn effective_config(&mut self, mode: &str) -> Config {
        let mut c = self.native_config();
        scope_context(
            &mut c,
            &self.app,
            &self.host,
            self.browser_apps.contains(&self.app),
        );
        c.completion_length = self.length();
        c.max_tokens = if mode == "completion" {
            c.max_tokens
                .min(features::length_profile(&c.completion_length).0)
        } else {
            128
        };
        if self.on_battery && c.backend == "gguf" && c.battery_model != "same" {
            match models::get_preset(&c.battery_model)
                .ok()
                .filter(|p| models::is_installed(p))
            {
                Some(p) => {
                    if let Ok(path) = models::model_path(p) {
                        c.model_path = path.to_string_lossy().into();
                        c.prompt_style = p.prompt_style.clone();
                        c.model_id = p.id.clone();
                    }
                }
                None => {
                    self.error =
                        "The battery model is not installed; the selected model is still used."
                            .into()
                }
            }
        }
        c
    }
    fn submit(&mut self, s: &Snapshot, mode: &str, anchor: String) -> bool {
        self.finish_continuation_work();
        if mode == "completion" && !s.inline_safe() {
            return false;
        }
        if matches!(mode, "emoji" | "synonyms") && !self.can_replace(s) {
            return false;
        }
        let config = self.effective_config(mode);
        if config
            .resolve_instructions(
                &s.app_id,
                &s.domain,
                self.browser_apps.contains(&s.app_id)
                    && config.app_rules.iter().any(|(scope, rule)| {
                        scope.starts_with("domain:") && rule.contains_key("custom_instructions")
                    }),
            )
            .is_err()
        {
            self.clear_continuation();
            self.mark_attempt(s, mode);
            let lane = if mode == "completion" {
                PresentationLane::Inline
            } else {
                PresentationLane::Chooser
            };
            self.begin_diagnostic(
                if mode == "completion" {
                    WorkKind::Generated
                } else {
                    WorkKind::Alternative
                },
                lane,
            );
            self.finish_diagnostic(lane, Outcome::PrivacyDenied);
            return false;
        }
        if mode == "synonyms" && config.backend == "gguf" && config.prompt_style != "writing" {
            self.mark_attempt(s, mode);
            return false;
        }
        let anchored = mode == "alternatives"
            && !anchor.is_empty()
            && self
                .suggestion
                .snapshot
                .as_ref()
                .is_some_and(|p| p.same_key(s) && p.same_authority(s));
        if anchored {
            self.bump_epoch();
            self.disarm();
            let _ = self.worker.cancel();
            self.request = None;
            self.preparer.cancel();
            self.choices = None;
            self.publish_completion();
        } else {
            // Scheduling this exact unchanged lease is a consumer handoff, not
            // a focus/policy revocation. Do not discard its bounded prefetch.
            // Spelling is also keyed to this draft and authority. Revoking
            // clear() invalidates it; this handoff must not make the first
            // result wait for the same spelling assessment a second time.
            let preserve_context = self.preparing.is_none()
                && self.request.is_none()
                && self
                    .context_prefetched
                    .as_ref()
                    .is_some_and(|(key, authority, epoch, at)| {
                        *key == s.key()
                            && *authority == s.authority()
                            && *epoch == self.current_epoch()
                            && self.now().saturating_duration_since(*at) < Duration::from_secs(2)
                    });
            self.clear_work_state(false, true, preserve_context);
            self.completion_counted = false;
        }
        self.begin_diagnostic(
            if mode == "completion" {
                WorkKind::Generated
            } else {
                WorkKind::Alternative
            },
            if mode == "completion" {
                PresentationLane::Inline
            } else {
                PresentationLane::Chooser
            },
        );
        self.error.clear();
        self.serial = self
            .serial
            .checked_add(1)
            .expect("request identifier exhausted");
        self.mark_attempt(s, mode);
        self.preparing = Some(PendingPreparation {
            token: self.serial,
            lease: Lease {
                snapshot: s.clone(),
                epoch: self.current_epoch(),
                revision: self.candidate_revision,
            },
            mode: mode.into(),
            anchor: if anchored { anchor } else { String::new() },
            config,
            native_pending: true,
        });
        self.whatsapp_stage(DiagnosticStage::Scheduled);
        self.whatsapp_state();
        true
    }
    fn advance_preparation(&mut self) {
        // Main thread acquires metadata only. The context owner independently
        // reacquires AX handles and fences every phase; no AppKit/TIS is moved.
        if self.preparing.as_ref().is_some_and(|p| p.native_pending) {
            let mut p = self.preparing.take().expect("preparation");
            let current = self.capture();
            if !current
                .as_ref()
                .is_some_and(|s| p.lease.matches(s, self.current_epoch()) && s.has_anchor())
            {
                self.whatsapp_revocation(&p.lease, current.as_ref());
                self.revoke_inflight(true, current.as_ref());
                return;
            }
            let context_ticket = if (p.config.screen_context || p.config.screenshot_context)
                && !p.lease.snapshot.prefix().trim().is_empty()
                && p.lease.snapshot.selection_length == 0
                && !p.lease.snapshot.window_id.is_empty()
                && !p.lease.snapshot.window_revision.is_empty()
            {
                self.context_status = "pending".into();
                self.bridge.as_mut().and_then(|bridge| {
                    self.readers
                        .context_ticket(&p.lease.snapshot, &mut **bridge)
                        .ok()
                        .flatten()
                })
            } else {
                None
            };
            let authorization_ticket = if p.config.clipboard_context
                || (p.config.personalization_strength != 0
                    && history_use_allowed(
                        &p.config,
                        &p.lease.snapshot.app_id,
                        &p.lease.snapshot.domain,
                    )) {
                self.bridge.as_mut().and_then(|bridge| {
                    self.readers
                        .context_ticket(&p.lease.snapshot, &mut **bridge)
                        .ok()
                        .flatten()
                })
            } else {
                None
            };
            let current = self.capture();
            if !current
                .as_ref()
                .is_some_and(|s| p.lease.matches(s, self.current_epoch()))
            {
                self.whatsapp_revocation(&p.lease, current.as_ref());
                self.revoke_inflight(true, current.as_ref());
                return;
            }
            if p.lease.snapshot.app_id == WHATSAPP_APP_ID {
                self.whatsapp_diagnostic.last_screen_ticket_available =
                    Some(context_ticket.is_some());
                self.whatsapp_diagnostic.last_authorization_ticket_available =
                    Some(authorization_ticket.is_some());
            }
            p.native_pending = false;
            let mut hard_disabled_apps = BTreeSet::new();
            for (scope, (enabled, expires)) in &self.temporary {
                if !enabled && self.now() < *expires
                    && let Some(app) = scope.strip_prefix("app:") {
                        hard_disabled_apps.insert(app.to_owned());
                    }
            }
            if !self.escape_app.is_empty() {
                hard_disabled_apps.insert(self.escape_app.clone());
            }
            self.preparer.submit(Preparation {
                token: p.token,
                epoch: p.lease.epoch,
                snapshot: p.lease.snapshot.clone(),
                config: p.config.clone(),
                mode: p.mode.clone(),
                anchor: p.anchor.clone(),
                references: Vec::new(),
                context_ticket,
                authorization_ticket,
                hard_disabled_apps,
                browser_apps: self.browser_apps.clone(),
            });
            self.preparing = Some(p);
            self.whatsapp_stage(DiagnosticStage::PreparationQueued);
            self.whatsapp_state();
        }
        for mut prepared in self.preparer.poll() {
            let Some(p) = self.preparing.take() else {
                continue;
            };
            if prepared.token != p.token || prepared.epoch != p.lease.epoch {
                self.preparing = Some(p);
                continue;
            }
            self.whatsapp_stage(DiagnosticStage::Prepared);
            let current = self.capture();
            if !current.as_ref().is_some_and(|s| {
                p.lease.matches(s, self.current_epoch())
                    && s.has_anchor()
                    && (p.mode != "completion" || s.inline_safe())
            }) {
                self.whatsapp_revocation(&p.lease, current.as_ref());
                self.revoke_inflight(true, current.as_ref());
                continue;
            }
            let c = self.effective_config(&p.mode);
            if prepared.reference_expires.is_some_and(|at| self.now() > at) {
                prepared.options.context.clear();
                prepared.reference_expires = None;
                prepared.context_diagnostic.attachment = ContextAttachmentOutcome::Expired;
            }
            if c.provider_identity() != p.config.provider_identity()
                || c.prompt_style != p.config.prompt_style
            {
                self.attempted = None;
                continue;
            }
            self.error = prepared.warning;
            if self.context_status != "error" {
                self.context_status = prepared.context_status;
            }
            let s = &p.lease.snapshot;
            match self.worker.submit(
                &c,
                last(s.prefix(), c.context_chars as usize),
                &first(s.selection_suffix(), c.context_chars as usize),
                &prepared.options,
            ) {
                Ok(id) => {
                    let lane = if p.mode == "completion" {
                        PresentationLane::Inline
                    } else {
                        PresentationLane::Chooser
                    };
                    if let Some(trace) = self.diagnostic_traces[lane as usize] {
                        locked(&self.diagnostics).bind_request(trace, id);
                    }
                    self.diagnostic_stage(&p.mode, Stage::Preparation);
                    if s.app_id == WHATSAPP_APP_ID {
                        self.whatsapp_diagnostic.last_context_attached =
                            Some(!prepared.options.context.is_empty());
                        self.whatsapp_diagnostic.last_context_read_ready = Some(
                            prepared.context_diagnostic.screen == ContextCollectorOutcome::Ready
                                || prepared.context_diagnostic.clipboard
                                    == ContextCollectorOutcome::Ready,
                        );
                        self.whatsapp_diagnostic.last_context_preparation =
                            Some(prepared.context_diagnostic);
                        self.whatsapp_diagnostic.last_request_id = Some(id);
                        self.whatsapp_diagnostic.last_request_terminal = None;
                        self.whatsapp_diagnostic.last_submission_mode =
                            DiagnosticMode::from_mode(&p.mode);
                    }
                    self.request = Some(Request {
                        id,
                        lease: p.lease,
                        generation: self.suggestion.generation,
                        mode: p.mode,
                        length: c.completion_length.clone(),
                        pending_text: None,
                        final_: false,
                        proceeded: false,
                        reference_expires: prepared.reference_expires,
                        provider_identity: c.provider_identity(),
                        prompt_style: c.prompt_style.clone(),
                    });
                    self.whatsapp_stage(DiagnosticStage::Submitted);
                    self.whatsapp_state();
                    self.whatsapp_worker();
                }
                Err(_) => {
                    self.whatsapp_stage(DiagnosticStage::SubmissionError);
                    self.whatsapp_worker();
                    self.fail("Local inference submission");
                }
            }
        }
    }
    fn consume_results(&mut self) {
        let events = self.worker.poll();
        if !events.is_empty() {
            let fresh = self.capture_observation(None);
            self.observe_capture(fresh);
        }
        for event in events {
            let Some(mut request) = self.request.take() else {
                if self.whatsapp_diagnostic.last_request_id == Some(event.id) {
                    let count = &mut self.whatsapp_diagnostic.counters.stale_worker_events;
                    *count = count.saturating_add(1);
                }
                continue;
            };
            if event.id != request.id {
                if request.lease.snapshot.app_id == WHATSAPP_APP_ID {
                    let count = &mut self.whatsapp_diagnostic.counters.stale_worker_events;
                    *count = count.saturating_add(1);
                }
                self.request = Some(request);
                continue;
            }
            let current = self.candidate.clone();
            if !self.active()
                || !current
                    .as_ref()
                    .is_some_and(|s| request.lease.matches(s, self.current_epoch()))
            {
                self.whatsapp_revocation(&request.lease, current.as_ref());
                self.revoke_inflight(true, current.as_ref());
                continue;
            }
            let current = current.expect("current lease");
            if request.mode == writing_review::MODE {
                self.consume_writing_review(event, request, &current);
                continue;
            }
            match event.kind.as_str() {
                "ready" => {
                    self.diagnostic_stage(&request.mode, Stage::Ready);
                    self.whatsapp_stage(DiagnosticStage::Ready);
                    self.whatsapp_worker();
                    let effective = self.effective_config(&request.mode);
                    if request.reference_expires.is_some_and(|at| self.now() > at)
                        || effective.provider_identity() != request.provider_identity
                        || effective.prompt_style != request.prompt_style
                        || effective.completion_length != request.length
                    {
                        self.submit(&current, &request.mode, self.suggestion.text.clone());
                        continue;
                    }
                    let fresh = self.capture();
                    if fresh.as_ref().is_some_and(|s| {
                        request.lease.matches(s, self.current_epoch())
                            && Some(request.lease.revision) == self.user_revision()
                            && s.has_anchor()
                            && (request.mode != "completion" || s.inline_safe())
                    }) {
                        if self.worker.proceed(request.id).is_ok() {
                            request.proceeded = true;
                            self.request = Some(request);
                            self.whatsapp_stage(DiagnosticStage::Proceeded);
                            self.whatsapp_state();
                            self.whatsapp_worker();
                        } else {
                            self.fail("Local inference authorization");
                            self.clear_work(false, true);
                        }
                    } else {
                        self.whatsapp_revocation(&request.lease, fresh.as_ref());
                        self.revoke_inflight(true, fresh.as_ref());
                    }
                }
                "result" if request.proceeded => {
                    self.whatsapp_stage(DiagnosticStage::Result);
                    self.whatsapp_worker();
                    if request.mode == "completion" {
                        request.pending_text = Some(if request.length == "word" {
                            features::current_word_only(current.prefix(), &event.text)
                        } else {
                            event.text
                        });
                        request.final_ |= event.final_;
                        self.request = Some(request);
                        self.publish_pending_completion();
                    } else if event.final_ {
                        let mode = request.mode.clone();
                        let mut choices = features::parse_choices(&event.text, 5);
                        if mode == "synonyms" {
                            let selected = core::casefold(current.selected_text());
                            choices.retain(|c| core::casefold(c) != selected);
                        }
                        let anchored = mode == "alternatives"
                            && !self.suggestion.text.is_empty()
                            && self.suggestion.snapshot.as_ref().is_some_and(|s| {
                                s.same_key(&current) && s.same_authority(&current)
                            });
                        let length = if mode == "synonyms" {
                            current.selection_length
                        } else {
                            0
                        };
                        let start = current.caret;
                        if choices.is_empty() {
                            self.finish_diagnostic(PresentationLane::Chooser, Outcome::NoOffer);
                        }
                        self.set_choices(current, choices, &mode, start, length, anchored);
                    } else {
                        self.request = Some(request);
                    }
                }
                "error" => {
                    self.finish_diagnostics(Outcome::ProviderFailed);
                    self.whatsapp_stage(DiagnosticStage::WorkerError);
                    self.whatsapp_worker();
                    self.fail("Local inference");
                    self.clear_work(false, false);
                }
                "done" => {
                    request.final_ = true;
                    if request.pending_text.is_some() {
                        self.request = Some(request);
                        self.publish_pending_completion();
                    } else if self.suggestion.text.is_empty() {
                        self.finish_continuation_work();
                    }
                }
                _ => self.request = Some(request),
            }
        }
        self.publish_pending_completion();
    }
    fn publish_pending_completion(&mut self) {
        let Some(mut request) = self.request.take() else {
            return;
        };
        let Some(s) = self.candidate.clone() else {
            return;
        };
        if !request.lease.matches(&s, self.current_epoch()) {
            self.whatsapp_revocation(&request.lease, Some(&s));
            self.revoke_inflight(true, Some(&s));
            return;
        }
        if request.mode != "completion" || request.pending_text.is_none() {
            self.request = Some(request);
            return;
        }
        match self.completion_blocked(&s) {
            None => {
                self.request = Some(request);
            } // R7: final text remains owned until verdict.
            Some(true) => {
                self.finish_continuation_work();
                if request.final_ {
                    self.finish_diagnostic(PresentationLane::Inline, Outcome::Ineligible);
                }
                if !request.final_ {
                    self.request = Some(request);
                }
            }
            Some(false) => {
                let fresh = self.capture();
                if !fresh.as_ref().is_some_and(|current| {
                    request.lease.matches(current, self.current_epoch()) && current.inline_safe()
                }) {
                    self.whatsapp_revocation(&request.lease, fresh.as_ref());
                    self.revoke_inflight(true, fresh.as_ref());
                    return;
                }
                let text = request.pending_text.take().expect("pending text");
                // A publication owns its pending receipt as well as an already
                // acknowledged one. Finality alone does not change acceptance;
                // text (including generated whitespace), geometry and native
                // authority do. Keep an identical pending view acknowledgeable.
                let identical_publication = request.generation == self.suggestion.generation
                    && text == self.suggestion.text
                    && fresh.as_ref() == Some(&s)
                    && self.suggestion.snapshot.as_ref() == Some(&s)
                    && self.completion_offer.is_some_and(|offer| {
                        offer.epoch == self.current_epoch()
                            && offer.revision == self.candidate_revision
                            && Some(offer.revision) == self.user_revision()
                    });
                if identical_publication {
                    if !request.final_ {
                        self.request = Some(request);
                    }
                    return;
                }
                if text.is_empty() && request.final_ {
                    self.finish_continuation_work();
                    self.finish_diagnostic(PresentationLane::Inline, Outcome::NoOffer);
                }
                if self.suggestion.offer(request.generation, s, text) {
                    self.publish_completion();
                }
                if !request.final_ {
                    self.request = Some(request);
                }
            }
        }
    }
    fn has_accepted_remainder(&self) -> bool {
        // The current completion has already recorded its first accepted word.
        self.completion_counted && !self.suggestion.text.is_empty()
    }
    fn schedule(&mut self, s: &Snapshot) {
        if s.app_id == WHATSAPP_APP_ID {
            self.whatsapp_diagnostic.last_schedule_eligible = Some(false);
            self.whatsapp_diagnostic.last_spelling_pending = false;
            self.whatsapp_diagnostic.last_spelling_suspected = None;
        }
        if !self.active()
            || s.on_demand_only
            || self.field_paused(s)
            || self.pending_edit.is_some()
            || !s.has_anchor()
            || self.has_accepted_remainder()
        {
            return;
        }
        if self
            .uncertain_provenance
            .as_ref()
            .is_some_and(|(authority, revision)| {
                *authority == s.authority() && Some(*revision) == self.user_revision()
            })
        {
            return;
        }
        let selected = selected_word(s);
        let mut mode = if selected.is_empty() {
            "completion"
        } else {
            "synonyms"
        };
        let mut eligible = if !selected.is_empty() {
            self.can_replace(s)
                && self.config.synonyms_enabled
                && self.config.synonyms_mode == "selection"
        } else {
            self.completion_eligible(s)
        };
        if self.can_replace_emoji(s) && selected.is_empty() && s.eligible(1)
            && let Some((suffix, choices)) = features::emoji_choices(s.prefix(), &self.config) {
                if !suffix.is_empty()
                    && s.prefix().ends_with(&suffix)
                    && !self.attempted(s, "emoji")
                {
                    self.clear(false, true);
                    self.mark_attempt(s, "emoji");
                    self.set_choices(
                        s.clone(),
                        choices,
                        "emoji",
                        s.caret - suffix.chars().count(),
                        suffix.chars().count(),
                        false,
                    );
                }
                return;
            }
        if selected.is_empty() && self.typo_active(s) && s.eligible(1) {
            let assessment = self.assess(s);
            if s.app_id == WHATSAPP_APP_ID {
                self.whatsapp_diagnostic.last_spelling_pending = assessment.is_none();
                self.whatsapp_diagnostic.last_spelling_suspected =
                    assessment.as_ref().map(|r| r.suspected);
            }
            match assessment {
                None => eligible = false,
                Some(result) if result.suspected => {
                    if !self.attempted(s, "correction") && self.show_correction(s, result) {
                        eligible = false;
                    }
                    if self.config.typo_suppression {
                        self.finish_continuation_work();
                        eligible = false;
                    }
                }
                _ => {}
            }
        }
        if self.config.alternatives_enabled
            && self.config.alternatives_mode == "pause"
            && selected.is_empty()
            && self.request.is_none()
            && self.preparing.is_none()
            && !self.suggestion.text.is_empty()
            && self.correction.is_none()
            && self.claims.iter().any(|c| c.mode == "completion")
            && !self.attempted(s, "alternatives")
            && self.now().duration_since(self.candidate_since)
                >= Duration::from_millis(self.config.alternatives_delay_ms.into())
        {
            self.submit(s, "alternatives", self.suggestion.text.clone());
            return;
        }
        if self.on_battery && self.config.battery_on_demand {
            eligible = false;
        }
        if s.app_id == WHATSAPP_APP_ID {
            self.whatsapp_diagnostic.last_schedule_eligible = Some(eligible);
        }
        let delay = if mode == "synonyms" {
            Duration::from_millis(self.config.synonyms_delay_ms.into())
        } else {
            let ordinary = Duration::from_millis(self.config.debounce_ms.into());
            if self.continuation.as_ref().is_some_and(|guard| {
                guard.is_field_reservation() && self.continuation_scope_matches(guard, s)
            }) {
                ordinary.max(WHATSAPP_TAB_SETTLE)
            } else {
                ordinary
            }
        };
        if eligible
            && self.now().duration_since(self.candidate_since) >= delay
            && !self.attempted(s, mode)
            && (mode != "completion"
                || (self.suggestion.text.is_empty() && self.correction.is_none()))
        {
            if !selected.is_empty() {
                mode = "synonyms";
            }
            // Timed guards cross only this automatic renewal handoff. WhatsApp
            // field intent also survives same-scope model turnover through
            // clear_work_state; scope and policy clears still revoke both.
            let continuation = if mode == "completion" {
                self.continuation.take()
            } else {
                None
            };
            let hold = if continuation.is_some() {
                self.whatsapp_tab_hold.take()
            } else {
                None
            };
            if self.submit(s, mode, String::new()) {
                self.continuation =
                    continuation.filter(|guard| self.continuation_scope_matches(guard, s));
                self.restore_tab_hold(hold);
            }
        }
    }
    fn prepare_models(&mut self) {
        if !self.active() || (self.on_battery && self.config.battery_on_demand) {
            self.resident = None;
            return;
        }
        if self.has_accepted_remainder() {
            return;
        }
        if self.config.idle_release_seconds == 0 {
            let c = self.effective_config("completion");
            let identity = c.provider_identity();
            if self.resident.as_ref() != Some(&identity) {
                self.resident = Some(identity);
                if self.worker.prepare(&c).is_err() {
                    self.fail("Model preparation");
                }
            }
        }
        let Some(s) = self.candidate.as_ref() else {
            return;
        };
        let empty_native = s.text.is_empty()
            && s.caret == 0
            && s.window_pid > 0
            && !s.window_id.is_empty()
            && s.field_rect.as_ref().is_some_and(valid_rect);
        if s.protected
            || !s.multiline
            || (!s.inline_safe() && !empty_native)
            || !s.has_anchor()
            || s.selection_length != 0
            || s.on_demand_only
            || self.field_paused(s)
        {
            return;
        }
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(s.text.as_ref(), &mut hash);
        let fingerprint = std::hash::Hasher::finish(&hash);
        if self
            .model_activity
            .as_ref()
            .is_some_and(|(text, authority, revision, caret)| {
                *text == fingerprint
                    && authority_matches(authority, s)
                    && *revision == self.candidate_revision
                    && *caret == s.caret
            })
        {
            return;
        }
        self.model_activity = Some((fingerprint, s.authority(), self.candidate_revision, s.caret));
        let c = self.effective_config("completion");
        if self.worker.prepare(&c).is_err() {
            self.fail("Model preparation");
        }
    }
    fn release_model(&mut self) {
        self.resident = None;
        self.model_activity = None;
        if self.config_apply.is_some() {
            self.retire_config_apply(ConfigApplyReceipt::Cancelled);
            return;
        }
        match self.worker.release() {
            Ok(ticket) => {
                if self.config_retiring.is_some() {
                    self.config_retiring = Some(ticket);
                }
                if let Some((current, _, _)) = &mut self.retention_pending {
                    *current = ticket;
                }
            }
            Err(_) => self.fail("Model release"),
        }
    }
    fn presentation_matches_view(
        &self,
        key: &SnapshotKey,
        authority: &Authority,
        revision: u64,
        mode: &str,
    ) -> bool {
        self.candidate
            .as_ref()
            .is_some_and(|s| s.key() == *key && s.authority() == *authority)
            && if mode == "completion"
                || (mode == "alternatives" && self.choices.as_ref().is_some_and(|c| c.anchored))
            {
                self.completion_offer
                    .is_some_and(|offer| offer.serial == revision)
            } else {
                revision == self.candidate_revision
            }
    }
    fn presentation_is_current(
        &self,
        key: &SnapshotKey,
        authority: &Authority,
        revision: u64,
        mode: &str,
    ) -> bool {
        let completion_view = mode == "completion"
            || (mode == "alternatives" && self.choices.as_ref().is_some_and(|c| c.anchored));
        self.presentation_matches_view(key, authority, revision, mode)
            && Some(self.candidate_revision) == self.user_revision()
            && if completion_view {
                self.completion_offer.is_some_and(|offer| {
                    offer.epoch == self.current_epoch() && offer.revision == self.candidate_revision
                }) && !self.input_pending.load(Ordering::Acquire)
                    && self.native_input_revision() == Some(self.input_revision)
            } else {
                true
            }
    }
    fn presentation_choices(
        &self,
        key: &SnapshotKey,
        authority: &Authority,
        visible: &str,
        mode: &str,
    ) -> Option<features::ChoiceMap> {
        if visible.is_empty() {
            return None;
        }
        match mode {
            "completion" => (self.suggestion.snapshot.as_ref().is_some_and(|s| {
                s.key() == *key
                    && s.authority() == *authority
                    && (s.inline_safe() || self.completion_advance(key, authority).is_some())
            }) && self.suggestion.text.starts_with(visible))
            .then_some(features::ChoiceMap::default()),
            "correction" => self
                .correction
                .as_ref()
                .is_some_and(|(s, r)| {
                    s.key() == *key && s.authority() == *authority && r.replacement == visible
                })
                .then_some(features::ChoiceMap::default()),
            "alternatives" | "synonyms" | "emoji" => {
                let choices = self.choices.as_ref().filter(|choices| {
                    choices.mode == mode
                        && choices.snapshot.key() == *key
                        && choices.snapshot.authority() == *authority
                })?;
                features::match_choice_subsequence(&choices.values, visible.split('\n'))
            }
            _ => None,
        }
    }
    fn native_claim_valid(&self, claim: &Claim) -> bool {
        match &claim.evidence {
            PresentationEvidence::Rendered => true,
            PresentationEvidence::NativePreedit(receipt) => {
                self.bridge.as_ref().is_some_and(|bridge| {
                    bridge.client_owns_actions() && bridge.native_preedit_valid(receipt)
                })
            }
            PresentationEvidence::NativeChoices(receipt) => self
                .bridge
                .as_ref()
                .is_some_and(|bridge| bridge.native_choices_valid(receipt)),
        }
    }
    fn present_choices(
        &mut self,
        key: &SnapshotKey,
        authority: &Authority,
        revision: u64,
        anchor: &str,
        mode: &str,
        values: &[String],
    ) -> Result<bool> {
        if !matches!(mode, "alternatives" | "synonyms" | "emoji")
            || !self.native_ready
            || self.stopping
            || self.shortcuts_suspended
            || !self.presentation_is_current(key, authority, revision, mode)
            || !self
                .candidate
                .as_ref()
                .is_some_and(|s| s.native_anchor == anchor)
            || !self
                .choices
                .as_ref()
                .is_some_and(|choices| choices.mode == mode && choices.values == values)
        {
            return Ok(false);
        }
        let receipt = self
            .bridge
            .as_mut()
            .map_or(Ok(None), |bridge| bridge.present_choices(anchor, values))?;
        let Some(receipt) = receipt else {
            return Ok(false);
        };
        let choices =
            features::match_choice_subsequence(values, receipt.values.iter().map(String::as_str));
        let valid = choices.is_some()
            && receipt.anchor == anchor
            && Some(receipt.revision) == self.user_revision()
            && self.presentation_is_current(key, authority, revision, mode)
            && self
                .bridge
                .as_ref()
                .is_some_and(|bridge| bridge.native_choices_valid(&receipt));
        if !valid {
            if let Some(bridge) = &mut self.bridge {
                let _ = bridge.hide_native();
            }
            return Ok(false);
        }
        self.claims.retain(|claim| claim.mode != mode);
        self.claims.push(Arc::new(Claim {
            key: key.clone(),
            authority: authority.clone(),
            revision: self.candidate_revision,
            epoch: self.current_epoch(),
            visible: receipt.values.join("\n"),
            mode: mode.into(),
            choices: choices.unwrap(),
            evidence: PresentationEvidence::NativeChoices(receipt),
        }));
        self.refresh_arming();
        Ok(true)
    }
    fn renew_native_presentations(&mut self) {
        let renew_by = self.now() + Duration::from_millis(100);
        for _ in 0..self.claims.len() {
            let Some(claim) = self
                .claims
                .iter()
                .find(|claim| match &claim.evidence {
                    PresentationEvidence::Rendered => false,
                    PresentationEvidence::NativePreedit(receipt) => receipt.expires_at <= renew_by,
                    PresentationEvidence::NativeChoices(receipt) => receipt.expires_at <= renew_by,
                })
                .cloned()
            else {
                break;
            };
            let view_revision = if claim.mode == "completion"
                || (claim.mode == "alternatives"
                    && self
                        .choices
                        .as_ref()
                        .is_some_and(|choices| choices.anchored))
            {
                self.completion_offer.map(|offer| offer.serial)
            } else {
                Some(claim.revision)
            };
            let renewed = if claim.epoch == self.current_epoch()
                && Some(claim.revision) == self.user_revision()
            {
                if self
                    .bridge
                    .as_ref()
                    .is_some_and(|bridge| bridge.client_owns_actions())
                {
                    Ok(view_revision
                        .and_then(|revision| {
                            self.present_client(&claim.key, &claim.authority, revision, &claim.mode)
                        })
                        .unwrap_or(false))
                } else {
                    match (&claim.evidence, view_revision) {
                        (PresentationEvidence::NativeChoices(receipt), Some(revision)) => {
                            let values = self
                                .choices
                                .as_ref()
                                .map(|choices| choices.values.clone())
                                .unwrap_or_default();
                            self.present_choices(
                                &claim.key,
                                &claim.authority,
                                revision,
                                &receipt.anchor,
                                &claim.mode,
                                &values,
                            )
                        }
                        _ => Ok(false),
                    }
                }
            } else {
                Ok(false)
            };
            if !matches!(renewed, Ok(true)) {
                self.claims
                    .retain(|current| matches!(&current.evidence, PresentationEvidence::Rendered));
                if let Some(bridge) = &mut self.bridge {
                    let _ = bridge.hide_native();
                }
                self.redraw_pending = true;
                self.refresh_arming();
                break;
            }
        }
    }

    fn refresh_arming(&self) {
        let client_owned = self
            .bridge
            .as_ref()
            .is_some_and(|bridge| bridge.client_owns_actions());
        let mut a = locked(&self.armed);
        if self.shortcuts_suspended || self.stopping || client_owned {
            a.claims.clear();
        } else {
            a.claims.clear();
            a.claims.extend(
                self.claims
                    .iter()
                    .filter(|claim| self.native_claim_valid(claim))
                    .cloned(),
            );
        }
        if let Some(candidate) = &self.candidate {
            if a.origin.as_ref().is_none_or(|origin| {
                origin.1 != self.candidate_revision
                    || origin.2 != self.current_epoch()
                    || !origin.0.same_key(candidate)
                    || !origin.0.same_authority(candidate)
            }) {
                a.origin = Some(Arc::new((
                    candidate.clone(),
                    self.candidate_revision,
                    self.current_epoch(),
                )));
            }
        } else {
            a.origin = None;
        }
        a.active = self.active() && self.native_ready && !self.shortcuts_suspended && !client_owned;
        a.continuation = self
            .continuation
            .as_ref()
            .filter(|guard| {
                a.active
                    && !self.input_pending.load(Ordering::Acquire)
                    && self.native_input_revision() == Some(self.input_revision)
                    && self.candidate.as_ref().is_some_and(|s| {
                        self.continuation_scope_matches(guard, s)
                            && self.continuation_allowed(guard, s)
                    })
            })
            .cloned();
        a.alternatives = self.config.alternatives_enabled;
        a.synonyms = self.config.synonyms_enabled
            && self.candidate.as_ref().is_some_and(|s| self.can_replace(s));
        a.escape_passthrough = self.config.escape_behavior == "passthrough";
        a.inflight = self.request.is_some() || self.preparing.is_some();
        a.deferred_accept = a.active && self.deferred_accept_allowed();
        // Unlike the armed reservation, the hold survives the native
        // notifications caused by BroTypist's own edit; real revocations
        // clear the engine reservation and these owner checks.
        a.tab_hold_until = self
            .whatsapp_tab_hold
            .as_ref()
            .filter(|(until, _, _)| {
                a.active
                    && self.now() < *until
                    && self.continuation.is_some()
                    && self.input_claim_valid()
                    && self.secure_input() == Some(false)
            })
            .map(|(until, _, _)| *until);
    }
    fn presentation(
        &mut self,
        key: SnapshotKey,
        authority: Authority,
        revision: u64,
        visible: String,
        mode: String,
    ) {
        let current = self.presentation_is_current(&key, &authority, revision, &mode);
        let choices = self.presentation_choices(&key, &authority, &visible, &mode);
        let valid = current && choices.is_some();
        if key.app_id == WHATSAPP_APP_ID {
            let diagnostic = &mut self.whatsapp_diagnostic;
            diagnostic.observed = true;
            diagnostic.counters.presentation_acks =
                diagnostic.counters.presentation_acks.saturating_add(1);
            diagnostic.last_ack_mode = DiagnosticMode::from_mode(&mode);
            diagnostic.last_ack_visible = !visible.is_empty();
            diagnostic.last_ack_current = current;
            diagnostic.last_ack_accepted = valid && self.native_ready && !self.shortcuts_suspended;
            if diagnostic.last_ack_accepted {
                diagnostic.last_stage = DiagnosticStage::Presented;
                diagnostic.counters.rendered_acks =
                    diagnostic.counters.rendered_acks.saturating_add(1);
            } else {
                diagnostic.last_stage = DiagnosticStage::PresentationRejected;
                diagnostic.counters.rejected_acks =
                    diagnostic.counters.rejected_acks.saturating_add(1);
            }
        }
        // A receipt can replace or revoke only its own publication. Keep view
        // identity separate from eligibility: current empty/invalid receipts
        // still revoke, including while native input or readiness is invalid.
        if self.presentation_matches_view(&key, &authority, revision, &mode) {
            self.claims.retain(|c| c.mode != mode);
        }
        if valid && self.native_ready && !self.shortcuts_suspended {
            self.claims.push(Arc::new(Claim {
                key,
                authority,
                revision: self.candidate_revision,
                epoch: self.current_epoch(),
                visible,
                mode,
                choices: choices.unwrap(),
                evidence: PresentationEvidence::Rendered,
            }));
        }
        self.refresh_arming();
        self.whatsapp_state();
    }
    fn accept(&mut self, action: &Action, supplied: Option<Arc<Claim>>) -> bool {
        self.clear_continuation();
        self.deferred_remainder = None;
        let Some(current) = self.capture().filter(Snapshot::has_anchor) else {
            self.clear(true, true);
            return false;
        };
        let claim = supplied.or_else(|| match action {
            Action::Choice(_) => self
                .claims
                .iter()
                .find(|c| matches!(c.mode.as_str(), "alternatives" | "emoji" | "synonyms"))
                .cloned(),
            _ => primary_claim_index(&self.claims, false).map(|index| self.claims[index].clone()),
        });
        self.disarm();
        let Some(claim) = claim.filter(|c| {
            c.key == current.key()
                && c.authority == current.authority()
                && Some(c.revision) == self.user_revision()
                && c.epoch == self.current_epoch()
                && self.native_claim_valid(c)
        }) else {
            if current.app_id == WHATSAPP_APP_ID {
                self.whatsapp_step("accept refused: claim not current", line!());
            }
            return false;
        };
        let mut previous_advance = None;
        let (text, start, length, remainder) = if claim.mode == "correction" {
            let Some((s, r)) = &self.correction else {
                return false;
            };
            if !s.same_key(&current)
                || !s.same_authority(&current)
                || !self.can_replace(&current)
                || r.replacement != claim.visible
            {
                return false;
            }
            (r.replacement.clone(), r.start, r.length, None)
        } else if matches!(claim.mode.as_str(), "alternatives" | "synonyms" | "emoji") {
            let Some(c) = &self.choices else {
                return false;
            };
            let displayed = match action {
                Action::Choice(i) => *i,
                _ if c.mode != "alternatives" => 0,
                _ => return false,
            };
            let Some(index) = claim.choices.original_index(displayed) else {
                return false;
            };
            if index >= c.values.len()
                || features::match_choice_subsequence(&c.values, claim.visible.split('\n'))
                    != Some(claim.choices)
                || c.mode != claim.mode
                || !c.snapshot.same_key(&current)
                || !c.snapshot.same_authority(&current)
            {
                return false;
            }
            let replacement_allowed = if c.mode == "emoji" {
                self.can_replace_emoji(&current)
            } else {
                self.can_replace(&current)
            };
            if (c.length != 0
                || c.start != current.caret
                || c.mode == "emoji"
                || c.mode == "synonyms")
                && !replacement_allowed
            {
                return false;
            }
            (c.values[index].clone(), c.start, c.length, None)
        } else {
            // AppKit measures and paints the verified remainder at the last
            // caret plus the committed insertion. Its receipt can authorize
            // those visible words while fresh caret geometry catches up.
            if !current.inline_safe()
                && cfg!(target_os = "macos")
                && matches!(&claim.evidence, PresentationEvidence::Rendered)
            {
                previous_advance = self
                    .completion_advance(&claim.key, &claim.authority)
                    .map(|(geometry, text)| (geometry.clone(), text.to_owned()));
            }
            if (!current.inline_safe() && previous_advance.is_none()) || !current.eligible(1) {
                self.clear(true, true);
                return false;
            }
            let mut proposed = self.suggestion.clone();
            let Some(text) = proposed.accept(
                &current,
                *action == Action::All,
                self.config.trailing_space,
                features::include_punctuation(
                    &self.config.punctuation_mode,
                    *action == Action::All,
                ),
                Some(&claim.visible),
            ) else {
                if current.app_id == WHATSAPP_APP_ID {
                    self.whatsapp_step("accept refused: offer does not continue draft", line!());
                }
                return false;
            };
            (text, current.caret, 0, Some(proposed))
        };
        let Some(expected) = edit_snapshot(&current, start, length, &text) else {
            return false;
        };
        if !self.input_claim_valid() {
            return false;
        }
        if current.app_id == WHATSAPP_APP_ID {
            self.whatsapp_step("accept editing", line!());
        }
        let outcome = self
            .bridge
            .as_mut()
            .ok_or_else(|| anyhow!("Native input is unavailable."))
            .and_then(|bridge| {
                if claim.mode == "emoji" {
                    bridge.replace_emoji_range(&current, start, length, &text)
                } else if start == current.caret && length == 0 {
                    bridge.insert(&current, &text)
                } else {
                    bridge.replace_range(&current, start, length, &text)
                }
            });
        let edit = PendingEdit {
            before: current.clone(),
            expected,
            text,
            start,
            length,
            remainder,
            previous_advance,
            at: self.now(),
            revision: claim.revision,
            mode: claim.mode.clone(),
            trace_id: self.diagnostic_traces[if claim.mode == "completion"
                || claim.mode == "correction"
            {
                PresentationLane::Inline as usize
            } else {
                PresentationLane::Chooser as usize
            }]
            .take(),
        };
        let whatsapp_completion =
            edit.before.app_id == WHATSAPP_APP_ID && edit.mode == "completion";
        if whatsapp_completion {
            let diagnostic = &mut self.whatsapp_diagnostic;
            diagnostic.observed = true;
            diagnostic.last_completion_native_outcome = Some(match &outcome {
                Ok(EditOutcome::Applied(_)) => DiagnosticNativeEditOutcome::Applied,
                Ok(EditOutcome::Dispatched) => DiagnosticNativeEditOutcome::Dispatched,
                Ok(EditOutcome::Indeterminate) => DiagnosticNativeEditOutcome::Indeterminate,
                Ok(EditOutcome::Rejected) => DiagnosticNativeEditOutcome::Rejected,
                Err(_) => DiagnosticNativeEditOutcome::Error,
            });
            diagnostic.planned_completion_whitespace_only = Some(edit.text.trim().is_empty());
            diagnostic.planned_completion_contains_tab = Some(edit.text.contains('\t'));
        }
        match outcome {
            Ok(EditOutcome::Applied(readback)) => {
                if confirmed_edit(&edit, &readback) {
                    self.commit_edit(edit, readback);
                    true
                } else {
                    if whatsapp_completion {
                        self.whatsapp_diagnostic.last_completion_native_outcome =
                            Some(DiagnosticNativeEditOutcome::ReadbackMismatch);
                    }
                    self.finish_trace(edit.trace_id, Outcome::Unknown);
                    self.clear(true, true);
                    self.uncertain_provenance = Some((current.authority(), claim.revision));
                    true
                } // uncertain native call: never replay.
            }
            Ok(EditOutcome::Dispatched) => {
                self.clear(false, true);
                self.uncertain_provenance = Some((current.authority(), claim.revision));
                self.pending_edit = Some(edit);
                self.arm_deferred_accept();
                true
            }
            Ok(EditOutcome::Indeterminate) | Err(_) => {
                self.finish_trace(edit.trace_id, Outcome::Unknown);
                self.clear(true, true);
                self.uncertain_provenance = Some((current.authority(), claim.revision));
                self.mark_attempt(&current, &claim.mode);
                true
            }
            Ok(EditOutcome::Rejected) => {
                self.finish_trace(edit.trace_id, Outcome::AuthorityDenied);
                self.clear(false, true);
                false
            }
        }
    }
    fn observe_pending_edit(&mut self, snapshot: &Snapshot) -> bool {
        let Some(edit) = self.pending_edit.take() else {
            return false;
        };
        if self.now() >= edit.at + PENDING_EDIT_CONFIRMATION_TIMEOUT {
            self.finish_trace(edit.trace_id, Outcome::Unknown);
            return false;
        }
        let selected_range = matches!(edit.mode.as_str(), "emoji" | writing_review::MODE)
            && snapshot.matches_pending_unicode_selection(&edit.before, edit.start, edit.length);
        if confirmed_edit(&edit, snapshot) && self.user_revision() == Some(edit.revision) {
            if edit.mode == writing_review::MODE {
                self.commit_confirmed_edit(edit, snapshot.clone(), true, false);
            } else {
                self.commit_edit(edit, snapshot.clone());
            }
        } else if ((snapshot.same_key(&edit.before) && snapshot.same_authority(&edit.before))
            || selected_range)
            && self.user_revision() == Some(edit.revision)
        {
            self.pending_edit = Some(edit);
            return selected_range;
        } else {
            self.finish_trace(edit.trace_id, Outcome::Unknown);
        }
        // Any unrelated observation expires the uncertain dispatch. Never retry it.
        false
    }
    fn commit_edit(&mut self, edit: PendingEdit, readback: Snapshot) {
        let count_completion = !self.completion_counted;
        self.commit_confirmed_edit(edit, readback, true, count_completion);
    }
    fn commit_confirmed_edit(
        &mut self,
        edit: PendingEdit,
        readback: Snapshot,
        restore_view: bool,
        count_completion: bool,
    ) {
        self.finish_trace(edit.trace_id, Outcome::Accepted);
        let confirmed_draft = readback.clone();
        if edit.before.app_id == WHATSAPP_APP_ID && edit.mode == "completion" {
            let count = &mut self.whatsapp_diagnostic.counters.confirmed_completion_edits;
            *count = count.saturating_add(1);
        }
        if self.config.statistics_enabled {
            self.push_record(Record::Stats {
                app: edit.before.app_id.clone(),
                text: edit.text.clone(),
                completion: count_completion,
            });
        }
        if restore_view && count_completion {
            self.completion_counted = true;
        }
        if self
            .uncertain_provenance
            .as_ref()
            .is_some_and(|(authority, _)| *authority == readback.authority())
        {
            self.uncertain_provenance = None;
        }
        if self.record_allowed(&edit.before.app_id, &edit.before.domain)
            && (restore_view
                || self.session.as_ref().is_some_and(|session| {
                    session.key == edit.before.authority()
                        && session.text.as_str() == edit.before.text.as_ref()
                }))
        {
            self.history_suppressed = None;
            self.observe_session(&edit.before);
            if let Some(session) = &mut self.session {
                if readback.text.scalar_len() <= 32000 {
                    session.authored.splice(
                        edit.start..edit.start + edit.length,
                        std::iter::repeat_n(false, edit.text.chars().count()),
                    );
                    session.text = readback.text.to_string();
                    session.accepted = true;
                    self.queue_session();
                } else {
                    self.finish_session();
                }
            }
        }
        if !restore_view {
            return;
        }
        self.clear(false, true);
        self.candidate = Some(readback.clone());
        if let Some(revision) = self.user_revision() {
            self.candidate_revision = revision;
        }
        self.capture_after = self.now();
        if let Some(mut remainder) = edit.remainder
            && !remainder.text.is_empty() {
                if !readback.inline_safe() {
                    let advance = if edit.before.inline_safe() {
                        Some((edit.before, String::new()))
                    } else {
                        edit.previous_advance
                    };
                    if let Some((geometry, mut accepted)) = advance {
                        accepted.push_str(&edit.text);
                        self.advance =
                            Some((readback.key(), readback.authority(), geometry, accepted));
                    }
                }
                remainder.snapshot = Some(readback.clone());
                self.deferred_remainder = Some(remainder.text.clone());
                self.suggestion = remainder;
                self.begin_diagnostic(WorkKind::RetainedGhost, PresentationLane::Inline);
                self.publish_completion();
            }
        let completion_exhausted = edit.mode == "completion" && self.suggestion.text.is_empty();
        if edit.mode != "completion" || completion_exhausted {
            self.candidate_since = self.now();
        }
        if completion_exhausted {
            // This verified edit created a new draft, not a completed attempt
            // at that draft. Let normal scheduling request its continuation.
            self.attempted = None;
        } else {
            self.mark_attempt(&readback, &edit.mode);
        }
        if edit.mode == "completion" && Some(edit.revision) == self.user_revision() {
            let lifetime = if readback.app_id == WHATSAPP_APP_ID {
                ContinuationLifetime::WhatsAppFieldUntil(self.now() + Duration::from_secs(2))
            } else {
                ContinuationLifetime::RenewalUntil(self.now() + Duration::from_secs(2))
            };
            self.continuation = Some(Arc::new(ContinuationGuard {
                snapshot: readback,
                revision: edit.revision,
                lifetime,
            }));
            if matches!(lifetime, ContinuationLifetime::WhatsAppFieldUntil(_)) {
                // finish_input can synchronously replay the queued Tab before
                // the next owner tick. This early guard authorizes only a
                // freshly revalidated no-op while the remainder repaints.
                locked(&self.armed)
                    .continuation
                    .clone_from(&self.continuation);
                // Native notifications from this very edit may disarm the
                // reservation; this hold is revalidated when each Tab resolves.
                let until = self.now() + WHATSAPP_TAB_HOLD;
                self.whatsapp_tab_hold = Some((until, confirmed_draft, edit.revision));
                locked(&self.armed).tab_hold_until = Some(until);
                self.arm_deferred_accept();
            }
        }
    }
    fn dismiss(&mut self, bypass: bool, claim: Option<Arc<Claim>>) -> bool {
        self.clear_continuation();
        let claim = claim.or_else(|| {
            primary_claim_index(&self.claims, true).map(|index| self.claims[index].clone())
        });
        if let Some(claim) = claim {
            if !self.owns_claim(&claim) || !self.native_claim_valid(&claim) {
                return false;
            }
            let Some(current) = self.capture() else {
                self.clear(true, true);
                return false;
            };
            if current.key() != claim.key
                || current.authority() != claim.authority
                || !self.input_claim_valid()
                || !self.native_claim_valid(&claim)
            {
                self.clear(true, true);
                return false;
            }
            self.finish_diagnostic(
                if claim.mode == "completion" || claim.mode == "correction" {
                    PresentationLane::Inline
                } else {
                    PresentationLane::Chooser
                },
                Outcome::Dismissed,
            );
            return self.finish_dismissal(&current, &claim.mode, bypass, self.now(), true);
        }
        if !bypass && (self.request.is_some() || self.preparing.is_some()) {
            let mode = self
                .request
                .as_ref()
                .map(|r| r.mode.clone())
                .or_else(|| self.preparing.as_ref().map(|p| p.mode.clone()))
                .unwrap_or_else(|| "completion".into());
            if mode == writing_review::MODE {
                let _ = self.worker.cancel();
                self.request = None;
                self.clear_writing_review(false);
                return false;
            }
            let candidate = self.candidate.clone();
            self.clear(false, true);
            if let Some(s) = candidate {
                self.mark_attempt(&s, &mode);
            }
        }
        false
    }
    fn action(
        &mut self,
        action: Action,
        claim: Option<Arc<Claim>>,
        origin: Option<Arc<(Snapshot, u64, u64)>>,
    ) -> bool {
        if self.stopping || self.shortcuts_suspended || !self.input_claim_valid() {
            return false;
        }
        if let Some(origin) = origin {
            if origin.2 != self.current_epoch() {
                return false;
            }
            let current = self.capture();
            if origin.2 != self.current_epoch()
                || Some(origin.1) != self.user_revision()
                || !current
                    .as_ref()
                    .is_some_and(|s| s.same_key(&origin.0) && s.same_authority(&origin.0))
            {
                return false;
            }
            if !self.input_claim_valid() {
                return false;
            }
        }
        match action {
            Action::Word | Action::All | Action::Choice(_) => self.accept(&action, claim),
            Action::Dismiss | Action::Bypass => self.dismiss(action == Action::Bypass, claim),
            Action::Settings => {
                self.emit(json!({"type":"settings","pane":"general"}));
                true
            }
            Action::Quit => {
                self.emit(json!({"type":"quit"}));
                true
            }
            Action::Toggle => {
                if self.config.global_enabled && self.now() < self.paused_until {
                    self.paused_until = self.now();
                    self.attempted = None;
                    self.configure_native();
                } else {
                    let mut c = self.config.clone();
                    c.global_enabled = !c.global_enabled;
                    if self.apply_config(c, true).is_err() {
                        self.fail("Preferences");
                    }
                }
                true
            }
            Action::AppToggle => {
                let Some(info) = self.foreground() else {
                    return false;
                };
                if !self.input_claim_valid() {
                    return false;
                }
                self.toggle_app(&info.app_id, &info.domain)
            }
            Action::Force | Action::Alternatives | Action::Synonyms => {
                if !self.active()
                    || (action == Action::Alternatives && !self.config.alternatives_enabled)
                    || (action == Action::Synonyms && !self.config.synonyms_enabled)
                {
                    return false;
                }
                let Some(s) = self.capture().filter(Snapshot::has_anchor) else {
                    return false;
                };
                let mode = if action == Action::Force {
                    "completion"
                } else if action == Action::Alternatives {
                    "alternatives"
                } else {
                    "synonyms"
                };
                if (mode == "synonyms" && selected_word(&s).is_empty())
                    || (mode != "synonyms" && !s.eligible(1))
                    || (mode == "completion"
                        && (!s.inline_safe()
                            || (self.config.completion_length == "word"
                                && !features::mid_word(s.prefix()))))
                {
                    return false;
                }
                let anchor = if mode == "alternatives"
                    && self
                        .suggestion
                        .snapshot
                        .as_ref()
                        .is_some_and(|p| p.same_key(&s) && p.same_authority(&s))
                {
                    self.suggestion.text.clone()
                } else {
                    String::new()
                };
                if !self.input_claim_valid() {
                    return false;
                }
                self.observe(Some(s.clone()));
                self.submit(&s, mode, anchor)
            }
        }
    }
    fn whatsapp_step(&mut self, step: &'static str, line: u32) {
        let steps = &mut self.whatsapp_diagnostic.recent_steps;
        if steps.len() >= 24 {
            steps.pop_front();
        }
        steps.push_back((step, line));
    }
    fn deferred_accept_allowed(&self) -> bool {
        if !self.active() || !self.native_ready || self.shortcuts_suspended {
            return false;
        }
        let dispatched = self.pending_edit.as_ref().is_some_and(|edit| {
            edit.mode == "completion"
                && edit.before.app_id == WHATSAPP_APP_ID
                && edit
                    .remainder
                    .as_ref()
                    .is_some_and(|remainder| !remainder.text.is_empty())
        });
        let repainting = self.claims.is_empty()
            && self.remainder_on_offer()
            && self
                .suggestion
                .snapshot
                .as_ref()
                .is_some_and(|s| s.app_id == WHATSAPP_APP_ID)
            && self
                .continuation
                .as_ref()
                .is_some_and(|guard| guard.is_field_reservation());
        dispatched || repainting
    }
    fn whatsapp_tab_hold_valid(&mut self) -> bool {
        let Some((until, confirmed, revision)) = self.whatsapp_tab_hold.clone() else {
            return false;
        };
        self.now() < until
            && self.active()
            && self.native_ready
            && !self.shortcuts_suspended
            && self.secure_input() == Some(false)
            && self.input_claim_valid()
            && Some(revision) == self.user_revision()
            && self.capture().is_some_and(|s| {
                s.app_id == WHATSAPP_APP_ID
                    && s.same_key(&confirmed)
                    && s.same_authority(&confirmed)
                    && s.selection_length == 0
                    && !s.protected
                    && !self.field_paused(&s)
                    && self.allowed(&s.app_id, &s.domain, "")
            })
    }
    fn remainder_on_offer(&self) -> bool {
        !self.suggestion.text.is_empty()
            && self.deferred_remainder.as_deref() == Some(self.suggestion.text.as_str())
    }
    fn arm_deferred_accept(&self) {
        // finish_input may synchronously redispatch a queued Tab before the
        // next owner tick, so publish this flag immediately.
        locked(&self.armed).deferred_accept =
            self.active() && self.native_ready && self.deferred_accept_allowed();
    }
    /// Completes a held WhatsApp Tab: accept the repainted next word, or, once
    /// the remainder is gone or the wait expires, consume it without typing.
    fn resolve_deferred_accept(&mut self) {
        let Some(deadline) = self.deferred_accept else {
            return;
        };
        // A native notification may revoke the remainder's paint before this
        // Tab is resolved. Wait for its fresh claim rather than refusing.
        let claimed = self.remainder_on_offer()
            && primary_claim_index(&self.claims, false).is_some_and(|index| {
                let claim = &self.claims[index];
                claim.mode == "completion"
                    && Some(claim.revision) == self.user_revision()
                    && claim.epoch == self.current_epoch()
                    && self.native_claim_valid(claim)
            });
        if !claimed && self.now() < deadline && self.deferred_accept_allowed() {
            return;
        }
        self.deferred_accept = None;
        // After typing, focus, policy or scope changes, or once the verified
        // hold lapses, a held Tab is ordinary input again.
        if !claimed && !self.whatsapp_tab_hold_valid() && !self.deferred_accept_allowed() {
            self.whatsapp_step("held tab replayed: draft changed", line!());
            if self.finish_input(false).is_err() {
                self.fail("Shortcut transaction");
            }
            return;
        }
        let mut consume = true;
        if claimed {
            let accepted = self.accept(&Action::Word, None);
            self.whatsapp_step(
                if accepted {
                    "held tab accepted remainder"
                } else {
                    "held tab accept refused"
                },
                line!(),
            );
            self.arm_deferred_accept();
            if !accepted && !self.whatsapp_tab_hold_valid() {
                consume = false;
            }
        } else {
            self.whatsapp_step(
                if self.deferred_accept_allowed() {
                    "held tab expired"
                } else if self.pending_edit.is_some() {
                    "held tab released: pending edit without remainder"
                } else if !self.remainder_on_offer() {
                    "held tab released: remainder gone"
                } else if self.continuation.is_none() {
                    "held tab released: reservation gone"
                } else {
                    "held tab released"
                },
                line!(),
            );
        }
        if self.finish_input(consume).is_err() {
            self.fail("Shortcut transaction");
        }
    }
    fn run_inputs(&mut self) {
        self.resolve_deferred_accept();
        while self.deferred_accept.is_none() {
            let Ok(input) = self.inputs.try_recv() else {
                break;
            };
            let bypass = input.action == Action::Bypass;
            if (input.transaction || bypass) && !self.input_claim_valid() {
                if input.continuation.is_some() || input.deferred {
                    self.clear_continuation();
                }
                let _ = self.finish_input(false);
                continue;
            }
            if input.deferred {
                self.whatsapp_step("tab held", line!());
                self.deferred_accept = Some(self.now() + DEFERRED_ACCEPT_LIMIT);
                self.resolve_deferred_accept();
                continue;
            }
            let accepted = if let Some(guard) = input.continuation {
                self.consume_continuation(&guard)
            } else {
                self.action(input.action, input.claim, input.origin)
            };
            if (input.transaction || bypass) && self.finish_input(accepted && !bypass).is_err() {
                self.fail("Shortcut transaction");
            }
        }
    }
    fn observe_session(&mut self, s: &Snapshot) {
        if self
            .history_suppressed
            .as_ref()
            .is_some_and(|(key, text)| *key == s.authority() && text.as_str() == s.text.as_ref())
        {
            return;
        }
        self.history_suppressed = None;
        if !self.record_allowed(&s.app_id, &s.domain) || s.text.scalar_len() > 32000 {
            self.finish_session();
            return;
        }
        if self
            .session
            .as_ref()
            .is_none_or(|session| session.key != s.authority())
        {
            self.finish_session();
            self.session_serial = self.session_serial.wrapping_add(1);
            self.session = Some(Session {
                key: s.authority(),
                id: format!(
                    "{:016x}{:016x}",
                    chrono::Utc::now().timestamp_micros(),
                    self.session_serial
                ),
                text: s.text.to_string(),
                authored: vec![false; s.text.scalar_len()],
                accepted: false,
            });
        } else {
            let uncertain = self
                .uncertain_provenance
                .as_ref()
                .is_some_and(|(authority, _)| *authority == s.authority());
            let changed = self
                .session
                .as_ref()
                .is_some_and(|session| session.text.as_str() != s.text.as_ref());
            if let Some(session) = &mut self.session {
                update_authored(session, &s.text, !uncertain);
            }
            if changed
                && self
                    .uncertain_provenance
                    .as_ref()
                    .is_some_and(|(authority, revision)| {
                        *authority == s.authority()
                            && self
                                .user_revision()
                                .is_some_and(|current| *revision != current)
                    })
            {
                self.uncertain_provenance = None;
            }
        }
    }
    fn queue_session(&mut self) {
        if let Some(s) = &self.session {
            let record = Record::History {
                id: s.id.clone(),
                app: s.key.app_id.clone(),
                domain: s.key.domain.clone(),
                text: s.text.clone(),
                spans: authored_spans(&s.authored),
            };
            self.push_record(record);
        }
    }
    fn push_record(&mut self, record: Record) {
        if self.records.len() == 128 {
            self.records.pop_front();
        }
        self.records.push_back(record);
    }
    fn finish_session(&mut self) {
        if let Some(s) = &self.session
            && (s.accepted || self.config.record_unaccepted)
                && self.record_allowed(&s.key.app_id, &s.key.domain)
            {
                self.queue_session();
            }
        self.session = None;
    }
    fn try_flush_records(&mut self) {
        if self.records.is_empty() {
            return;
        }
        let Ok(mut storage) = self.storage.try_lock() else {
            return;
        };
        let mut failed = false;
        while let Some(record) = self.records.pop_front() {
            let result = match record {
                Record::History {
                    id,
                    app,
                    domain,
                    text,
                    spans,
                } if self.record_allowed(&app, &domain) => {
                    storage.record(&id, &app, &domain, &text, &spans)
                }
                Record::Stats {
                    app,
                    text,
                    completion,
                } if self.config.statistics_enabled => {
                    storage.acceptance(&app, &text, completion)
                }
                _ => Ok(()),
            };
            failed |= result.is_err();
        }
        if failed {
            self.error = "Local history or statistics could not be saved.".into();
        }
    }
    fn flush_records(&mut self) -> Result<()> {
        let mut failed = false;
        while let Some(record) = self.records.pop_front() {
            let result = match record {
                Record::History {
                    id,
                    app,
                    domain,
                    text,
                    spans,
                } if self.record_allowed(&app, &domain) => {
                    locked(&self.storage).record(&id, &app, &domain, &text, &spans)
                }
                Record::Stats {
                    app,
                    text,
                    completion,
                } if self.config.statistics_enabled => {
                    locked(&self.storage).acceptance(&app, &text, completion)
                }
                _ => Ok(()),
            };
            failed |= result.is_err();
        }
        if failed {
            self.error = "Local history or statistics could not be saved.".into();
            Err(anyhow!(self.error.clone()))
        } else {
            Ok(())
        }
    }
    fn apply_config(&mut self, mut c: Config, persist: bool) -> Result<()> {
        c.validate()?;
        if !self.config_promoting && history_access_configured(&c) {
            locked(&self.storage).unlock()?;
        }
        // Select the exact regional policy before publishing the configuration or
        // retiring a disabled dictionary owner.
        let new_spelling = if (c.typo_suppression || c.typo_fixes) && self.spelling.is_none() {
            Some(self.spelling_factory.as_ref().map_or_else(
                || Arc::new(SpellingService::new(None, None)) as Arc<dyn Spelling>,
                |factory| factory(),
            ))
        } else {
            None
        };
        let spelling = self.spelling.as_ref().or(new_spelling.as_ref());
        if let Some(service) = spelling
            && let Err(error) = service.set_language(&c.spelling_language) {
                if let Some(service) = new_spelling {
                    self.spawn_spelling_cleanup(service);
                }
                return Err(error);
            }
        if persist
            && let Err(error) = self.readers.persist(&c) {
                if let Some(service) = new_spelling {
                    self.spawn_spelling_cleanup(service);
                }
                if let Some(service) = &self.spelling {
                    service.set_language(&self.config.spelling_language)?;
                }
                return Err(error);
            }
        // Configuration commits finish the session even when model validation has
        // cleared the candidate. Keep its exact observation for deletion/retention.
        if let Some(session) = &self.session {
            self.retention_observation = Some((
                session.id.clone(),
                session.key.clone(),
                session.text.clone(),
            ));
        }
        self.finish_session();
        let release = !c.global_enabled
            || self.config.provider_identity() != c.provider_identity()
            || privacy_revoked(&self.config, &c);
        let retention_changed = c.history_retention_days != self.config.history_retention_days;
        self.config = c;
        if let Some(service) = new_spelling {
            self.spelling = Some(service);
        }
        if retention_changed {
            self.retention_after = self.now();
            self.retention_pending = None;
            if self.config.history_retention_days == 0 {
                self.retention_observation = None;
            }
        }
        self.clear(true, true);
        self.candidate = None;
        self.attempted = None;
        self.failed_correction = None;
        self.capture_after = self.now();
        self.resident = None;
        self.worker
            .set_idle_timeout(self.config.idle_release_seconds);
        self.configure_native();
        if !self.native_ready {
            let _ = self.retry_native();
        }
        self.set_native_shortcuts(self.native_ready && !self.shortcuts_suspended && !self.stopping);
        if release && !self.config_promoting && self.config_apply.is_none() {
            self.release_model();
        }
        if self
            .retention_observation
            .as_ref()
            .is_some_and(|(_, authority, _)| {
                !self.record_allowed(&authority.app_id, &authority.domain)
            })
        {
            self.retention_observation = None;
        }
        if !recording_configured(&self.config) {
            self.session = None;
        }
        if !history_access_configured(&self.config) {
            self.session = None;
            locked(&self.storage).lock();
        }
        if !(self.config.typo_suppression || self.config.typo_fixes)
            && let Some(service) = self.spelling.take() {
                self.spawn_spelling_cleanup(service);
            }
        self.refresh_arming();
        self.emit(json!({"type":"config","config":self.config}));
        Ok(())
    }
    fn toggle_app(&mut self, app: &str, host: &str) -> bool {
        if app.is_empty() || excluded(&self.config, app, "") {
            return false;
        }
        let host = domain(host);
        let scope = if host.is_empty() {
            format!("app:{app}")
        } else {
            format!("domain:{host}")
        };
        let desired = !self.allowed(app, &host, "");
        if self.escape_app == app {
            self.escape_app.clear();
        }
        self.temporary.remove(&scope);
        if self.allowed(app, &host, "") != desired {
            self.temporary
                .insert(scope, (desired, self.now() + Duration::from_secs(300)));
        }
        self.finish_session();
        self.clear(true, true);
        self.candidate = None;
        self.attempted = None;
        self.configure_native();
        true
    }
    pub fn command(&mut self, command: Command) {
        if self.stopping {
            return;
        }
        let result: Result<()> = match command {
            Command::ApplyWritingReview { id, index } => {
                self.apply_writing_review(id, index);
                Ok(())
            }
            Command::DismissWritingReview { id, index } => {
                self.dismiss_writing_review(id, index);
                Ok(())
            }
            Command::Action(action) => {
                let handled = self.action(action.clone(), None, None);
                self.emit(json!({"type":"action_result","action":action,"handled":handled}));
                Ok(())
            }
            Command::PresentationResult {
                key,
                authority,
                revision,
                visible_text,
                mode,
            } => {
                self.presentation(key, authority, revision, visible_text, mode);
                Ok(())
            }
            Command::Pause { minutes } => {
                self.finish_session();
                let _ = self.flush_records();
                self.paused_until = self.now() + Duration::from_secs(u64::from(minutes) * 60);
                self.timed_pause = true;
                self.clear(true, true);
                self.candidate = None;
                self.release_model();
                self.configure_native();
                self.emit(json!({"type":"pause","minutes":minutes}));
                Ok(())
            }
            Command::Resume => {
                self.paused_until = self.now();
                self.timed_pause = false;
                self.attempted = None;
                let result = if !self.config.global_enabled {
                    let mut c = self.config.clone();
                    c.global_enabled = true;
                    self.apply_config(c, true)
                } else {
                    self.configure_native();
                    Ok(())
                };
                if result.is_ok() {
                    self.emit(json!({"type":"resume"}));
                }
                result
            }
            Command::ToggleApp { app, domain } => {
                let changed = self.toggle_app(&app, &domain);
                self.emit(json!({"type":"app_toggle","changed":changed,"app":app,"domain":domain}));
                Ok(())
            }
            Command::SetHistoryEnabled { enabled } => {
                let mut c = self.config.clone();
                c.record_history = enabled;
                self.apply_config(c, true)
            }
            Command::DownloadModel { id, accept_license } => {
                self.download_model(&id, accept_license)
            }
            Command::CancelDownload => {
                if let Some(d) = &self.download {
                    d.cancel.set();
                }
                Ok(())
            }
            Command::Models => match model_inventory() {
                Ok(v) => {
                    self.emit(json!({"type":"models","models":v}));
                    Ok(())
                }
                Err(e) => Err(e),
            },
            Command::HistoryInfo => {
                let value = locked(&self.storage).info();
                value.map(|value| self.emit(json!({"type":"history_info","result":value})))
            }
            Command::HistoryCounts { unlock } => {
                let _ = self.flush_records();
                let value = locked(&self.storage).counts(unlock);
                value.map(|value| self.emit(json!({"type":"history_counts","result":value})))
            }
            Command::Statistics { period, group_by } => {
                let _ = self.flush_records();
                let value = locked(&self.storage).statistics(&period, &group_by);
                value.map(|value| self.emit(json!({"type":"statistics","period":period,"group_by":group_by,"result":value})))
            }
            Command::ClearStatistics => {
                self.records.retain(|r| !matches!(r, Record::Stats { .. }));
                let result = locked(&self.storage).clear_statistics();
                result.map(|_| self.emit(json!({"type":"statistics_cleared"})))
            }
            Command::DeleteHistory { app, domain } => {
                self.delete_history(app.as_deref(), domain.as_deref())
            }
            Command::EnableDocs { token } => {
                self.enable_docs(&token);
                Ok(())
            }
            Command::SuspendForPreview => {
                self.finish_session();
                let _ = self.flush_records();
                self.preview = true;
                self.clear(true, true);
                self.candidate = None;
                self.release_model();
                self.configure_native();
                Ok(())
            }
            Command::ResumeFromPreview => {
                self.preview = false;
                self.capture_after = self.now();
                self.configure_native();
                Ok(())
            }
            Command::SuspendShortcuts { suspended } => {
                self.suspend_shortcuts(suspended);
                Ok(())
            }
            Command::RetryNative => self.retry_native(),
        };
        if result.is_err() {
            self.fail("Requested operation");
        }
        self.refresh_arming();
    }
    fn delete_history(&mut self, app: Option<&str>, host: Option<&str>) -> Result<()> {
        ensure!(
            app.is_none() || host.is_none(),
            "Delete one app or one website at a time."
        );
        let host = host.map(config::normalize_domain).transpose()?;
        ensure!(
            app.is_none_or(|app| !app.is_empty()),
            "Application identifier cannot be empty."
        );
        let matches = |a: &str, d: &str| {
            app.is_none() && host.is_none()
                || app == Some(a)
                || host
                    .as_ref()
                    .is_some_and(|host| config::normalize_domain(d).ok().as_ref() == Some(host))
        };
        self.records
            .retain(|r| !matches!(r, Record::History { app, domain, .. } if matches(app, domain)));
        if let Some((_, authority, text)) = &self.retention_observation
            && matches(&authority.app_id, &authority.domain) {
                self.history_suppressed = Some((authority.clone(), text.clone()));
                self.retention_observation = None;
            }
        if self
            .session
            .as_ref()
            .is_some_and(|s| matches(&s.key.app_id, &s.key.domain))
        {
            if let Some(session) = &self.session {
                self.history_suppressed = Some((session.key.clone(), session.text.clone()));
            }
            self.session = None;
        }
        if let Some(s) = &self.candidate
            && matches(&s.app_id, &s.domain) {
                self.history_suppressed = Some((s.authority(), s.text.to_string()));
            }
        self.clear(true, true);
        self.candidate = None;
        self.attempted = None;
        self.release_model();
        let result =
            locked(&self.storage).delete(app, host.as_deref(), app.is_some() || host.is_some());
        let count = result?;
        self.emit(json!({"type":"history_deleted","count":count,"app":app,"domain":host}));
        Ok(())
    }
    fn enforce_retention(&mut self) -> bool {
        if self.config.history_retention_days == 0 || self.preview {
            return false;
        }
        if self.retention_pending.is_none() {
            if self.now() < self.retention_after {
                return false;
            }
            self.retention_after = self.now() + Duration::from_secs(3600);
            if let Some(session) = &self.session {
                self.retention_observation = Some((
                    session.id.clone(),
                    session.key.clone(),
                    session.text.clone(),
                ));
            }
            self.clear(true, true);
            self.resident = None;
            self.model_activity = None;
            let cutoff = chrono::Utc::now()
                - chrono::Duration::days(i64::from(self.config.history_retention_days));
            match self.worker.release() {
                Ok(ticket) => {
                    self.retention_pending =
                        Some((ticket, cutoff, self.now() + Duration::from_secs(120)));
                }
                Err(_) => {
                    self.error = "History retention could not release the inference owner.".into();
                    return false;
                }
            }
        }
        let (ticket, cutoff, deadline) = self.retention_pending.expect("retention owner");
        if !self.worker.release_complete(ticket) {
            if self.now() >= deadline {
                self.retention_pending = None;
                self.error = "History retention timed out waiting for the inference owner.".into();
                return false;
            }
            return true;
        }
        self.retention_pending = None;
        let result = locked(&self.storage).retain_since(cutoff);
        match result {
            Ok(result) => {
                self.records.retain(|record| !matches!(record, Record::History { id, .. } if result.deleted_ids.contains(id)));
                if let Some((id, authority, text)) = self.retention_observation.take()
                    && result.deleted_ids.contains(&id) {
                        self.history_suppressed = Some((authority, text));
                    }
                if self
                    .session
                    .as_ref()
                    .is_some_and(|session| result.deleted_ids.contains(&session.id))
                {
                    self.session = None;
                }
                self.emit(json!({"type":"history_retained","deleted_count":result.deleted_count(),"unknown_timestamp_count":result.unknown_timestamp_count}));
            }
            Err(_) => {
                self.retention_observation = None;
                self.error =
                    "History retention could not run while encrypted history is unavailable."
                        .into();
            }
        }
        self.configure_native();
        false
    }
    fn download_model(&mut self, id: &str, accept_license: bool) -> Result<()> {
        models::get_preset(id)?;
        ensure!(
            self.download
                .as_ref()
                .is_none_or(|d| d.thread.is_finished()),
            "Cancel the current model download before starting another."
        );
        if let Some(d) = self.download.take() {
            let _ = d.thread.join();
        }
        let preset = models::get_preset(id)?.clone();
        let id = id.to_owned();
        let cancel = models::DownloadCancellation::new();
        let token = cancel.clone();
        let (sender, receiver) = mpsc::sync_channel(128);
        let initial = json!({"type":"download","id":id,"received":0,"total":preset.size_bytes,"state":"downloading","error":""});
        self.download_status = Some(initial.clone());
        self.emit(initial);
        let thread = thread::Builder::new().name("brotypist-model-download".into()).spawn(move || {
            let progress_sender = sender.clone();
            let result = models::download_model(&id, accept_license, &token, &mut |received,total| { let _ = progress_sender.try_send(json!({"type":"download","id":id,"received":received,"total":total,"state":"downloading","error":""})); });
            let event = match result {
                Ok(path) if !token.is_set() => json!({"type":"download","id":id,"received":preset.size_bytes,"total":preset.size_bytes,"state":"complete","path":path,"prompt_style":preset.prompt_style,"error":""}),
                _ => json!({"type":"download","id":id,"state":if token.is_set() {"cancelled"} else {"error"},"error":if token.is_set() {"Download cancelled."} else {"Model download failed; existing weights were preserved."}}),
            }; let _ = sender.send(event);
        })?;
        self.download = Some(Download {
            cancel,
            thread,
            receiver,
        });
        Ok(())
    }
    fn consume_download(&mut self) {
        let events = self
            .download
            .as_ref()
            .map(|d| d.receiver.try_iter().collect::<Vec<_>>())
            .unwrap_or_default();
        for event in events {
            self.download_status = Some(event.clone());
            if !self.stopping {
                self.emit(event);
            }
        }
        if self
            .download
            .as_ref()
            .is_some_and(|d| d.thread.is_finished())
            && let Some(d) = self.download.take() {
                let _ = d.thread.join();
            }
    }
    fn start_model_migration(&mut self) {
        let needed = config::model_storage_migration_needed(&self.config);
        match needed {
            Ok(false) => {}
            Ok(true) => match ModelMigration::start(&self.config, self.model_intent_generation) {
                Ok(migration) => self.model_migration = Some(migration),
                Err(_) if self.error.is_empty() => self.error = MODEL_STORAGE_WARNING.into(),
                Err(_) => {}
            },
            Err(_) if self.error.is_empty() => self.error = MODEL_STORAGE_WARNING.into(),
            Err(_) => {}
        }
    }
    fn consume_model_migration(&mut self) {
        if let Some(pending) = self.migration_apply.take() {
            match pending.try_recv() {
                Ok(None) => self.migration_apply = Some(pending),
                Ok(Some(ConfigApplyReceipt::Failed { .. })) | Err(_) if self.error.is_empty() => {
                    self.error = MODEL_STORAGE_WARNING.into()
                }
                _ => {}
            }
        }
        if !self
            .model_migration
            .as_ref()
            .and_then(|migration| migration.thread.as_ref())
            .is_some_and(JoinHandle::is_finished)
        {
            return;
        }
        let mut migration = self
            .model_migration
            .take()
            .expect("finished model migration");
        let outcome = migration
            .thread
            .take()
            .expect("model migration thread")
            .join()
            .unwrap_or_else(|_| Err(anyhow!("Model storage worker stopped.")));
        if self.stopping {
            return;
        }
        match outcome {
            Ok(Some(path))
                if self.config.provider_identity() == migration.provider
                    && self.config.model_id == migration.model_id
                    && self.model_intent_generation == migration.intent_generation =>
            {
                // Only the migrated path is adopted. Consent and other settings
                // may have changed while the file was verified in the worker.
                let mut current = self.config.clone();
                current.model_path = path;
                match SettingsDraft::from_configs(&self.config, &current)
                    .and_then(|draft| self.begin_config_apply(draft, true, true))
                {
                    Ok(pending) => self.migration_apply = Some(pending),
                    Err(_) if self.error.is_empty() => self.error = MODEL_STORAGE_WARNING.into(),
                    Err(_) => {}
                }
            }
            Err(_) if self.error.is_empty() => self.error = MODEL_STORAGE_WARNING.into(),
            _ => {}
        }
    }

    fn refresh_docs(&mut self, info: Option<platform::Foreground>) {
        let Some(revision) = self.native_input_revision() else {
            self.clear_docs();
            return;
        };
        let eligible = info
            .as_ref()
            .is_some_and(|_| self.active() && self.secure_input() == Some(false));
        if self.docs.as_ref().is_some_and(|(_, old, rev)| {
            !eligible
                || info.as_ref().is_none_or(|i| {
                    i.app_id != old.app_id
                        || i.domain != old.domain
                        || i.window_id != old.window_id
                        || i.window_pid != old.window_pid
                        || i.document_id != old.document_id
                })
                || *rev != revision
        }) {
            self.clear_docs();
            self.docs_after = self.docs_after.max(self.now() + Duration::from_secs(2));
        }
        if !eligible || self.candidate.is_some() {
            self.clear_docs();
            return;
        }
        if self.now() < self.docs_after {
            return;
        }
        self.docs_after = self.now() + Duration::from_secs(2);
        let Some(before) = info else {
            return;
        };
        let hint = self
            .bridge
            .as_mut()
            .and_then(|bridge| bridge.docs_hint().ok().flatten());
        let after = self.foreground();
        if self.native_input_revision() != Some(revision)
            || self.secure_input() != Some(false)
            || after.as_ref().is_none_or(|i| {
                i.app_id != before.app_id
                    || i.domain != before.domain
                    || i.window_id != before.window_id
                    || i.window_pid != before.window_pid
                    || i.document_id != before.document_id
            })
        {
            self.clear_docs();
            return;
        }
        if let Some(hint) = hint.filter(|h| {
            h.get("token")
                .and_then(Value::as_str)
                .is_some_and(|t| !t.is_empty())
                && h.get("support").and_then(Value::as_str) == Some("unknown")
                && h.get("app_id").and_then(Value::as_str) == Some(before.app_id.as_str())
        }) {
            if self.docs.as_ref().is_none_or(|(old, _, _)| *old != hint) {
                self.emit(json!({"type":"docs_help","hint":hint}));
            }
            self.docs = Some((hint, before, revision));
        } else {
            self.clear_docs();
        }
    }
    fn enable_docs(&mut self, token: &str) {
        let info = self.foreground();
        let mut result = json!({"status":"unknown","diagnostic":"stale-capability","help_url":""});
        if let Some((hint, old, revision)) = self.docs.take() {
            self.emit(json!({"type":"docs_help","hint":null}));
            if self.active()
                && self.secure_input() == Some(false)
                && self.native_input_revision() == Some(revision)
                && hint.get("token").and_then(Value::as_str) == Some(token)
                && info.as_ref().is_some_and(|i| {
                    i.app_id == old.app_id
                        && i.domain == old.domain
                        && i.window_id == old.window_id
                        && i.window_pid == old.window_pid
                        && i.document_id == old.document_id
                })
                && let Some(Ok(value)) = self
                    .bridge
                    .as_mut()
                    .map(|bridge| bridge.enable_docs_accessibility(token))
                    && value
                        .get("status")
                        .and_then(Value::as_str)
                        .is_some_and(|s| ["enabled", "already_enabled", "unknown"].contains(&s))
                    {
                        result = value;
                    }
        }
        self.capture_after = self.now();
        self.emit(json!({"type":"docs_result","result":result}));
    }
    /// Typed configuration and retention own their worker events until their
    /// exact release/validation receipts complete, including on wake-only turns.
    fn consume_operation_completions(&mut self) -> bool {
        self.drain_diagnostic_reports();
        self.advance_config_apply();
        self.stopping
            || self.config_apply.is_some()
            || self.config_retiring.is_some()
            || self.config_release_failed
            || (self.retention_pending.is_some() && self.enforce_retention())
    }
    fn consume_publications(&mut self) {
        self.advance_preparation();
        self.consume_results();
        self.consume_context_updates();
    }
    fn consume_ready(&mut self) {
        // Always rearm AsyncPreparer's wake latch when wake-driven processing
        // runs so early returns never drop a subsequent wakeup.
        self.preparer.rearm_wake();
        // Shutdown progresses explicitly through shutdown_step or periodic tick.
        if self.stopping {
            return;
        }
        self.revoke_stale_writing_review();
        self.consume_host_events();
        if self.consume_operation_completions() {
            self.run_inputs();
            self.refresh_arming();
            return;
        }
        if self.shortcuts_suspended {
            return;
        }
        self.run_host_actions();
        self.run_inputs();
        if self
            .bridge
            .as_ref()
            .is_some_and(|bridge| bridge.native_edit_pending())
        {
            return;
        }
        self.consume_publications();
        self.refresh_arming();
        self.whatsapp_state();
    }
    pub fn tick(&mut self) {
        self.wake.rearm();
        self.periodic_turn();
    }
    fn periodic_turn(&mut self) {
        self.revoke_stale_writing_review();
        if self
            .bridge
            .as_mut()
            .is_some_and(|bridge| bridge.pump_events().is_err())
        {
            self.fail("Native event transport");
        }
        self.consume_host_events();
        self.consume_download();
        self.consume_model_migration();
        self.reap_spelling();
        let operation_pending = self.consume_operation_completions();
        if self.stopping {
            let _ = self.shutdown_step();
            return;
        }
        if operation_pending || self.enforce_retention() {
            self.run_inputs();
            self.refresh_arming();
            return;
        }
        self.run_host_actions();
        self.run_inputs();
        let now = self.now();
        if self.timed_pause && now >= self.paused_until {
            self.timed_pause = false;
            self.attempted = None;
            self.configure_native();
        }
        if now >= self.power_after {
            self.power_after = now + Duration::from_secs(5);
            let power = self.readers.power();
            let was_battery = self.on_battery;
            self.on_battery = power.available && power.has_battery && power.on_battery;
            if self.on_battery && !was_battery && self.config.battery_on_demand {
                self.revoke_stale_writing_review();
            }
        }
        let previous = self.temporary.len();
        self.temporary.retain(|_, (_, at)| now < *at);
        if previous != self.temporary.len() {
            self.clear(true, true);
            self.candidate = None;
            self.attempted = None;
            self.configure_native();
        }
        if let Some(revision) = self.native_input_revision() {
            let input_pending = self.input_pending.swap(false, Ordering::AcqRel);
            if revision != self.input_revision || input_pending {
                // A non-user native notification revokes the old claim, but
                // an unchanged permitted recapture may request a fresh paint
                // acknowledgement for a completed offer. Never carry it across
                // an intervening user-input revision.
                self.redraw_pending |= self.request.is_none()
                    && self.preparing.is_none()
                    && !self.suggestion.text.is_empty()
                    && self
                        .completion_offer
                        .is_some_and(|offer| Some(offer.revision) == self.user_revision());
                self.input_revision = revision;
                self.capture_after = now;
                self.disarm();
            }
        }
        let foreground = self.foreground();
        if self.active()
            && self
                .bridge
                .as_ref()
                .is_some_and(|bridge| bridge.native_edit_pending())
        {
            self.try_flush_records();
            self.refresh_arming();
            return;
        }
        if !self.active() || foreground.is_none() || self.secure_input() != Some(false) {
            self.observe(None);
            self.clear_docs();
        } else if now >= self.capture_after {
            let observation = self.capture_observation(foreground.clone());
            if !self
                .bridge
                .as_ref()
                .is_some_and(|bridge| bridge.native_edit_pending())
            {
                self.observe_capture(observation);
            }
            // Slow native reads must not leave the next routine deadline
            // expired; input notifications and explicit actions still recapture.
            let captured_at = self.now();
            self.capture_after = captured_at
                + if self.request.is_some()
                    || self.preparing.is_some()
                    || captured_at.duration_since(self.candidate_since) < Duration::from_secs(2)
                {
                    Duration::from_millis(50)
                } else {
                    Duration::from_millis(100)
                };
        }
        if self
            .bridge
            .as_ref()
            .is_some_and(|bridge| bridge.native_edit_pending())
        {
            self.try_flush_records();
            self.refresh_arming();
            return;
        }
        self.refresh_docs(foreground);
        self.prepare_models();
        self.consume_publications();
        self.renew_native_presentations();
        self.refresh_context();
        if let Some(s) = self.candidate.clone() {
            self.schedule(&s);
            self.schedule_writing_review(&s);
        }
        self.try_flush_records();
        self.refresh_arming();
        self.whatsapp_state();
    }
    pub fn status(&self) -> Value {
        let mut status = self.worker.status();
        if !status.is_object() {
            status = json!({});
        }
        if !self.native_ready {
            status["state"] = json!("error");
            status["message"] = json!(if self.native_unavailable_reason.is_empty() {
                "Native input is unavailable. Check permissions and keyboard settings, then retry."
            } else {
                &self.native_unavailable_reason
            });
        } else if !self.active() {
            status["state"] = json!("paused");
            status["message"] = json!(if self.config.global_enabled {
                "Typing suggestions are paused."
            } else {
                "Typing suggestions are disabled."
            });
        } else if !self.error.is_empty() {
            status["state"] = json!("error");
            status["message"] = json!(self.error);
        }
        let temporary = [format!("domain:{}", self.host), format!("app:{}", self.app)]
            .into_iter()
            .find_map(|scope| {
                self.temporary
                    .get(&scope)
                    .filter(|(_, at)| self.now() < *at)
                    .map(|(_, at)| {
                        (
                            scope,
                            at.saturating_duration_since(self.now()).as_secs_f64(),
                        )
                    })
            });
        let fields = json!({"enabled":self.active(),"inline_available":self.candidate.as_ref().is_some_and(Snapshot::inline_safe),
            "inline_message":if self.candidate.as_ref().is_some_and(Snapshot::inline_safe) {"Verified same-line completion is available."} else {"This field does not expose verified same-line rendering; ordinary completion is silent."},
            "context_status":self.context_status,"context_message":context_message(&self.context_status),"current_app_enabled":self.allowed(&self.app,&self.host,""),
            "current_recording":self.record_allowed(&self.app,&self.host),"current_tab_enabled":rule_bool(&self.config,&self.app,&self.host,"tab_enabled",true),
            "secure_input":self.secure_input() != Some(false),"temporary_scope":temporary.as_ref().map(|(scope,_)|scope.as_str()).unwrap_or(""),
            "temporary_remaining":temporary.map(|(_,seconds)|seconds),"escape_suppressed":!self.escape_app.is_empty() && self.escape_app == self.app,
            "native_status":self.bridge.as_ref().map(|bridge| bridge.status()).unwrap_or_else(||json!({"state":"unavailable","available":false,"message":self.native_unavailable_reason})),
            "native_available":self.bridge.is_some(),"native_unavailable_reason":self.native_unavailable_reason,
            "current_app":self.app,"current_domain":self.host,"paused_remaining":self.paused_until.saturating_duration_since(self.now()).as_secs_f64(),
            "on_battery":self.on_battery,"download":self.download_status,"preview":self.preview,
            "native_started":self.native_ready,"native_hooks_started":self.hooks_started,"preview_suspended":self.preview && status.get("release_complete").and_then(Value::as_bool) == Some(true)
                && status.get("worker_pid").is_none_or(Value::is_null) && status.get("terminating").and_then(Value::as_bool) != Some(true),
            "shutdown_complete":self.done.contains("complete")});
        status
            .as_object_mut()
            .expect("status object")
            .extend(fields.as_object().expect("fields").clone());
        status["config_operation"] = self.config_operation_status();
        let browser = self.browser_apps.contains(&self.app)
            || platform::policy::is_browser(&[self.app.as_str()]);
        status["current_browser"] = json!(browser);
        status["current_domain_available"] = json!(config::normalize_domain(&self.host).is_ok());
        let mut preferences = serde_json::Map::new();
        for preference in [
            ScopedPreference::RecordHistory,
            ScopedPreference::UseHistory,
            ScopedPreference::ClipboardContext,
            ScopedPreference::ScreenContext,
            ScopedPreference::ScreenshotContext,
            ScopedPreference::ScreenshotAppearance,
        ] {
            let resolved = self.config.resolve_preference(
                preference,
                &self.app,
                &self.host,
                browser && self.config.has_domain_denial(preference),
            );
            let origin = match resolved.origin {
                config::PreferenceOrigin::Global => "global",
                config::PreferenceOrigin::App => "app",
                config::PreferenceOrigin::Domain => "domain",
                config::PreferenceOrigin::GlobalConsentDenied => "global_consent_denied",
                config::PreferenceOrigin::DomainUnavailable => "domain_unavailable",
            };
            preferences.insert(
                preference.field().into(),
                json!({"value":resolved.value,"origin":origin}),
            );
        }
        status["current_preferences"] = Value::Object(preferences);
        status
    }
    fn suspend_shortcuts(&mut self, suspended: bool) {
        self.clear_continuation();
        self.shortcuts_suspended = suspended;
        self.disarm();
        if suspended {
            self.set_native_shortcuts(false);
        } else {
            self.configure_native();
            self.set_native_shortcuts(self.native_ready && !self.stopping);
            self.redraw_pending = self.native_ready;
            self.capture_after = self.now();
        }
        self.refresh_arming();
    }
    pub fn begin_shutdown(&mut self) {
        if self.stopping {
            return;
        }
        self.retire_config_apply(ConfigApplyReceipt::Stopped);
        self.retention_pending = None;
        self.retention_observation = None;
        self.stop_client_traces();
        if let Some(edit) = self.pending_edit.take() {
            self.finish_trace(edit.trace_id, Outcome::Stopped);
        }
        self.finish_diagnostics(Outcome::Stopped);
        self.finish_session();
        self.stopping = true;
        self.bump_epoch();
        if let Some(migration) = &self.model_migration {
            migration.cancel.set();
        }
        self.preparer.request_stop();
        if let Some(bridge) = &mut self.bridge {
            bridge.set_input_callback(None);
            bridge.bind_native_ui(None);
            bridge.set_shortcuts_enabled(false);
        }
        self.native_ui_callback = None;
        self.clear(true, true);
        self.candidate = None;
        self.pending_edit = None;
        if self.deferred_accept.take().is_some() {
            let _ = self.finish_input(false);
        }
        while let Ok(input) = self.inputs.try_recv() {
            if input.transaction || input.action == Action::Bypass {
                let _ = self.finish_input(false);
            }
        }
        if let Some(d) = &self.download {
            d.cancel.set();
        }
        if let Some(s) = self.spelling.take() {
            self.spawn_spelling_cleanup(s);
        }
    }
    fn spawn_spelling_cleanup(&mut self, service: Arc<dyn Spelling>) {
        // Retain the service on spawn failure; no drop-and-forget pending cleanup.
        let holder = Arc::new(Mutex::new(Some(service)));
        let owned = holder.clone();
        match thread::Builder::new()
            .name("brotypist-spelling-cleanup".into())
            .spawn(move || {
                let service = locked(&owned).take().expect("spelling cleanup owner");
                let deadline = Instant::now() + Duration::from_secs(5);
                while (!service.close() || !service.is_stopped()) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(10));
                }
            }) {
            Ok(thread) => self.spelling_cleanup.push(thread),
            Err(_) => {
                self.spelling = locked(&holder).take();
                self.error = "Native spelling cleanup is pending.".into();
            }
        }
    }
    fn reap_spelling(&mut self) {
        let mut i = 0;
        while i < self.spelling_cleanup.len() {
            if self.spelling_cleanup[i].is_finished() {
                let t = self.spelling_cleanup.swap_remove(i);
                let _ = t.join();
            } else {
                i += 1;
            }
        }
    }
    pub fn shutdown_step(&mut self) -> Result<bool> {
        self.begin_shutdown();
        let mut failed = false;
        if !self.done.contains("bridge") {
            match self.bridge.as_mut().map_or(Ok(()), |bridge| bridge.stop()) {
                Ok(()) => {
                    self.done.insert("bridge");
                }
                Err(_) => failed = true,
            }
        }
        if !self.done.contains("worker_signal") {
            match self.worker.request_stop() {
                Ok(()) => {
                    self.done.insert("worker_signal");
                }
                Err(_) => failed = true,
            }
        }
        if self.worker.is_stopped() {
            self.done.insert("worker");
        }
        self.preparer.request_stop();
        if self.preparer.is_stopped() {
            self.done.insert("preparer");
        }
        if let Some(s) = self.spelling.take() {
            self.spawn_spelling_cleanup(s);
        }
        self.reap_spelling();
        if self.spelling.is_none() && self.spelling_cleanup.is_empty() {
            self.done.insert("spelling");
        }
        self.consume_download();
        if self.download.is_none() {
            self.done.insert("download");
        }
        self.consume_model_migration();
        if self.model_migration.is_none() {
            self.done.insert("model_migration");
        }
        self.advance_config_apply();
        self.drain_diagnostic_reports();
        if self.config_integrity_cleanup.is_empty() {
            self.done.insert("config_integrity");
        }
        if self.done.contains("preparer") && !self.done.contains("records") {
            if self.flush_records().is_ok() {
                self.done.insert("records");
            } else {
                failed = true;
            }
        }
        if self.done.contains("preparer") && !self.done.contains("history") {
            locked(&self.storage).lock();
            self.done.insert("history");
        }
        let complete = [
            "bridge",
            "worker",
            "preparer",
            "spelling",
            "download",
            "model_migration",
            "config_integrity",
            "records",
            "history",
        ]
        .iter()
        .all(|name| self.done.contains(name));
        if complete {
            self.done.insert("complete");
        }
        if failed {
            self.error =
                "Shutdown is incomplete. Try Quit again to finish releasing local resources."
                    .into();
            Err(anyhow!(self.error.clone()))
        } else {
            Ok(complete)
        }
    }
}
impl Engine {
    fn retry_native(&mut self) -> Result<()> {
        self.native_ready = false;
        self.set_native_shortcuts(false);
        self.clear(true, true);
        self.candidate = None;
        self.attempted = None;
        let config = self.native_config();
        if self.bridge.is_none() {
            match (self.native_factory)(&config) {
                Ok(bridge) => {
                    self.bridge = Some(bridge);
                    self.hooks_started = false;
                }
                Err(error) => {
                    self.native_unavailable_reason = error.to_string();
                    self.emit(json!({"type":"native_started","started":false,"reason":self.native_unavailable_reason}));
                    return Err(anyhow!("Native input is unavailable."));
                }
            }
        }
        let Some(bridge) = &mut self.bridge else {
            return Err(anyhow!("Native input is unavailable."));
        };
        bridge.set_input_callback(Some(self.input_callback.clone()));
        bridge.bind_native_ui(self.native_ui_callback.clone());
        if bridge.configure(&config).is_err() {
            self.native_unavailable_reason = "Native configuration could not be applied.".into();
            self.fail("Native configuration");
            return Err(anyhow!("Native configuration could not be applied."));
        }
        if !self.hooks_started {
            self.hooks_started = bridge
                .start_shortcuts(self.shortcut_callback.clone())
                .is_ok();
        }
        self.native_ready = self.hooks_started;
        self.set_native_shortcuts(self.native_ready && !self.shortcuts_suspended && !self.stopping);
        self.capture_after = self.now();
        if self.native_ready {
            self.native_unavailable_reason.clear();
            self.error.clear();
        } else {
            self.native_unavailable_reason =
                "Native shortcuts could not start. Check permissions, then retry.".into();
        }
        self.emit(json!({"type":"native_started","started":self.native_ready,"reason":self.native_unavailable_reason}));
        if self.native_ready {
            Ok(())
        } else {
            Err(anyhow!("Native shortcuts could not start."))
        }
    }
}
impl Engine {
    fn owns_claim(&self, claim: &Claim) -> bool {
        match claim.mode.as_str() {
            "completion" => {
                self.suggestion
                    .snapshot
                    .as_ref()
                    .is_some_and(|s| s.key() == claim.key && s.authority() == claim.authority)
                    && !self.suggestion.text.is_empty()
                    && self.suggestion.text.starts_with(&claim.visible)
            }
            "correction" => self.correction.as_ref().is_some_and(|(s, result)| {
                s.key() == claim.key
                    && s.authority() == claim.authority
                    && result.replacement == claim.visible
            }),
            "alternatives" | "emoji" | "synonyms" => self.choices.as_ref().is_some_and(|c| {
                c.snapshot.key() == claim.key
                    && c.snapshot.authority() == claim.authority
                    && c.mode == claim.mode
                    && features::match_choice_subsequence(&c.values, claim.visible.split('\n'))
                        == Some(claim.choices)
            }),
            _ => false,
        }
    }
}
impl Engine {
    fn consume_context_updates(&mut self) {
        for update in self.preparer.context_updates() {
            if self.active()
                && update.epoch == self.current_epoch()
                && self
                    .candidate
                    .as_ref()
                    .is_some_and(|s| s.key() == update.key && s.authority() == update.authority)
            {
                self.context_status = if context_status(&update.status) {
                    update.status
                } else {
                    "error".into()
                };
                self.context_prefetched =
                    Some((update.key, update.authority, update.epoch, self.now()));
            }
        }
    }
    fn refresh_context(&mut self) {
        if !self.active()
            || !(self.config.screen_context || self.config.screenshot_context)
            || self.has_accepted_remainder()
            || self.preparing.is_some()
            || self.request.is_some()
        {
            return;
        }
        let Some(s) = self.candidate.clone() else {
            return;
        };
        if s.protected
            || s.selection_length != 0
            || s.prefix().trim().is_empty()
            || s.window_id.is_empty()
            || s.window_revision.is_empty()
        {
            return;
        }
        if self
            .context_prefetched
            .as_ref()
            .is_some_and(|(key, authority, epoch, at)| {
                *key == s.key()
                    && *authority == s.authority()
                    && *epoch == self.current_epoch()
                    && self.now().saturating_duration_since(*at) <= Duration::from_secs(2)
            })
        {
            return;
        }
        self.context_prefetched = Some((s.key(), s.authority(), self.current_epoch(), self.now()));
        let ticket = self.bridge.as_mut().and_then(|bridge| {
            self.readers
                .context_ticket(&s, &mut **bridge)
                .ok()
                .flatten()
        });
        if let Some(ticket) = ticket {
            self.serial = self
                .serial
                .checked_add(1)
                .expect("context identifier exhausted");
            self.context_status = "pending".into();
            let config = self.effective_config("completion");
            self.preparer.prefetch(ContextPreparation {
                token: self.serial,
                epoch: self.current_epoch(),
                snapshot: s,
                config,
                ticket,
            });
        } else {
            self.context_status = "unavailable".into();
        }
    }
}
fn native_spelling() -> Arc<dyn Spelling> {
    #[cfg(target_os = "macos")]
    let backend = crate::platform::macos::spelling::spelling_backend();
    #[cfg(not(target_os = "macos"))]
    let backend = None;
    Arc::new(SpellingService::new(backend, None))
}
fn valid_rect(r: &core::Rect) -> bool {
    r.iter().all(|v| v.is_finite()) && r[2] > 0.0 && r[3] > 0.0
}
fn authority_matches(a: &Authority, s: &Snapshot) -> bool {
    a.app_id == s.app_id
        && a.field_id == s.field_id
        && a.domain == s.domain
        && a.window_id == s.window_id
        && a.window_revision == s.window_revision
        && a.window_pid == s.window_pid
}
fn selected_word(s: &Snapshot) -> String {
    // Validation derives NFC only; the original selected spelling is inserted.
    if s.protected
        || !s.can_replace
        || !s.valid_range()
        || s.selection_length == 0
        || s.selection_length > 80
    {
        return String::new();
    }
    let value = s.selected_text();
    let normalized: String = value.nfc().collect();
    for (index, word) in normalized.split(' ').enumerate() {
        if index >= 5 || word.is_empty() {
            return String::new();
        }
        let mut needs_letter = true;
        for c in word.chars() {
            if core::is_alphanumeric(c)
                && unicode_general_category::get_general_category(c)
                    != unicode_general_category::GeneralCategory::DecimalNumber
            {
                needs_letter = false;
            } else if !needs_letter && "’'-".contains(c) {
                needs_letter = true;
            } else {
                return String::new();
            }
        }
        if needs_letter {
            return String::new();
        }
    }
    value.into()
}
fn edit_snapshot(
    before: &Snapshot,
    start: usize,
    length: usize,
    insertion: &str,
) -> Option<Snapshot> {
    let end = start.checked_add(length)?;
    let tail = before.text.scalar_len().checked_sub(end)?;
    let prefix = before.text.slice(0, start)?;
    let suffix = before.text.slice(end, tail)?;
    let mut text = String::with_capacity(prefix.len() + insertion.len() + suffix.len());
    text.push_str(prefix);
    text.push_str(insertion);
    text.push_str(suffix);
    let mut expected = before.clone();
    expected.text = text.into();
    expected.caret = start + insertion.chars().count();
    expected.selection_length = 0;
    Some(expected)
}
fn confirmed_edit(edit: &PendingEdit, readback: &Snapshot) -> bool {
    !readback.protected
        && readback.valid_range()
        && readback.same_authority(&edit.before)
        && readback.text == edit.expected.text
        && readback.caret == edit.expected.caret
        && readback.selection_length == 0
        // Selection-only replacement support legitimately disappears when that selection collapses.
        && (readback.can_replace == edit.before.can_replace
            || (edit.before.can_replace
                && !readback.can_replace
                && edit.before.selection_length != 0
                && edit.start == edit.before.caret
                && edit.length == edit.before.selection_length))
        && readback.on_demand_only == edit.before.on_demand_only
        && readback.can_replace_emoji == edit.before.can_replace_emoji
        && readback.multiline == edit.before.multiline
}
fn update_authored(session: &mut Session, text: &str, user_authored: bool) {
    if session.text == text {
        return;
    }
    let old_len = session.authored.len();
    let new_len = text.chars().count();
    let start = session
        .text
        .chars()
        .zip(text.chars())
        .take_while(|(a, b)| a == b)
        .count();
    let tail = session
        .text
        .chars()
        .rev()
        .take(old_len - start)
        .zip(text.chars().rev().take(new_len - start))
        .take_while(|(a, b)| a == b)
        .count();
    let old_end = old_len - tail;
    let new_end = new_len - tail;
    let authored = user_authored && (old_end - start).max(new_end - start) <= 64;
    session.authored.splice(
        start..old_end,
        std::iter::repeat_n(authored, new_end - start),
    );
    session.text = text.into();
}
fn authored_spans(flags: &[bool]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut start = None;
    for (index, flag) in flags
        .iter()
        .copied()
        .chain(std::iter::once(false))
        .enumerate()
    {
        if flag && start.is_none() {
            start = Some(index);
        } else if !flag
            && let Some(first) = start.take() {
                spans.push((first, index));
                if spans.len() > 1024 {
                    return Vec::new();
                }
            }
    }
    spans
}
fn privacy_revoked(old: &Config, new: &Config) -> bool {
    [
        (old.global_enabled, new.global_enabled),
        (old.enabled, new.enabled),
        (old.clipboard_context, new.clipboard_context),
        (old.screen_context, new.screen_context),
        (old.screenshot_context, new.screenshot_context),
        (old.screenshot_appearance, new.screenshot_appearance),
        (old.record_history, new.record_history),
        (old.use_history, new.use_history),
        (old.terminal_completion, new.terminal_completion),
    ]
    .into_iter()
    .any(|(a, b)| a && !b)
        || (old.personalization_strength != 0
            && new.personalization_strength == 0
            && history_access_configured(old))
        || new
            .excluded_apps
            .iter()
            .any(|app| !old.excluded_apps.contains(app))
        || old
            .app_rules
            .keys()
            .chain(new.app_rules.keys())
            .any(|scope| {
                [
                    "enabled",
                    "record_history",
                    "use_history",
                    "clipboard_context",
                    "screen_context",
                    "screenshot_context",
                    "screenshot_appearance",
                ]
                .iter()
                .any(|name| {
                    let previous = old
                        .app_rules
                        .get(scope)
                        .and_then(|rule| rule.get(*name))
                        .and_then(Value::as_bool);
                    let next = new
                        .app_rules
                        .get(scope)
                        .and_then(|rule| rule.get(*name))
                        .and_then(Value::as_bool);
                    previous != next && (previous == Some(true) || next == Some(false))
                })
            })
}
pub fn model_inventory() -> Result<Vec<Value>> {
    models::presets().iter().map(|p| Ok(json!({"id":p.id,"label":p.label,"description":p.description,"path":models::model_path(p)?,"size_bytes":p.size_bytes,"minimum_memory_bytes":p.minimum_memory_bytes,
        "installed":models::is_installed(p),"prompt_style":p.prompt_style,"license_name":p.license_name,"license_url":p.license_url,
        "requires_license_acceptance":p.requires_license_acceptance,"availability":models::model_availability(p,models::physical_memory_bytes())}))).collect()
}
fn context_status(s: &str) -> bool {
    [
        "off",
        "pending",
        "ready",
        "empty",
        "unavailable",
        "blocked",
        "stale",
        "error",
        "screen_permission",
    ]
    .contains(&s)
}
fn context_message(s: &str) -> &'static str {
    match s {
        "pending" => "Reading eligible text from the focused window.",
        "ready" => "Optional reference text is available.",
        "empty" => "No relevant optional reference text is available.",
        "unavailable" => "This field does not expose safe focused-window Accessibility context.",
        "blocked" => "Optional context was blocked by current focus or privacy policy.",
        "stale" => "Focused-window context changed and was discarded.",
        "error" => {
            "Optional context could not be read. Check Accessibility permissions or turn it off."
        }
        "screen_permission" => "Screen Recording permission is needed for screenshot context.",
        _ => "Optional context is off.",
    }
}
fn primary_claim_index(claims: &[Arc<Claim>], alternatives: bool) -> Option<usize> {
    for mode in ["correction", "completion"] {
        if let Some(index) = claims.iter().position(|claim| claim.mode == mode) {
            return Some(index);
        }
    }
    claims
        .iter()
        .position(|claim| alternatives || claim.mode != "alternatives")
}

#[cfg(test)]
mod tests;
