//! Non-activating Win32 writing-review underlines and Apply/Dismiss review popup.
//! Clicking an underline or action never takes keyboard focus from the target field.
use super::wide;
use crate::{core::Rect, grammar::ReviewKind, runtime::Command};
use anyhow::Result;
use serde::Deserialize;
use serde_json::Value;
use std::cell::RefCell;
use windows::Win32::System::SystemServices::{SS_CENTER, SS_NOPREFIX, SS_NOTIFY};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
    },
    core::{PCWSTR, w},
};

const MARKS: usize = 3;
pub(super) const APPLY_ID: usize = 101;
pub(super) const DISMISS_ID: usize = 102;
const KIND_STYLE_BIT: usize = 1 << 16;
const POPUP_WIDTH: f64 = 320.0;
const POPUP_HEIGHT: f64 = 124.0;

// GDI COLORREF is 0x00BBGGRR: red (#e53935) for grammar, green (#2e7d32) for style.
const GRAMMAR_COLOR: COLORREF = COLORREF(0x003539e5);
const STYLE_COLOR: COLORREF = COLORREF(0x00327d2e);

#[derive(Clone, Deserialize)]
struct Offer {
    id: u64,
    marks: Vec<Mark>,
}

#[derive(Clone, Deserialize)]
struct Mark {
    rect: Rect,
    edit: Edit,
}

#[derive(Clone, Deserialize)]
struct Edit {
    kind: ReviewKind,
    original: String,
    replacement: String,
}

impl Edit {
    fn label(&self) -> &'static str {
        match self.kind {
            ReviewKind::Grammar => "Grammar correction",
            ReviewKind::Style => "Wording suggestion",
        }
    }
}

#[derive(Clone, Copy)]
enum ReviewClick {
    Mark(usize),
    Apply,
    Dismiss,
}

thread_local! {
    static CLICKS: RefCell<Vec<ReviewClick>> = const { RefCell::new(Vec::new()) };
}

fn push_click(click: ReviewClick) {
    CLICKS.with(|q| q.borrow_mut().push(click));
}

unsafe extern "system" fn mark_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        mark_proc_inner(hwnd, msg, wp, lp)
    }))
    .unwrap_or_else(|_| unsafe { DefWindowProcW(hwnd, msg, wp, lp) })
}

unsafe fn mark_proc_inner(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_MOUSEACTIVATE {
        return LRESULT(MA_NOACTIVATE as isize);
    }
    if msg == WM_LBUTTONDOWN {
        if !unsafe { IsWindowVisible(hwnd).as_bool() } {
            return LRESULT(0);
        }
        let data = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as usize;
        let index = data & 0xffff;
        if index < MARKS {
            push_click(ReviewClick::Mark(index));
        }
        return LRESULT(0);
    }
    if matches!(msg, WM_PAINT | WM_PRINTCLIENT) {
        unsafe {
            let data = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as usize;
            let color = if data & KIND_STYLE_BIT != 0 {
                STYLE_COLOR
            } else {
                GRAMMAR_COLOR
            };
            let mut ps = PAINTSTRUCT::default();
            let dc = if msg == WM_PRINTCLIENT {
                HDC(wp.0 as *mut _)
            } else {
                BeginPaint(hwnd, &mut ps)
            };
            let mut rect = RECT::default();
            if GetClientRect(hwnd, &mut rect).is_ok() {
                let bg = CreateSolidBrush(COLORREF(0xff00ff));
                FillRect(dc, &rect, bg);
                let _ = DeleteObject(bg.into());
                let line_height = (rect.bottom - rect.top).clamp(2, 3);
                let line = RECT {
                    left: rect.left,
                    top: rect.top,
                    right: rect.right,
                    bottom: (rect.top + line_height).min(rect.bottom),
                };
                let brush = CreateSolidBrush(color);
                FillRect(dc, &line, brush);
                let _ = DeleteObject(brush.into());
            }
            if msg == WM_PAINT {
                let _ = EndPaint(hwnd, &ps);
            }
            return LRESULT(0);
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

unsafe extern "system" fn popup_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        popup_proc_inner(hwnd, msg, wp, lp)
    }))
    .unwrap_or_else(|_| unsafe { DefWindowProcW(hwnd, msg, wp, lp) })
}

