//! NSSpellChecker session: installed dictionaries only, no shared settings mutation.
use super::language::LanguageRecognizer;
use crate::{
    core::casefold,
    spelling::{SpellBackend, SpellWorkScope},
};
use anyhow::{Result, anyhow};
use objc2::{
    msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject},
};
use objc2_foundation::{NSRange, NSString};
use std::{
    collections::BTreeMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, ThreadId},
    time::{Duration, Instant},
};

const LANGUAGES_CACHE_TTL: Duration = Duration::from_secs(30);
const MAIN_THREAD_CALL_TIMEOUT: Duration = Duration::from_millis(250);

struct SendChecker(Retained<AnyObject>);
// SAFETY: Shared NSSpellChecker is acquired on main; when the GUI NSApplication
// run loop is active, all AppKit methods are marshalled onto the main queue via
// `run_on_main_if_gui`. In headless CLI/test runs it remains confined to the
// spelling worker thread by `MacSpellBackend::enter`.
unsafe impl Send for SendChecker {}
impl SendChecker {
    fn get(&self) -> &AnyObject {
        &self.0
    }
}

pub struct MacSpellBackend {
    checker: Retained<AnyObject>,
    tag: Option<isize>,
    recognizer: Option<LanguageRecognizer>,
    owner: Option<ThreadId>,
    closed: bool,
    cached_languages: Option<(Instant, Vec<String>, Vec<String>)>,
}
// The shared AppKit checker is acquired on main. Once moved to the spelling
// worker, all mutable native work (including cleanup) is thread-confined by enter,
// and AppKit calls are marshalled to the main queue whenever NSApp is running.
unsafe impl Send for MacSpellBackend {}
#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    static NSApp: *mut AnyObject;
}
#[link(name = "System")]
unsafe extern "C" {
    fn pthread_main_np() -> i32;
    static _dispatch_main_q: std::ffi::c_void;
    fn dispatch_async_f(
        queue: *const std::ffi::c_void,
        context: *mut std::ffi::c_void,
        work: unsafe extern "C" fn(*mut std::ffi::c_void),
    );
}

fn main_app_running() -> bool {
    unsafe {
        let app = NSApp;
        if app.is_null() {
            return false;
        }
        msg_send![app, isRunning]
    }
}

struct MainCall<T> {
    cancelled: AtomicBool,
    result: Mutex<Option<Result<T>>>,
    ready: Condvar,
}

/// Execute an AppKit `NSSpellChecker` call on the main queue when an active
/// `NSApplication` run loop is driving the main thread, using a bounded async
/// handoff so `SpellingService::close` / `Drop` on main can never deadlock.
/// Falls back to direct execution when already on main or in headless tests/CLI.
fn run_on_main_if_gui<T: Send + 'static, F: FnOnce() -> Result<T> + Send + 'static>(
    work: F,
) -> Result<T> {
    if unsafe { pthread_main_np() } != 0 || !main_app_running() {
        return work();
    }
    struct Packet<T, F> {
        call: Arc<MainCall<T>>,
        work: Option<F>,
    }
    unsafe extern "C" fn trampoline<T, F>(ctx: *mut std::ffi::c_void)
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T> + Send + 'static,
    {
        let mut packet = unsafe { Box::from_raw(ctx.cast::<Packet<T, F>>()) };
        if packet.call.cancelled.load(Ordering::Acquire) {
            return;
        }
        let outcome = if let Some(work) = packet.work.take() {
            objc2::rc::autoreleasepool(|_| match catch_unwind(AssertUnwindSafe(work)) {
                Ok(result) => result,
                Err(_) => Err(anyhow!("spelling-main-thread-panic")),
            })
        } else {
            Err(anyhow!("spelling-unavailable"))
        };
        let mut slot = packet
            .call
            .result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(outcome);
        packet.call.ready.notify_one();
    }
    let call = Arc::new(MainCall {
        cancelled: AtomicBool::new(false),
        result: Mutex::new(None),
        ready: Condvar::new(),
    });
    let packet = Box::new(Packet {
        call: Arc::clone(&call),
        work: Some(work),
    });
    unsafe {
        dispatch_async_f(
            std::ptr::addr_of!(_dispatch_main_q),
            Box::into_raw(packet).cast(),
            trampoline::<T, F>,
        );
    }
    let slot = call
        .result
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (mut slot, _) = call
        .ready
        .wait_timeout_while(slot, MAIN_THREAD_CALL_TIMEOUT, |slot| slot.is_none())
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(outcome) = slot.take() {
        outcome
    } else {
        call.cancelled.store(true, Ordering::Release);
        Err(anyhow!("spelling-main-thread-timeout"))
    }
}

fn close_tag_async_on_main(tag: isize) {
    unsafe extern "C" fn close_tag_on_main(ctx: *mut std::ffi::c_void) {
        let tag = ctx as isize;
        objc2::rc::autoreleasepool(|_| {
            if let Some(class) = AnyClass::get(c"NSSpellChecker") {
                unsafe {
                    let exists: bool = msg_send![class, sharedSpellCheckerExists];
                    if exists {
                        let checker: *mut AnyObject = msg_send![class, sharedSpellChecker];
                        if !checker.is_null() {
                            let _: () = msg_send![checker, closeSpellDocumentWithTag: tag];
                        }
                    }
                }
            }
        });
    }
    unsafe {
        dispatch_async_f(
            std::ptr::addr_of!(_dispatch_main_q),
            tag as *mut std::ffi::c_void,
            close_tag_on_main,
        );
    }
}

