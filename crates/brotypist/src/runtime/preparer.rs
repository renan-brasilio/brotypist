//! Latest-only asynchronous preparation boundary for optional context and
//! personalization. Cancellation invalidates before any sensitive source is
//! read and after every wait; implementations retain cleanup ownership.
use super::{
    SharedStorage, WakeSignal, context_status, first, history_use_allowed, locked, scope_context,
};
use crate::{
    config::{self, Config, ScopedPreference},
    core::{Authority, Snapshot, SnapshotKey},
    features,
    platform::{self, ContextRead},
    providers::GenerationOptions,
    system,
};
use anyhow::Result;
use std::{
    collections::{BTreeSet, VecDeque},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Worker-local optional sources. Injection replaces external I/O only; the
/// production preparer still owns epoch, ticket, consent and result fences.
pub trait BackgroundReaders: Send + Sync {
    fn clipboard(
        &self,
        live: Arc<dyn Fn() -> bool + Send + Sync>,
        authorized: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<String>;
    fn screen(
        &self,
        snapshot: &Snapshot,
        ticket: &dyn platform::DetachedContextRead,
        authorized: &dyn Fn() -> bool,
        max_chars: usize,
        accessibility: bool,
        screenshot: bool,
    ) -> Result<ContextRead>;
}
pub struct NativeBackgroundReaders;
impl BackgroundReaders for NativeBackgroundReaders {
    fn clipboard(
        &self,
        live: Arc<dyn Fn() -> bool + Send + Sync>,
        authorized: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<String> {
        system::clipboard_text_shared(live, authorized)
    }
    fn screen(
        &self,
        snapshot: &Snapshot,
        ticket: &dyn platform::DetachedContextRead,
        guard: &dyn Fn() -> bool,
        max_chars: usize,
        accessibility: bool,
        screenshot: bool,
    ) -> Result<ContextRead> {
        system::screen_context_detached(
            snapshot,
            ticket,
            guard,
            max_chars,
            accessibility,
            screenshot,
        )
    }
}

pub struct Preparation {
    pub token: u64,
    pub epoch: u64,
    pub snapshot: Snapshot,
    pub config: Config,
    pub mode: String,
    pub anchor: String,
    pub references: Vec<(String, String)>,
    pub context_ticket: Option<Box<dyn platform::DetachedContextRead>>,
    pub authorization_ticket: Option<Box<dyn platform::DetachedContextRead>>,
    pub hard_disabled_apps: BTreeSet<String>,
    pub browser_apps: BTreeSet<String>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextCollectorOutcome {
    #[default]
    Off,
    TimedOut,
    TokenStale,
    TicketUnavailable,
    AuthorizationStale,
    Ready,
    Empty,
    Blocked,
    Stale,
    Unavailable,
    Error,
    ScreenPermission,
}
impl ContextCollectorOutcome {
    pub(super) fn from_status(status: &str) -> Self {
        match status {
            "ready" => Self::Ready,
            "empty" => Self::Empty,
            "blocked" => Self::Blocked,
            "stale" => Self::Stale,
            "unavailable" => Self::Unavailable,
            "screen_permission" => Self::ScreenPermission,
            _ => Self::Error,
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextAttachmentOutcome {
    #[default]
    NoReferences,
    RankerEmpty,
    Attached,
    Expired,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct ContextPreparationDiagnostic {
    pub(super) screen: ContextCollectorOutcome,
    pub(super) clipboard: ContextCollectorOutcome,
    pub(super) attachment: ContextAttachmentOutcome,
}
pub(super) fn context_attachment_outcome(references: bool, attached: bool) -> ContextAttachmentOutcome {
    if attached {
        ContextAttachmentOutcome::Attached
    } else if references {
        ContextAttachmentOutcome::RankerEmpty
    } else {
        ContextAttachmentOutcome::NoReferences
    }
}
pub struct Prepared {
    pub token: u64,
    pub epoch: u64,
    pub options: GenerationOptions,
    pub context_status: String,
    pub context_diagnostic: ContextPreparationDiagnostic,
    pub warning: String,
    pub reference_expires: Option<Instant>,
}
pub struct ContextPreparation {
    pub token: u64,
    pub epoch: u64,
    pub snapshot: Snapshot,
    pub config: Config,
    pub ticket: Box<dyn platform::DetachedContextRead>,
}
pub struct ContextUpdate {
    pub epoch: u64,
    pub key: SnapshotKey,
    pub authority: Authority,
    pub status: String,
}
/// Latest-only asynchronous boundary; cancellation invalidates before any sensitive
/// source is read and after every wait. Implementations retain cleanup ownership.
pub trait Preparer {
    fn submit(&mut self, request: Preparation);
    fn prefetch(&mut self, request: ContextPreparation);
    fn context_updates(&mut self) -> Vec<ContextUpdate>;
    fn cancel(&mut self);
    fn poll(&mut self) -> Vec<Prepared>;
    fn request_stop(&mut self);
    fn is_stopped(&mut self) -> bool;
    fn set_wakeup(&mut self, _callback: Option<Arc<dyn Fn() + Send + Sync>>) {}
    fn rearm_wake(&mut self) {}
}
pub(super) struct ScreenJob {
    token: u64,
    epoch: u64,
    snapshot: Snapshot,
    config: Config,
    ticket: Box<dyn platform::DetachedContextRead>,
}
pub(super) struct ScreenOwner {
    job_token: u64,
    consumer_token: u64,
    epoch: u64,
    key: SnapshotKey,
    authority: Authority,
    accessibility: bool,
    screenshot: bool,
}
impl ScreenOwner {
    fn new(token: u64, epoch: u64, snapshot: &Snapshot, config: &Config) -> Self {
        Self {
            job_token: token,
            consumer_token: token,
            epoch,
            key: snapshot.key(),
            authority: snapshot.authority(),
            accessibility: config.screen_context,
            screenshot: config.screenshot_context,
        }
    }
    fn matches(&self, request: &Preparation) -> bool {
        self.epoch == request.epoch
            && self.key == request.snapshot.key()
            && self.authority == request.snapshot.authority()
            && self.accessibility == request.config.screen_context
            && self.screenshot == request.config.screenshot_context
    }
}
pub(super) struct PreparationState {
    pub(super) pending: Option<Preparation>,
    pub(super) results: VecDeque<Prepared>,
    pub(super) stopped: bool,
    pub(super) screen_pending: Option<ScreenJob>,
    pub(super) screen_owner: Option<ScreenOwner>,
    pub(super) screen_result: Option<(u64, u64, ContextRead, Instant)>,
    pub(super) context_updates: VecDeque<ContextUpdate>,
}
pub struct AsyncPreparer {
    pub(super) state: Arc<(Mutex<PreparationState>, Condvar)>,
    thread: Option<JoinHandle<()>>,
    screen_thread: Option<JoinHandle<()>>,
    pub(super) wake: Arc<WakeSignal>,
}
impl AsyncPreparer {
    pub fn new(
        storage: SharedStorage,
        epoch: Arc<AtomicU64>,
        readers: Arc<dyn BackgroundReaders>,
    ) -> Result<Self> {
        let wake = Arc::new(WakeSignal::default());
        let screen_wake = wake.clone();
        let state = Arc::new((
            Mutex::new(PreparationState {
                pending: None,
                results: VecDeque::new(),
                stopped: false,
                screen_pending: None,
                screen_owner: None,
                screen_result: None,
                context_updates: VecDeque::new(),
            }),
            Condvar::new(),
        ));
        let shared = state.clone();
        let screen_epoch = epoch.clone();
        let screen_readers = readers.clone();
        let screen_thread = thread::Builder::new()
            .name("brotypist-window-context".into())
            .spawn(move || {
                loop {
                    let job = {
                        let mut s = locked(&shared.0);
                        while s.screen_pending.is_none() && !s.stopped {
                            s = shared
                                .1
                                .wait(s)
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                        }
                        if s.stopped {
                            break;
                        }
                        s.screen_pending.take().expect("screen job")
                    };
                    let guard =
                        || guard_epoch(&screen_epoch, job.epoch) && !locked(&shared.0).stopped;
                    if !guard() {
                        continue;
                    }
                    let result = screen_readers
                        .screen(
                            &job.snapshot,
                            &*job.ticket,
                            &guard,
                            2400,
                            job.config.screen_context,
                            job.config.screenshot_context,
                        )
                        .unwrap_or_else(|_| ContextRead {
                            text: String::new(),
                            status: "error".into(),
                            source: String::new(),
                        });
                    let mut s = locked(&shared.0);
                    if !s.stopped
                        && guard_epoch(&screen_epoch, job.epoch)
                        && s.screen_owner.as_ref().is_some_and(|owner| {
                            owner.job_token == job.token && owner.epoch == job.epoch
                        })
                    {
                        s.context_updates.clear();
                        s.context_updates.push_back(ContextUpdate {
                            epoch: job.epoch,
                            key: job.snapshot.key(),
                            authority: job.snapshot.authority(),
                            status: result.status.clone(),
                        });
                        let token = s
                            .screen_owner
                            .as_ref()
                            .expect("screen owner")
                            .consumer_token;
                        s.screen_result = Some((token, job.epoch, result, Instant::now()));
                        shared.1.notify_all();
                        drop(s);
                        screen_wake.signal();
                    }
                }
            })?;
        let shared = state.clone();
        let preparation_wake = wake.clone();
        let thread_result = thread::Builder::new()
            .name("brotypist-writing-preparation".into())
            .spawn(move || {
                loop {
                    let request = {
                        let mut s = locked(&shared.0);
                        while s.pending.is_none() && !s.stopped {
                            s = shared
                                .1
                                .wait(s)
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                        }
                        if s.stopped {
                            break;
                        }
                        s.pending.take().expect("pending request")
                    };
                    let expected = request.epoch;
                    let check_epoch = epoch.clone();
                    let check_state = shared.clone();
                    let guard: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
                        guard_epoch(&check_epoch, expected) && !locked(&check_state.0).stopped
                    });
                    let source_guard = guard.clone();
                    let authorization_available = request.authorization_ticket.is_some();
                    let authorization = request
                        .authorization_ticket
                        .map(|ticket| Arc::new(Mutex::new(ticket)));
                    let private_guard: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
                        if !source_guard() {
                            return false;
                        }
                        let safe = authorization
                            .as_ref()
                            .is_some_and(|ticket| locked(ticket).matches().unwrap_or(false));
                        safe && source_guard()
                    });
                    if !guard() {
                        continue;
                    }
                    let c = &request.config;
                    let snapshot = &request.snapshot;
                    let Ok(instructions) = c.resolve_instructions(
                        &snapshot.app_id,
                        &snapshot.domain,
                        (request.browser_apps.contains(&snapshot.app_id)
                            || platform::policy::is_browser(&[snapshot.app_id.as_str()]))
                            && c.app_rules.iter().any(|(key, rule)| {
                                key.starts_with("domain:") && rule.contains_key("custom_instructions")
                            }),
                    ) else {
                        continue;
                    };
                    let mut references = request.references;
                    let mut status = "off".to_owned();
                    let mut expires = None;
                    let mut context_diagnostic = ContextPreparationDiagnostic::default();
                    if c.screen_context || c.screenshot_context {
                        let s = locked(&shared.0);
                        let (mut s, _) = shared
                            .1
                            .wait_timeout_while(s, Duration::from_millis(250), |s| {
                                !s.stopped
                                    && guard_epoch(&epoch, expected)
                                    && s.pending.is_none()
                                    && s.screen_result.as_ref().is_none_or(|(token, ep, _, _)| {
                                        *token != request.token || *ep != expected
                                    })
                            })
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let collected = if !s.stopped && guard_epoch(&epoch, expected) {
                            context_diagnostic.screen = if s.screen_result.is_some() {
                                ContextCollectorOutcome::TokenStale
                            } else {
                                ContextCollectorOutcome::TimedOut
                            };
                            status = "unavailable".into();
                            if s.screen_result
                                .as_ref()
                                .is_some_and(|(token, ep, _, _)| {
                                    *token == request.token && *ep == expected
                                })
                            {
                                s.screen_owner = None;
                                s.screen_result.take()
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        drop(s);
                        if let Some((_, _, read, at)) = collected {
                            // A handed-off result keeps its original collection time.
                            // Revalidate the fresh consumer ticket outside the queue lock.
                            let ticket_current = request.context_ticket.as_ref().is_none_or(
                                |ticket| {
                                    guard()
                                        && ticket.matches_snapshot(snapshot)
                                        && ticket.matches().unwrap_or(false)
                                        && guard()
                                },
                            );
                            if ticket_current {
                                status = if context_status(&read.status) {
                                    read.status
                                } else {
                                    "error".into()
                                };
                                context_diagnostic.screen =
                                    ContextCollectorOutcome::from_status(&status);
                                if status == "ready"
                                    && ((read.source == "accessibility" && c.screen_context)
                                        || (read.source == "screenshot" && c.screenshot_context))
                                {
                                    references.push((read.source, first(&read.text, 2400)));
                                    expires = Some(at + Duration::from_secs(2));
                                }
                            } else {
                                status = "stale".into();
                                context_diagnostic.screen = ContextCollectorOutcome::Stale;
                            }
                        }
                    }
                    if !guard() {
                        continue;
                    }
                    if c.clipboard_context {
                        context_diagnostic.clipboard = if authorization_available {
                            ContextCollectorOutcome::AuthorizationStale
                        } else {
                            ContextCollectorOutcome::TicketUnavailable
                        };
                        if private_guard() {
                            match readers.clipboard(guard.clone(), private_guard.clone()) {
                                Ok(text) => {
                                    if private_guard() {
                                        if text.is_empty() {
                                            context_diagnostic.clipboard =
                                                ContextCollectorOutcome::Empty;
                                        } else {
                                            references
                                                .push(("clipboard".into(), first(&text, 4000)));
                                            status = "ready".into();
                                            context_diagnostic.clipboard =
                                                ContextCollectorOutcome::Ready;
                                            let until = Instant::now() + Duration::from_secs(2);
                                            expires = Some(
                                                expires.map_or(until, |at: Instant| at.min(until)),
                                            );
                                        }
                                    }
                                }
                                Err(_) => {
                                    status = "error".into();
                                    context_diagnostic.clipboard = ContextCollectorOutcome::Error;
                                }
                            }
                        }
                    }
                    if !guard() {
                        continue;
                    }
                    let mut warning = String::new();
                    let source_allowed = |app: &str, host: &str| {
                        !request.hard_disabled_apps.contains(app)
                            && history_use_allowed(c, app, host)
                            && !(request.browser_apps.contains(app)
                                && config::normalize_domain(host).is_err()
                                && c.has_domain_denial(ScopedPreference::UseHistory))
                    };
                    let personalization = if c.personalization_strength != 0
                        && source_allowed(&snapshot.app_id, &snapshot.domain)
                        && private_guard()
                    {
                        let result = {
                            let store = locked(&storage);
                            store.personalization(
                                &snapshot.app_id,
                                &snapshot.domain,
                                snapshot.prefix(),
                                c.personalization_strength,
                                &|app, host| guard() && source_allowed(app, host),
                            )
                        };
                        // Native post-authorization may block; history flushes must
                        // not inherit that wait through the shared storage mutex.
                        match result {
                            Ok(text) if private_guard() => text,
                            Ok(_) => String::new(),
                            Err(_) => {
                                warning = "Encrypted history is unavailable for personalization. Unlock your OS credential store or clear damaged history.".into();
                                String::new()
                            }
                        }
                    } else {
                        String::new()
                    };
                    if !guard() {
                        continue;
                    }
                    let options = GenerationOptions {
                        instructions,
                        context: crate::writing::reference_context(
                            snapshot.prefix(),
                            snapshot.selection_suffix(),
                            &references,
                            8000,
                        ),
                        personalization,
                        max_words: features::length_profile(&c.completion_length).1,
                        alternatives: request.mode == "alternatives",
                        anchor: request.anchor,
                        grammar_check: false,
                        writing_review: false,
                        utility: if request.mode == "synonyms" {
                            features::synonym_prompt(
                                snapshot.prefix(),
                                snapshot.selection_suffix(),
                                snapshot.selected_text(),
                            )
                        } else {
                            String::new()
                        },
                    };
                    context_diagnostic.attachment = context_attachment_outcome(
                        !references.is_empty(),
                        !options.context.is_empty(),
                    );
                    let mut s = locked(&shared.0);
                    if guard_epoch(&epoch, request.epoch) && !s.stopped && s.pending.is_none() {
                        s.results.clear();
                        s.results.push_back(Prepared {
                            token: request.token,
                            epoch: request.epoch,
                            options,
                            context_status: status,
                            context_diagnostic,
                            warning,
                            reference_expires: expires,
                        });
                        shared.1.notify_all();
                        drop(s);
                        preparation_wake.signal();
                    }
                }
            });
        match thread_result {
            Ok(thread) => Ok(Self {
                state,
                wake,
                thread: Some(thread),
                screen_thread: Some(screen_thread),
            }),
            Err(error) => {
                locked(&state.0).stopped = true;
                state.1.notify_all();
                let _ = screen_thread.join();
                Err(error.into())
            }
        }
    }
}
fn guard_epoch(epoch: &AtomicU64, expected: u64) -> bool {
    epoch.load(Ordering::Acquire) == expected
}
impl Preparer for AsyncPreparer {
    fn set_wakeup(&mut self, callback: Option<Arc<dyn Fn() + Send + Sync>>) {
        *locked(&self.wake.callback) = callback;
        self.wake.rearm();
    }
    fn submit(&mut self, mut request: Preparation) {
        scope_context(
            &mut request.config,
            &request.snapshot.app_id,
            &request.snapshot.domain,
            request.browser_apps.contains(&request.snapshot.app_id),
        );
        let mut s = locked(&self.state.0);
        if s.stopped {
            return;
        }
        let handoff = request.context_ticket.is_some()
            && s.screen_owner
                .as_ref()
                .is_some_and(|owner| owner.matches(&request))
            && s.screen_result
                .as_ref()
                .is_none_or(|(token, epoch, _, at)| {
                    s.screen_owner.as_ref().is_some_and(|owner| {
                        *token == owner.consumer_token && *epoch == owner.epoch
                    }) && Instant::now().saturating_duration_since(*at) < Duration::from_secs(2)
                });
        if handoff {
            s.screen_owner
                .as_mut()
                .expect("screen owner")
                .consumer_token = request.token;
            if let Some((token, _, _, _)) = s.screen_result.as_mut() {
                *token = request.token;
            }
        } else {
            s.screen_result = None;
            s.screen_owner = request.context_ticket.as_ref().map(|_| {
                ScreenOwner::new(
                    request.token,
                    request.epoch,
                    &request.snapshot,
                    &request.config,
                )
            });
            s.screen_pending = request.context_ticket.take().map(|ticket| ScreenJob {
                token: request.token,
                epoch: request.epoch,
                snapshot: request.snapshot.clone(),
                config: request.config.clone(),
                ticket,
            });
            if s.screen_pending.is_none() {
                s.screen_result = Some((
                    request.token,
                    request.epoch,
                    ContextRead {
                        text: String::new(),
                        status: "unavailable".into(),
                        source: String::new(),
                    },
                    Instant::now(),
                ));
            }
        }
        s.pending = Some(request);
        s.results.clear();
        self.state.1.notify_all();
    }
    fn prefetch(&mut self, mut request: ContextPreparation) {
        scope_context(
            &mut request.config,
            &request.snapshot.app_id,
            &request.snapshot.domain,
            false,
        );
        if !(request.config.screen_context || request.config.screenshot_context) {
            return;
        }
        let mut s = locked(&self.state.0);
        if s.stopped {
            return;
        }
        if s.pending.is_none() {
            s.screen_result = None;
            s.screen_owner = Some(ScreenOwner::new(
                request.token,
                request.epoch,
                &request.snapshot,
                &request.config,
            ));
            s.screen_pending = Some(ScreenJob {
                token: request.token,
                epoch: request.epoch,
                snapshot: request.snapshot,
                config: request.config,
                ticket: request.ticket,
            });
            self.state.1.notify_all();
        }
    }
    fn context_updates(&mut self) -> Vec<ContextUpdate> {
        locked(&self.state.0).context_updates.drain(..).collect()
    }
    fn cancel(&mut self) {
        let mut s = locked(&self.state.0);
        s.pending = None;
        s.screen_pending = None;
        s.screen_owner = None;
        s.screen_result = None;
        s.results.clear();
        s.context_updates.clear();
        self.state.1.notify_all();
    }
    fn poll(&mut self) -> Vec<Prepared> {
        self.wake.rearm();
        locked(&self.state.0).results.drain(..).collect()
    }
    fn rearm_wake(&mut self) {
        self.wake.rearm();
    }
    fn request_stop(&mut self) {
        let mut s = locked(&self.state.0);
        s.stopped = true;
        s.pending = None;
        s.screen_pending = None;
        s.screen_owner = None;
        s.screen_result = None;
        s.results.clear();
        s.context_updates.clear();
        self.state.1.notify_all();
    }
    fn is_stopped(&mut self) -> bool {
        for owner in [&mut self.thread, &mut self.screen_thread] {
            if owner.as_ref().is_some_and(JoinHandle::is_finished)
                && let Some(t) = owner.take()
            {
                let _ = t.join();
            }
        }
        self.thread.is_none() && self.screen_thread.is_none()
    }
}
impl Drop for AsyncPreparer {
    fn drop(&mut self) {
        self.request_stop();
        // Explicit shutdown polls without blocking. Abandoned construction/owner
        // teardown still retains both native-reader lifetimes until they exit.
        for owner in [&mut self.thread, &mut self.screen_thread] {
            if let Some(thread) = owner.take() {
                let _ = thread.join();
            }
        }
    }
}