unsafe fn popup_proc_inner(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_MOUSEACTIVATE {
        return LRESULT(MA_NOACTIVATE as isize);
    }
    if msg == WM_COMMAND {
        if !unsafe { IsWindowVisible(hwnd).as_bool() } {
            return LRESULT(0);
        }
        match wp.0 & 0xffff {
            APPLY_ID => push_click(ReviewClick::Apply),
            DISMISS_ID => push_click(ReviewClick::Dismiss),
            _ => {}
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

pub(super) struct WritingReviewOverlay {
    marks: [HWND; MARKS],
    popup: HWND,
    header: HWND,
    body: HWND,
    apply: HWND,
    dismiss: HWND,
    foreground: HWND,
    offer: Option<Offer>,
    open_index: Option<usize>,
}

impl WritingReviewOverlay {
    pub fn new(instance: HINSTANCE) -> Result<Self> {
        unsafe {
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(mark_proc),
                hInstance: instance,
                lpszClassName: w!("BroTypist.GDI.WritingReviewMark"),
                ..Default::default()
            });
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(popup_proc),
                hInstance: instance,
                lpszClassName: w!("BroTypist.GDI.WritingReviewPopup"),
                hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as *mut _),
                ..Default::default()
            });
            let mut marks = [HWND::default(); MARKS];
            for (index, slot) in marks.iter_mut().enumerate() {
                let window = CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_LAYERED,
                    w!("BroTypist.GDI.WritingReviewMark"),
                    w!("BroTypist writing review underline"),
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
                    for prev in marks.iter().take(index) {
                        let _ = DestroyWindow(*prev);
                    }
                    return Err(error.into());
                }
                SetWindowLongPtrW(window, GWLP_USERDATA, index as isize);
                *slot = window;
            }
            let popup = match CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                w!("BroTypist.GDI.WritingReviewPopup"),
                w!("BroTypist writing review"),
                WS_POPUP | WS_BORDER,
                0,
                0,
                320,
                124,
                None,
                None,
                Some(instance),
                None,
            ) {
                Ok(window) => window,
                Err(error) => {
                    for mark in marks {
                        let _ = DestroyWindow(mark);
                    }
                    return Err(error.into());
                }
            };
            let font = GetStockObject(DEFAULT_GUI_FONT);
            let make_child = |text: PCWSTR, style: WINDOW_STYLE, id: usize| -> Result<HWND> {
                let child = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("STATIC"),
                    text,
                    WS_CHILD | WS_VISIBLE | style,
                    0,
                    0,
                    10,
                    10,
                    Some(popup),
                    Some(HMENU(id as *mut _)),
                    Some(instance),
                    None,
                )?;
                SendMessageW(child, WM_SETFONT, Some(WPARAM(font.0 as usize)), None);
                Ok(child)
            };
            let header = make_child(w!(""), WINDOW_STYLE(SS_NOPREFIX.0), 1)?;
            let body = make_child(w!(""), WINDOW_STYLE(SS_NOPREFIX.0), 2)?;
            let apply = make_child(
                w!("Apply"),
                WS_BORDER | WINDOW_STYLE(SS_NOTIFY.0 | SS_CENTER.0),
                APPLY_ID,
            )?;
            let dismiss = make_child(
                w!("Dismiss"),
                WS_BORDER | WINDOW_STYLE(SS_NOTIFY.0 | SS_CENTER.0),
                DISMISS_ID,
            )?;
            Ok(Self {
                marks,
                popup,
                header,
                body,
                apply,
                dismiss,
                foreground: HWND::default(),
                offer: None,
                open_index: None,
            })
        }
    }

    pub fn present(&mut self, event: &Value) {
        // Any queued mark/action clicks belong to the superseded offer.
        CLICKS.with(|q| q.borrow_mut().clear());
        let Ok(mut offer) = serde_json::from_value::<Offer>(event.clone()) else {
            self.clear();
            return;
        };
        offer.marks.truncate(MARKS);
        if offer.marks.is_empty() {
            self.clear();
            return;
        }
        let foreground = unsafe { GetForegroundWindow() };
        if foreground.0.is_null() {
            self.clear();
            return;
        }
        let prev_open = self.open_index.and_then(|index| {
            let mark = self.offer.as_ref()?.marks.get(index)?;
            Some((
                mark.edit.kind,
                mark.edit.original.clone(),
                mark.edit.replacement.clone(),
            ))
        });
        let previous_open = prev_open.and_then(|(kind, original, replacement)| {
            offer.marks.iter().position(|mark| {
                mark.edit.kind == kind
                    && mark.edit.original == original
                    && mark.edit.replacement == replacement
            })
        });
        let dpi = unsafe { GetDpiForWindow(foreground) };
        let scale = if dpi == 0 { 96 } else { dpi } as f64 / 96.0;
        let hit_height = (8.0 * scale).round().clamp(6.0, 12.0) as i32;
        let mut shown = 0usize;
        for (index, hwnd) in self.marks.iter().enumerate() {
            if let Some(mark) = offer.marks.get(index) {
                let x = mark.rect[0].round() as i32;
                let y = (mark.rect[1] + mark.rect[3]).round() as i32;
                let width = mark.rect[2].round().max(12.0 * scale) as i32;
                let data = index
                    | if mark.edit.kind == ReviewKind::Style {
                        KIND_STYLE_BIT
                    } else {
                        0
                    };
                unsafe {
                    SetWindowLongPtrW(*hwnd, GWLP_USERDATA, data as isize);
                    if SetWindowPos(
                        *hwnd,
                        Some(HWND_TOPMOST),
                        x,
                        y,
                        width,
                        hit_height,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    )
                    .is_ok()
                    {
                        let _ = InvalidateRect(Some(*hwnd), None, true);
                        let _ = UpdateWindow(*hwnd);
                        shown += 1;
                    } else {
                        let _ = ShowWindow(*hwnd, SW_HIDE);
                    }
                }
            } else {
                unsafe {
                    let _ = ShowWindow(*hwnd, SW_HIDE);
                }
            }
        }
        if shown == 0 {
            self.clear();
            return;
        }
        self.foreground = foreground;
        self.offer = Some(offer);
        if let Some(index) = previous_open {
            self.open_popup(index);
        } else {
            self.hide_popup();
        }
    }

    fn open_popup(&mut self, index: usize) {
        let Some(mark) = self.offer.as_ref().and_then(|o| o.marks.get(index)) else {
            self.hide_popup();
            return;
        };
        let foreground = unsafe { GetForegroundWindow() };
        if foreground != self.foreground || foreground.0.is_null() {
            self.clear();
            return;
        }
        let dpi = unsafe { GetDpiForWindow(foreground) };
        let scale = if dpi == 0 { 96 } else { dpi } as f64 / 96.0;
        let width = (POPUP_WIDTH * scale).round() as i32;
        let height = (POPUP_HEIGHT * scale).round() as i32;
        let pad = (10.0 * scale).round() as i32;
        let btn_w = (88.0 * scale).round() as i32;
        let btn_h = (24.0 * scale).round() as i32;
        let header_h = (20.0 * scale).round() as i32;
        let body_h = (52.0 * scale).round() as i32;
        let mut work = RECT::default();
        let have_work = unsafe {
            SystemParametersInfoW(
                SPI_GETWORKAREA,
                0,
                Some((&mut work as *mut RECT).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
            .is_ok()
        };
        let mut x = mark.rect[0].round() as i32;
        let mut y = (mark.rect[1] + mark.rect[3] + 6.0 * scale).round() as i32;
        if have_work {
            x = x.clamp(work.left, (work.right - width).max(work.left));
            if y + height > work.bottom {
                y = (mark.rect[1].round() as i32 - height - (6.0 * scale).round() as i32)
                    .clamp(work.top, (work.bottom - height).max(work.top));
            }
        }
        let summary = format!("{}  ->  {}", mark.edit.original, mark.edit.replacement);
        unsafe {
            let header_w = wide(mark.edit.label());
            let body_w = wide(&summary);
            SendMessageW(
                self.header,
                WM_SETTEXT,
                None,
                Some(LPARAM(header_w.as_ptr() as isize)),
            );
            SendMessageW(
                self.body,
                WM_SETTEXT,
                None,
                Some(LPARAM(body_w.as_ptr() as isize)),
            );
            let _ = SetWindowPos(
                self.header,
                None,
                pad,
                pad,
                width - pad * 2,
                header_h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let _ = SetWindowPos(
                self.body,
                None,
                pad,
                pad + header_h + (4.0 * scale).round() as i32,
                width - pad * 2,
                body_h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let btn_y = height - pad - btn_h - (2.0 * scale).round() as i32;
            let _ = SetWindowPos(
                self.apply,
                None,
                pad,
                btn_y,
                btn_w,
                btn_h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let _ = SetWindowPos(
                self.dismiss,
                None,
                pad + btn_w + pad,
                btn_y,
                btn_w,
                btn_h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let _ = SetWindowPos(
                self.popup,
                Some(HWND_TOPMOST),
                x,
                y,
                width,
                height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = InvalidateRect(Some(self.popup), None, true);
            let _ = UpdateWindow(self.popup);
        }
        self.open_index = Some(index);
    }

    fn hide_popup(&mut self) {
        self.open_index = None;
        unsafe {
            let _ = ShowWindow(self.popup, SW_HIDE);
        }
    }

    pub fn revalidate(&mut self) {
        if self.offer.is_some() {
            let current = unsafe { GetForegroundWindow() };
            if current != self.foreground || unsafe { IsIconic(self.foreground).as_bool() } {
                self.clear();
            }
        }
    }

    pub fn take_actions(&mut self) -> Vec<Command> {
        let clicks: Vec<ReviewClick> = CLICKS.with(|q| q.borrow_mut().drain(..).collect());
        let mut commands = Vec::new();
        for click in clicks {
            match click {
                ReviewClick::Mark(index) => self.open_popup(index),
                ReviewClick::Apply => {
                    if let (Some(offer), Some(index)) = (&self.offer, self.open_index)
                        && index < offer.marks.len()
                    {
                        commands.push(Command::ApplyWritingReview {
                            id: offer.id,
                            index,
                        });
                    }
                    self.hide_popup();
                }
                ReviewClick::Dismiss => {
                    if let (Some(offer), Some(index)) = (&self.offer, self.open_index)
                        && index < offer.marks.len()
                    {
                        commands.push(Command::DismissWritingReview {
                            id: offer.id,
                            index,
                        });
                    }
                    self.hide_popup();
                }
            }
        }
        commands
    }

    pub fn clear(&mut self) {
        self.offer = None;
        self.hide_popup();
        for hwnd in self.marks {
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        }
        CLICKS.with(|q| q.borrow_mut().clear());
    }

    #[cfg(feature = "native-smoke")]
    pub(super) fn smoke_marks(&self) -> [HWND; MARKS] {
        self.marks
    }

    #[cfg(feature = "native-smoke")]
    pub(super) fn smoke_popup(&self) -> HWND {
        self.popup
    }

    #[cfg(feature = "native-smoke")]
    pub(super) fn smoke_controls(&self) -> (HWND, HWND, HWND, HWND) {
        (self.header, self.body, self.apply, self.dismiss)
    }

    #[cfg(feature = "native-smoke")]
    pub(super) fn smoke_open_index(&self) -> Option<usize> {
        self.open_index
    }
}

impl Drop for WritingReviewOverlay {
    fn drop(&mut self) {
        self.clear();
        unsafe {
            let _ = DestroyWindow(self.popup);
            for hwnd in self.marks {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}
