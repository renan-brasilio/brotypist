//! Same-line GDI presentation. No ordinary-completion popup fallback.
use super::wide;
use crate::{
    core::{Authority, InlineRender, Rect, SnapshotKey},
    runtime::{Command, PaintObservation, PaintReporter, PresentationLane},
};
use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::{cell::Cell, time::Instant};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::Threading::GetCurrentThreadId,
        UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
    },
    core::{BOOL, PCWSTR, w},
};

#[derive(Clone, Deserialize)]
pub struct Presentation {
    pub key: SnapshotKey,
    pub authority: Authority,
    pub revision: u64,
    pub text: String,
    pub mode: String,
    pub rect: Option<Rect>,
    pub render: Option<InlineRender>,
    #[serde(default)]
    pub choices: Vec<String>,
}
impl Presentation {
    pub fn ack(&self, text: String) -> Command {
        Command::PresentationResult {
            key: self.key.clone(),
            authority: self.authority.clone(),
            revision: self.revision,
            visible_text: text,
            mode: self.mode.clone(),
        }
    }
}
struct PaintRegion(HRGN);
impl PaintRegion {
    fn new(rect: RECT) -> Option<Self> {
        let region = unsafe { CreateRectRgn(rect.left, rect.top, rect.right, rect.bottom) };
        if region.0.is_null() {
            None
        } else {
            Some(Self(region))
        }
    }
}
impl Drop for PaintRegion {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.0.into());
        }
    }
}
/// Proves complete coverage in our untransformed common BeginPaint DCs, which
/// never select application or meta clipping. Call only while an observation is
/// pending and before EndPaint. At most two temporary GDI regions are owned.
///
/// SYSRGN is the actual update-region / visible-area intersection, in screen
/// coordinates, and is current inside BeginPaint/EndPaint:
/// https://learn.microsoft.com/en-us/windows/win32/api/wingdi/nf-wingdi-getrandomrgn
/// GetClipRgn alone does NOT retrieve BeginPaint's clipping region:
/// https://learn.microsoft.com/en-us/windows/win32/api/wingdi/nf-wingdi-getcliprgn
/// RGN_DIFF preserves holes; only NULLREGION proves containment, not ERROR:
/// https://learn.microsoft.com/en-us/windows/win32/api/wingdi/nf-wingdi-combinergn
/// Common DCs reset to client-origin defaults on acquisition; neither caller
/// changes their mapping, layout, world transform, or meta region:
/// https://learn.microsoft.com/en-us/windows/win32/gdi/common-display-device-contexts
/// GetDCOrgEx supplies the physical-screen offset for those client coordinates:
/// https://learn.microsoft.com/en-us/windows/win32/api/wingdi/nf-wingdi-getdcorgex
pub(super) fn paint_covers(dc: HDC, rect: RECT) -> bool {
    if dc.0.is_null() || rect.left >= rect.right || rect.top >= rect.bottom {
        return false;
    }
    unsafe {
        let mut origin = POINT::default();
        if !GetDCOrgEx(dc, &mut origin).as_bool() {
            return false;
        }
        let (Some(left), Some(top), Some(right), Some(bottom)) = (
            rect.left.checked_add(origin.x),
            rect.top.checked_add(origin.y),
            rect.right.checked_add(origin.x),
            rect.bottom.checked_add(origin.y),
        ) else {
            return false;
        };
        let Some(required) = PaintRegion::new(RECT {
            left,
            top,
            right,
            bottom,
        }) else {
            return false;
        };
        let Some(clip) = PaintRegion::new(RECT::default()) else {
            return false;
        };
        // An unexpected application clip (or query failure) is unprovable under
        // this common-DC contract. It must not turn into a diagnostic receipt.
        GetClipRgn(dc, clip.0) == 0
            && GetRandomRgn(dc, clip.0, SYSRGN as i32) == 1
            && CombineRgn(Some(required.0), Some(required.0), Some(clip.0), RGN_DIFF) == NULLREGION
    }
}
struct Paint {
    text: Vec<u16>,
    font: HFONT,
    y: i32,
    color: COLORREF,
    transparent: bool,
    width: i32,
    height: i32,
    foreground: HWND,
    painted: Cell<bool>,
    diagnostic: Cell<Option<(u64, u64)>>,
    reporter: Option<PaintReporter>,
}
pub struct Overlay {
    window: HWND,
    // Raw pointer: GWLP_USERDATA hands the same address to WndProc, which can
    // re-enter synchronously from SetWindowPos/UpdateWindow. Every access is a
    // short, non-overlapping borrow; the box is reclaimed in Drop.
    paint: *mut Paint,
    pub current: Option<Presentation>,
    foreground: HWND,
    dpi: u32,
    pub visible: String,
}
#[cfg(feature = "native-smoke")]
static SMOKE_WM_PAINT_HITS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// `WS_EX_TRANSPARENT` instructs Win32 (`win32k`) to defer `WM_PAINT` and
/// `UpdateWindow` for the transparent window while any lower non-transparent
/// sibling on the same thread has a pending update region. Flushing visible
/// non-transparent same-thread siblings first allows `UpdateWindow` on the
/// click-through overlay to paint synchronously without dropping
/// `WS_EX_TRANSPARENT`.
unsafe fn flush_non_transparent_siblings(overlay: HWND) {
    unsafe extern "system" fn flush_sibling(hwnd: HWND, skip: LPARAM) -> BOOL {
        unsafe {
            if hwnd.0 as isize != skip.0
                && IsWindowVisible(hwnd).as_bool()
                && (GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT.0) == 0
            {
                let _ = UpdateWindow(hwnd);
            }
        }
        BOOL(1)
    }
    unsafe {
        let _ = EnumThreadWindows(
            GetCurrentThreadId(),
            Some(flush_sibling),
            LPARAM(overlay.0 as isize),
        );
    }
}

unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // No panic may cross the system ABI into the window manager.
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        dispatch(hwnd, msg, wp, lp)
    })) {
        Ok(result) => result,
        Err(_) => {
            #[cfg(feature = "native-smoke")]
            eprintln!("[windows-overlay] WndProc panic caught on msg={msg}");
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
    }
}
unsafe fn dispatch(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCHITTEST {
        return LRESULT(HTTRANSPARENT as isize);
    }
    if msg == WM_MOUSEACTIVATE {
        return LRESULT(MA_NOACTIVATE as isize);
    }
    if msg == WM_PAINT {
        #[cfg(feature = "native-smoke")]
        {
            let n = SMOKE_WM_PAINT_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            eprintln!(
                "[windows-overlay] WM_PAINT #{n} hwnd={:?} visible={} data={:#x}",
                hwnd.0,
                unsafe { IsWindowVisible(hwnd).as_bool() },
                unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as usize
            );
        }
        unsafe {
            let data = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Paint;
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            if let Some(p) = data.as_ref() {
                let brush = CreateSolidBrush(if p.transparent {
                    COLORREF(0xff00ff)
                } else {
                    COLORREF(GetSysColor(COLOR_WINDOW))
                });
                FillRect(
                    dc,
                    &RECT {
                        left: 0,
                        top: 0,
                        right: p.width,
                        bottom: p.height,
                    },
                    brush,
                );
                let _ = DeleteObject(brush.into());
                let old = SelectObject(dc, p.font.into());
                SetBkMode(dc, TRANSPARENT);
                SetTextColor(dc, p.color);
                let ok = TextOutW(dc, 0, p.y, &p.text).as_bool();
                p.painted.set(ok);
                #[cfg(feature = "native-smoke")]
                if !ok {
                    eprintln!(
                        "[windows-overlay] WM_PAINT TextOutW failed dc={:?} len={} err={:?}",
                        dc.0,
                        p.text.len(),
                        GetLastError()
                    );
                }
                // WM_PAINT may be queued across replacement or hiding. Its
                // identity lives beside the text being drawn, never in a
                // presentation receipt or a later lookup of the current view.
                if p.painted.get()
                    && !p.text.is_empty()
                    && p.diagnostic.get().is_some()
                    && p.reporter.is_some()
                    && IsWindowVisible(hwnd).as_bool()
                    && GetForegroundWindow() == p.foreground
                    && paint_covers(
                        dc,
                        RECT {
                            left: 0,
                            top: 0,
                            right: p.width,
                            bottom: p.height,
                        },
                    )
                {
                    if let Some(reporter) = &p.reporter {
                        if let Some((trace_id, view_serial)) = p.diagnostic.take() {
                            reporter(PaintObservation {
                                trace_id,
                                lane: PresentationLane::Inline,
                                view_serial,
                                painted_at: Instant::now(),
                            });
                        }
                    }
                }
                let _ = SelectObject(dc, old);
            }
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}
impl Overlay {
    pub fn new(instance: HINSTANCE) -> Result<Self> {
        unsafe {
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: instance,
                lpszClassName: w!("BroTypist.GDI.Inline"),
                ..Default::default()
            });
            let window = CreateWindowExW(
                WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW
                    | WS_EX_TOPMOST
                    | WS_EX_TRANSPARENT
                    | WS_EX_LAYERED,
                w!("BroTypist.GDI.Inline"),
                w!("BroTypist suggestion"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(instance),
                None,
            )?;
            if let Err(error) =
                SetLayeredWindowAttributes(window, COLORREF(0xff00ff), 255, LWA_COLORKEY)
            {
                let _ = DestroyWindow(window);
                return Err(error.into());
            }
            let paint = Box::into_raw(Box::new(Paint {
                text: Vec::new(),
                font: HFONT::default(),
                y: 0,
                color: COLORREF(0x888888),
                transparent: true,
                width: 1,
                height: 1,
                foreground: HWND::default(),
                painted: Cell::new(false),
                diagnostic: Cell::new(None),
                reporter: None,
            }));
            SetWindowLongPtrW(window, GWLP_USERDATA, paint as isize);
            #[cfg(feature = "native-smoke")]
            eprintln!(
                "[windows-overlay] new hwnd={:?} paint={:#x} proc={:#x}",
                window.0,
                paint as usize,
                procedure as *const () as usize
            );
            Ok(Self {
                window,
                paint,
                current: None,
                foreground: HWND::default(),
                dpi: 0,
                visible: String::new(),
            })
        }
    }
    #[cfg(feature = "native-smoke")]
    pub(super) fn smoke_window(&self) -> HWND {
        self.window
    }
    pub fn set_paint_reporter(&mut self, reporter: Option<PaintReporter>) {
        // Installing a reporter cannot retroactively observe an older view.
        unsafe {
            (*self.paint).diagnostic.set(None);
            (*self.paint).reporter = reporter;
        }
    }
    pub fn hide(&mut self) -> Option<Command> {
        unsafe {
            (*self.paint).diagnostic.set(None);
        }
        unsafe {
            let _ = ShowWindow(self.window, SW_HIDE);
        }
        self.visible.clear();
        self.current.take().map(|p| p.ack(String::new()))
    }
    pub fn valid(&self) -> bool {
        unsafe {
            self.current.is_none()
                || (GetForegroundWindow() == self.foreground
                    && IsWindowVisible(self.window).as_bool()
                    && !IsIconic(self.foreground).as_bool()
                    && GetDpiForWindow(self.foreground) == self.dpi
                    && (*self.paint).painted.get())
        }
    }
    pub fn show(&mut self, event: &Value) -> Result<Command> {
        let p: Presentation = serde_json::from_value(event.clone())?;
        let _ = self.hide();
        self.current = Some(p.clone());
        let diagnostic = &event["diagnostic"];
        let identity = (diagnostic["lane"] == "inline")
            .then(|| {
                Some((
                    diagnostic["trace_id"].as_u64().filter(|id| *id != 0)?,
                    diagnostic["view_serial"].as_u64().filter(|id| *id != 0)?,
                ))
            })
            .flatten();
        let result = self.present(&p, identity);
        match result {
            Ok(text) => {
                self.visible = text.clone();
                Ok(p.ack(text))
            }
            Err(err) => {
                #[cfg(feature = "native-smoke")]
                eprintln!("[windows-overlay] present refused: {err:#}");
                #[cfg(not(feature = "native-smoke"))]
                let _ = err;
                unsafe {
                    (*self.paint).diagnostic.set(None);
                }
                unsafe {
                    let _ = ShowWindow(self.window, SW_HIDE);
                }
                Ok(p.ack(String::new()))
            }
        }
    }
    fn present(&mut self, p: &Presentation, diagnostic: Option<(u64, u64)>) -> Result<String> {
        unsafe {
            ensure!(
                p.mode == "completion" || p.mode == "correction",
                "Chooser uses a separate explicit surface."
            );
            let caret = p.rect.ok_or_else(|| anyhow::anyhow!("No caret"))?;
            let r = p
                .render
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("No verified font"))?;
            ensure!(
                r.valid(Some(caret)) && r.source == "windows-uia-font-run" && r.suffix.is_empty(),
                "Unverified or occupied row"
            );
            self.foreground = GetForegroundWindow();
            ensure!(!self.foreground.0.is_null(), "No foreground window");
            let dpi = GetDpiForWindow(self.foreground);
            ensure!(dpi > 0, "Unknown DPI");
            self.dpi = dpi;
            let name = wide(&r.font_name);
            let font = CreateFontW(
                -(r.font_size * dpi as f64 / 72.0).round_ties_even() as i32,
                0,
                0,
                0,
                r.font_weight,
                u32::from(r.italic),
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                DEFAULT_QUALITY,
                0,
                PCWSTR(name.as_ptr()),
            );
            ensure!(!font.0.is_null(), "Font unavailable");
            let dc = CreateCompatibleDC(None);
            if dc.0.is_null() {
                let _ = DeleteObject(font.into());
                anyhow::bail!("No layout DC");
            }
            let old = SelectObject(dc, font.into());
            let mut tm = TEXTMETRICW::default();
            let mut face = [0u16; 256];
            let measured =
                GetTextMetricsW(dc, &mut tm).as_bool() && GetTextFaceW(dc, Some(&mut face)) > 0;
            let face = String::from_utf16_lossy(
                &face[..face.iter().position(|c| *c == 0).unwrap_or(face.len())],
            );
            let available = (r.clip_rect[0] + r.clip_rect[2] - caret[0]).floor() as i32;
            let fitted = if measured
                && (tm.tmAscent as f64 - r.ascent).abs() <= 1.0
                && (tm.tmDescent as f64 - r.descent).abs() <= 1.0
                && crate::core::casefold(&face) == crate::core::casefold(&r.font_name)
            {
                fit_text(dc, &p.text, available)
            } else {
                None
            };
            let _ = SelectObject(dc, old);
            let _ = DeleteDC(dc);
            let Some((text, units, size)) =
                fitted.filter(|_| GetForegroundWindow() == self.foreground)
            else {
                let _ = DeleteObject(font.into());
                anyhow::bail!("No visible same-line prefix");
            };
            if !(*self.paint).font.0.is_null() {
                let _ = DeleteObject((*self.paint).font.into());
            }
            (*self.paint).font = font;
            (*self.paint).text = units;
            (*self.paint).y = 0;
            (*self.paint).transparent = true;
            (*self.paint).color = COLORREF(0x888888);
            (*self.paint).width = size.cx.max(1);
            (*self.paint).height = tm.tmHeight;
            (*self.paint).foreground = self.foreground;
            (*self.paint).painted.set(false);
            (*self.paint).diagnostic.set(diagnostic);
            #[cfg(feature = "native-smoke")]
            let hits_before = SMOKE_WM_PAINT_HITS.load(std::sync::atomic::Ordering::Relaxed);
            SetWindowPos(
                self.window,
                Some(HWND_TOPMOST),
                caret[0].ceil() as i32,
                (r.baseline - r.ascent).round() as i32,
                size.cx,
                tm.tmHeight,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )?;
            #[cfg(feature = "native-smoke")]
            let hits_after_pos = SMOKE_WM_PAINT_HITS.load(std::sync::atomic::Ordering::Relaxed);
            let mut any_before = MSG::default();
            let has_any_before =
                PeekMessageW(&mut any_before, None, WM_PAINT, WM_PAINT, PM_NOREMOVE).as_bool();
            flush_non_transparent_siblings(self.window);
            let mut any_after = MSG::default();
            let has_any_after =
                PeekMessageW(&mut any_after, None, WM_PAINT, WM_PAINT, PM_NOREMOVE).as_bool();
            #[cfg(feature = "native-smoke")]
            if has_any_before || has_any_after {
                eprintln!(
                    "[windows-overlay] sibling flush any_before={has_any_before}:{:?} any_after={has_any_after}:{:?}",
                    any_before.hwnd.0, any_after.hwnd.0
                );
            }
            let inval_ok = InvalidateRect(Some(self.window), None, true).as_bool();
            let mut peek_before = MSG::default();
            let has_paint_before = PeekMessageW(
                &mut peek_before,
                Some(self.window),
                WM_PAINT,
                WM_PAINT,
                PM_NOREMOVE,
            )
            .as_bool();
            let update_ok = UpdateWindow(self.window).as_bool();
            let mut peek_after = MSG::default();
            let has_paint_after = PeekMessageW(
                &mut peek_after,
                Some(self.window),
                WM_PAINT,
                WM_PAINT,
                PM_NOREMOVE,
            )
            .as_bool();
            #[cfg(feature = "native-smoke")]
            let hits_after_update = SMOKE_WM_PAINT_HITS.load(std::sync::atomic::Ordering::Relaxed);
            let painted = (*self.paint).painted.get();
            let visible = IsWindowVisible(self.window).as_bool();
            let current_fg = GetForegroundWindow();
            let userdata = GetWindowLongPtrW(self.window, GWLP_USERDATA);
            let mut client = RECT::default();
            let _ = GetClientRect(self.window, &mut client);
            let mut wr = RECT::default();
            let _ = GetWindowRect(self.window, &mut wr);
            let wp = GetWindowLongPtrW(self.window, GWLP_WNDPROC) as usize;
            let style = GetWindowLongPtrW(self.window, GWL_STYLE) as u32;
            let exstyle = GetWindowLongPtrW(self.window, GWL_EXSTYLE) as u32;
            #[cfg(not(feature = "native-smoke"))]
            let (hits_before, hits_after_pos, hits_after_update) = (0usize, 0usize, 0usize);
            ensure!(
                painted && visible && current_fg == self.foreground,
                "Presentation refused (hwnd={:?}, painted={painted}, visible={visible}, fg_match={}, fg={:?}, expected={:?}, any={has_any_before}:{:?}/{has_any_after}:{:?}, inval={inval_ok}, peek={has_paint_before}/{has_paint_after}, update={update_ok}, hits={hits_before}/{hits_after_pos}/{hits_after_update}, userdata_match={}, client={}x{}, wr=({},{},{},{}), wp={wp:#x}, style={style:#x}, exstyle={exstyle:#x})",
                self.window.0,
                current_fg == self.foreground,
                current_fg.0,
                self.foreground.0,
                any_before.hwnd.0,
                any_after.hwnd.0,
                userdata == self.paint as isize,
                client.right - client.left,
                client.bottom - client.top,
                wr.left,
                wr.top,
                wr.right,
                wr.bottom
            );
            Ok(text)
        }
    }
}
impl Drop for Overlay {
    fn drop(&mut self) {
        unsafe {
            (*self.paint).diagnostic.set(None);
            let _ = ShowWindow(self.window, SW_HIDE);
            SetWindowLongPtrW(self.window, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.window);
            let paint = Box::from_raw(self.paint);
            if !paint.font.0.is_null() {
                let _ = DeleteObject(paint.font.into());
            }
        }
    }
}
/// Native GDI returns a UTF-16 fitting boundary; never acknowledge half a scalar.
pub fn fitted_prefix(text: &str, fit: usize) -> (&str, usize) {
    if text
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return ("", 0);
    }
    let (mut end, mut units) = (0, 0);
    for (index, c) in text.char_indices() {
        let next = units + c.len_utf16();
        if next > fit {
            break;
        }
        units = next;
        end = index + c.len_utf8();
    }
    (&text[..end], units)
}
pub unsafe fn fit_text(dc: HDC, text: &str, width: i32) -> Option<(String, Vec<u16>, SIZE)> {
    unsafe {
        if width <= 0 {
            return None;
        }
        let mut units: Vec<_> = text.encode_utf16().collect();
        let mut fit = 0i32;
        let mut size = SIZE::default();
        let length = i32::try_from(units.len()).ok()?;
        if !GetTextExtentExPointW(
            dc,
            PCWSTR(units.as_ptr()),
            length,
            width,
            Some(&mut fit),
            None,
            &mut size,
        )
        .as_bool()
            || fit < 0
            || fit > length
        {
            return None;
        }
        let (prefix, count) = fitted_prefix(text, fit as usize);
        if prefix.is_empty() {
            return None;
        }
        units.truncate(count);
        if !GetTextExtentPoint32W(dc, &units, &mut size).as_bool()
            || size.cx > width
            || size.cx <= 0
        {
            return None;
        }
        Some((prefix.into(), units, size))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_complete_native_utf16_prefix_is_acknowledged() {
        assert_eq!(fitted_prefix("a😀bc", 2), ("a", 1));
        assert_eq!(fitted_prefix("a😀bc", 3), ("a😀", 3));
        assert_eq!(fitted_prefix("private\nnext", 100), ("", 0));
        assert_eq!(fitted_prefix("abc", 0), ("", 0));
    }
    #[test]
    fn refusal_ack_carries_exact_authority() {
        let p = Presentation {
            key: crate::core::Snapshot::default().key(),
            authority: crate::core::Snapshot::default().authority(),
            revision: 42,
            text: "secret".into(),
            mode: "completion".into(),
            rect: None,
            render: None,
            choices: vec![],
        };
        match p.ack(String::new()) {
            Command::PresentationResult {
                revision,
                visible_text,
                ..
            } => {
                assert_eq!(revision, 42);
                assert!(visible_text.is_empty());
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn refused_inline_and_correction_views_never_report_a_paint() {
        use std::sync::{Arc, Mutex};

        let observations = Arc::new(Mutex::new(Vec::new()));
        let recorded = observations.clone();
        let instance = unsafe {
            windows::Win32::System::LibraryLoader::GetModuleHandleW(None)
                .unwrap()
                .into()
        };
        let mut overlay = Overlay::new(instance).unwrap();
        overlay.set_paint_reporter(Some(Arc::new(move |observation| {
            recorded.lock().unwrap().push(observation);
        })));
        let snapshot = crate::core::Snapshot::default();
        for (index, mode) in ["completion", "correction"].iter().enumerate() {
            let event = serde_json::json!({
                "key": snapshot.key(),
                "authority": snapshot.authority(),
                "revision": 42,
                "text": "a😀b",
                "mode": mode,
                "rect": null,
                "render": null,
                "diagnostic": {
                    "trace_id": index as u64 + 1,
                    "lane": "inline",
                    "view_serial": index as u64 + 10,
                },
            });
            assert!(matches!(
                overlay.show(&event).unwrap(),
                Command::PresentationResult { visible_text, .. } if visible_text.is_empty()
            ));
            // A queued native repaint must not turn a refusal or a hidden view
            // into an observation, even though WM_PAINT is actually dispatched.
            unsafe {
                SendMessageW(overlay.window, WM_PAINT, Some(WPARAM(0)), Some(LPARAM(0)));
            }
            let _ = overlay.hide();
            unsafe {
                SendMessageW(overlay.window, WM_PAINT, Some(WPARAM(0)), Some(LPARAM(0)));
            }
        }
        assert!(observations.lock().unwrap().is_empty());
    }
}