impl MacSpellBackend {
    pub fn new() -> Result<Self> {
        let class =
            AnyClass::get(c"NSSpellChecker").ok_or_else(|| anyhow!("spelling-unavailable"))?;
        unsafe {
            let exists: bool = msg_send![class, sharedSpellCheckerExists];
            if pthread_main_np() == 0 && !exists {
                return Err(anyhow!("spelling-main-thread-acquisition-required"));
            }
            let checker: *mut AnyObject = msg_send![class, sharedSpellChecker];
            let checker =
                Retained::retain(checker).ok_or_else(|| anyhow!("spelling-unavailable"))?;
            Ok(Self {
                checker,
                tag: None,
                recognizer: None,
                owner: None,
                closed: false,
                cached_languages: None,
            })
        }
    }
    fn enter(&mut self) -> Result<()> {
        if self.closed {
            return Err(anyhow!("spelling-closed"));
        }
        let current = thread::current().id();
        if self.owner.is_some_and(|owner| owner != current) {
            return Err(anyhow!("spelling-owner-thread-required"));
        }
        self.owner = Some(current);
        if self.tag.is_none() {
            let tag = run_on_main_if_gui(|| {
                let class = AnyClass::get(c"NSSpellChecker")
                    .ok_or_else(|| anyhow!("spelling-unavailable"))?;
                Ok(unsafe { msg_send![class, uniqueSpellDocumentTag] })
            })?;
            self.tag = Some(tag);
        }
        Ok(())
    }
    fn ensure_language(&mut self, language: &str) -> Result<String> {
        self.enter()?;
        let (available, _) = self.languages()?;
        if !available.iter().any(|v| v == language) {
            return Err(anyhow!("spelling-language-unavailable"));
        }
        Ok(language.to_owned())
    }
}
struct Pool(*mut std::ffi::c_void);
#[link(name = "objc")]
unsafe extern "C" {
    fn objc_autoreleasePoolPush() -> *mut std::ffi::c_void;
    fn objc_autoreleasePoolPop(pool: *mut std::ffi::c_void);
}
impl Drop for Pool {
    fn drop(&mut self) {
        unsafe { objc_autoreleasePoolPop(self.0) }
    }
}
unsafe fn strings(array: *mut AnyObject, limit: usize) -> Result<Vec<String>> {
    if array.is_null() {
        return Ok(Vec::new());
    }
    let count: usize = unsafe { msg_send![array, count] };
    if count > 4096 {
        return Err(anyhow!("spelling-result-unbounded"));
    }
    let mut result = Vec::with_capacity(count.min(limit));
    for i in 0..count.min(limit) {
        let item: *mut NSString = unsafe { msg_send![array,objectAtIndex:i] };
        if item.is_null() {
            return Err(anyhow!("spelling-result-unavailable"));
        }
        result.push(unsafe { &*item }.to_string());
    }
    Ok(result)
}
impl SpellBackend for MacSpellBackend {
    fn work_scope(&mut self) -> Result<Box<dyn SpellWorkScope>> {
        self.enter()?;
        Ok(Box::new(Pool(unsafe { objc_autoreleasePoolPush() })))
    }
    fn languages(&mut self) -> Result<(Vec<String>, Vec<String>)> {
        self.enter()?;
        if let Some((at, available, preferred)) = &self.cached_languages
            && at.elapsed() < LANGUAGES_CACHE_TTL
        {
            return Ok((available.clone(), preferred.clone()));
        }
        let checker = SendChecker(self.checker.clone());
        let (available, preferred) = run_on_main_if_gui(move || unsafe {
            let array: *mut AnyObject = msg_send![checker.get(), availableLanguages];
            let available = strings(array, 4096)?;
            let locale =
                AnyClass::get(c"NSLocale").ok_or_else(|| anyhow!("spelling-unavailable"))?;
            let locales: *mut AnyObject = msg_send![locale, preferredLanguages];
            let mut preferred = Vec::new();
            for item in strings(locales, 4096)? {
                let tag = item.replace('-', "_");
                let base = tag.split('_').next().unwrap_or("");
                if let Some(found) = available.iter().find(|v| **v == tag).or_else(|| {
                    available
                        .iter()
                        .find(|v| v.split('_').next().unwrap_or("").eq_ignore_ascii_case(base))
                }) && !preferred.contains(found)
                {
                    preferred.push(found.clone())
                }
            }
            let current: *mut NSString = msg_send![checker.get(), language];
            if !current.is_null() {
                let current = (&*current).to_string();
                if available.contains(&current) && !preferred.contains(&current) {
                    preferred.push(current)
                }
            }
            Ok((available, preferred))
        })?;
        self.cached_languages = Some((Instant::now(), available.clone(), preferred.clone()));
        Ok((available, preferred))
    }
    fn identify(&mut self, text: &str) -> Result<BTreeMap<String, f64>> {
        self.enter()?;
        if text.trim().is_empty() {
            return Ok(BTreeMap::new());
        }
        if self.recognizer.is_none() {
            self.recognizer = Some(LanguageRecognizer::new()?)
        }
        self.recognizer.as_mut().unwrap().identify(text)
    }
    fn misspelled(&mut self, word: &str, language: &str) -> Result<Vec<(usize, usize)>> {
        let language = self.ensure_language(language)?;
        let checker = SendChecker(self.checker.clone());
        let tag = self.tag.ok_or_else(|| anyhow!("spelling-unavailable"))?;
        let word = word.to_owned();
        run_on_main_if_gui(move || {
            let language = NSString::from_str(&language);
            let text = NSString::from_str(&word);
            let units = word.encode_utf16().count();
            let mut start = 0;
            let mut ranges = Vec::new();
            while start < units && ranges.len() < 8 {
                let range: NSRange = unsafe {
                    msg_send![checker.get(),checkSpellingOfString:&*text,startingAt:start as isize,language:&*language,wrap:false,inSpellDocumentWithTag:tag,wordCount:std::ptr::null_mut::<isize>()]
                };
                if range.length == 0 || range.location < start || range.location >= units {
                    break;
                }
                ranges.push((range.location, range.length.min(units - range.location)));
                let Some(next) = range.location.checked_add(range.length) else {
                    break;
                };
                start = next;
            }
            Ok(ranges)
        })
    }
    fn has_completions(&mut self, partial: &str, language: &str) -> Result<bool> {
        let language = self.ensure_language(language)?;
        let checker = SendChecker(self.checker.clone());
        let tag = self.tag.ok_or_else(|| anyhow!("spelling-unavailable"))?;
        let partial = partial.to_owned();
        run_on_main_if_gui(move || {
            let language = NSString::from_str(&language);
            let text = NSString::from_str(&partial);
            let values: *mut AnyObject = unsafe {
                msg_send![checker.get(),completionsForPartialWordRange:NSRange::new(0,partial.encode_utf16().count()),inString:&*text,language:&*language,inSpellDocumentWithTag:tag]
            };
            let folded = casefold(&partial);
            Ok(unsafe { strings(values, 4096) }?
                .iter()
                .any(|v| casefold(v) != folded))
        })
    }
    fn suggestions(
        &mut self,
        text: &str,
        start: usize,
        length: usize,
        language: &str,
    ) -> Result<(String, Vec<String>)> {
        if crate::spelling::utf16_slice(
            text,
            start,
            start
                .checked_add(length)
                .ok_or_else(|| anyhow!("spelling-range-invalid"))?,
        )
        .is_none()
        {
            return Err(anyhow!("spelling-range-invalid"));
        }
        let language = self.ensure_language(language)?;
        let checker = SendChecker(self.checker.clone());
        let tag = self.tag.ok_or_else(|| anyhow!("spelling-unavailable"))?;
        let text = text.to_owned();
        run_on_main_if_gui(move || {
            let language = NSString::from_str(&language);
            let text = NSString::from_str(&text);
            let range = NSRange::new(start, length);
            unsafe {
                let correction: *mut NSString = msg_send![checker.get(),correctionForWordRange:range,inString:&*text,language:&*language,inSpellDocumentWithTag:tag];
                let guesses: *mut AnyObject = msg_send![checker.get(),guessesForWordRange:range,inString:&*text,language:&*language,inSpellDocumentWithTag:tag];
                Ok((
                    if correction.is_null() {
                        String::new()
                    } else {
                        (&*correction).to_string()
                    },
                    strings(guesses, 5)?,
                ))
            }
        })
    }
    fn close(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        if self.owner.is_some_and(|id| id != thread::current().id()) {
            return Err(anyhow!("spelling-owner-thread-required"));
        }
        self.recognizer = None;
        if let Some(tag) = self.tag.take() {
            if unsafe { pthread_main_np() } != 0 || !main_app_running() {
                unsafe {
                    let _: () = msg_send![&*self.checker,closeSpellDocumentWithTag:tag];
                }
            } else {
                close_tag_async_on_main(tag);
            }
        }
        self.closed = true;
        Ok(())
    }
}
impl Drop for MacSpellBackend {
    fn drop(&mut self) {
        if self.close().is_err()
            && let Some(tag) = self.tag.take()
        {
            // Fallback close on main queue so the spell document tag is never leaked
            // if dropped off the owner thread.
            close_tag_async_on_main(tag);
        }
    }
}
pub fn spelling_backend() -> Option<Box<dyn SpellBackend>> {
    MacSpellBackend::new()
        .ok()
        .map(|backend| Box::new(backend) as Box<dyn SpellBackend>)
}
#[cfg(test)]
mod tests {
    #[test]
    fn cocoa_ranges_count_utf16() {
        assert_eq!("😀e\u{301}".encode_utf16().count(), 4);
        assert!(crate::spelling::utf16_slice("😀word", 1, 3).is_none());
    }
}
