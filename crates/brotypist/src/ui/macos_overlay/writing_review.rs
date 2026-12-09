use super::{PassiveButton, PassivePanel, contains_rect, rect, visible};
use crate::{
    core::Rect,
    grammar::ReviewKind,
    platform::macos::input::{ChooserHitRegion, publish_review_hit_regions},
    runtime::Command,
};
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::*;
use objc2_foundation::{MainThreadMarker, NSObject, NSPoint, NSRect, NSString};
use serde::Deserialize;
use serde_json::Value;
use std::cell::{Cell, RefCell};

const MARKS: usize = 3;
const APPLY: usize = MARKS;
const DISMISS: usize = MARKS + 1;
const POPUP_WIDTH: f64 = 320.;

#[derive(Deserialize)]
struct Offer {
    id: u64,
    marks: Vec<Mark>,
}

#[derive(Deserialize)]
struct Mark {
    rect: Rect,
    edit: Edit,
}

#[derive(Deserialize)]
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

    fn color(&self) -> objc2::rc::Retained<NSColor> {
        match self.kind {
            ReviewKind::Grammar => NSColor::systemRedColor(),
            ReviewKind::Style => NSColor::systemGreenColor(),
        }
    }
}

#[derive(Default)]
struct TargetState {
    clicked: Cell<Option<usize>>,
    buttons: RefCell<[Option<objc2::rc::Retained<PassiveButton>>; MARKS + 2]>,
}

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = TargetState]
    struct ReviewTarget;
    impl ReviewTarget {
        #[unsafe(method(clicked:))]
        fn clicked(&self, sender: &NSButton) {
            let Ok(index) = usize::try_from(sender.tag()) else { return };
            if self.ivars().buttons.borrow().get(index).and_then(Option::as_ref)
                .is_some_and(|button| {
                    let installed: &NSButton = button;
                    std::ptr::eq(installed, sender)
                        && sender.isEnabled()
                        && !sender.isHiddenOrHasHiddenAncestor()
                        && contains_rect(sender.visibleRect(), sender.bounds())
                        && sender.window().is_some_and(|window| window.isVisible() && window.isOnActiveSpace())
                })
            {
                self.ivars().clicked.set(Some(index));
            }
        }
    }
);

pub(super) struct Overlay {
    mtm: MainThreadMarker,
    panels: [objc2::rc::Retained<PassivePanel>; MARKS],
    popup: objc2::rc::Retained<PassivePanel>,
    target: objc2::rc::Retained<ReviewTarget>,
    offer: Option<Offer>,
    open: Option<usize>,
}

impl Overlay {
    pub(super) fn new(mtm: MainThreadMarker) -> Self {
        let panels = std::array::from_fn(|index| {
            let panel = PassivePanel::create(
                mtm,
                &format!("inklow.writing-review.mark.{}", index + 1),
                "Writing suggestion underline",
                NSPopUpMenuWindowLevel,
                true,
            );
            panel.setHasShadow(false);
            panel
        });
        let popup = PassivePanel::create(
            mtm,
            "inklow.writing-review.popup",
            "Writing suggestion",
            NSPopUpMenuWindowLevel + 1,
            true,
        );
        let target = ReviewTarget::alloc(mtm).set_ivars(TargetState::default());
        let target = unsafe { msg_send![super(target), init] };
        Self {
            mtm,
            panels,
            popup,
            target,
            offer: None,
            open: None,
        }
    }

    fn button(
        &self,
        index: usize,
        frame: NSRect,
        title: &str,
        label: &str,
    ) -> objc2::rc::Retained<PassiveButton> {
        let button = PassiveButton::new(self.mtm, frame, None, 0);
        button.setTitle(&NSString::from_str(title));
        button.setTag(index as isize);
        unsafe {
            button.setTarget(Some(&self.target));
            button.setAction(Some(sel!(clicked:)));
            let _: () = msg_send![&*button, setAccessibilityLabel: &*NSString::from_str(label)];
        }
        self.target.ivars().buttons.borrow_mut()[index] = Some(button.clone());
        button
    }

    pub(super) fn present(&mut self, event: &Value) {
        let prev_open = self
            .open
            .and_then(|idx| self.offer.as_ref()?.marks.get(idx))
            .map(|mark| {
                (
                    mark.edit.kind,
                    mark.edit.original.clone(),
                    mark.edit.replacement.clone(),
                )
            });
        self.clear();
        let Ok(offer) = Offer::deserialize(event) else {
            return;
        };
        if offer.id == 0 || !(1..=MARKS).contains(&offer.marks.len()) {
            return;
        }
        let mut shown = 0usize;
        for (index, mark) in offer.marks.iter().enumerate() {
            let Some((anchor, screen)) = screen_rect(self.mtm, mark.rect) else {
                continue;
            };
            // Keep the click target in the bottom of the native text bounds,
            // tall enough to click comfortably without spilling past the line.
            let hit_h = anchor.size.height.clamp(6., 10.);
            let frame = rect([anchor.origin.x, anchor.origin.y, anchor.size.width, hit_h]);
            if !contains_rect(screen, frame) {
                continue;
            }
            let button = self.button(
                index,
                rect([0., 0., frame.size.width, hit_h]),
                "",
                &format!("{}: {}", mark.edit.label(), mark.edit.original),
            );
            button.setBordered(false);
            button.setToolTip(Some(&NSString::from_str(mark.edit.label())));
            let underline = NSView::initWithFrame(
                NSView::alloc(self.mtm),
                rect([0., 0., frame.size.width, 2.]),
            );
            underline.setWantsLayer(true);
            let panel = &self.panels[index];
            let appearance = panel.effectiveAppearance();
            let resolved_color = mark.edit.color();
            let block = block2::RcBlock::new(|| unsafe {
                if let Some(layer) = underline.layer() {
                    let color: *mut objc2_core_graphics::CGColor =
                        msg_send![&*resolved_color, CGColor];
                    let _: () = msg_send![&*layer, setBackgroundColor: color];
                    let _: () = msg_send![&*layer, setCornerRadius: 1.0_f64];
                }
            });
            appearance.performAsCurrentDrawingAppearance(&block);
            // The stroke is a sibling behind the transparent hit target.
            let surface = NSView::initWithFrame(
                NSView::alloc(self.mtm),
                rect([0., 0., frame.size.width, hit_h]),
            );
            surface.addSubview(&underline);
            surface.addSubview(&button);
            panel.setContentView(Some(&surface));
            panel.setFrame_display(frame, true);
            panel.orderFrontRegardless();
            panel.displayIfNeeded();
            shown += 1;
        }
        if shown == 0 {
            return;
        }
        let reopen = prev_open.and_then(|(kind, original, replacement)| {
            offer.marks.iter().position(|mark| {
                mark.edit.kind == kind
                    && mark.edit.original == original
                    && mark.edit.replacement == replacement
            })
        });
        self.offer = Some(offer);
        if let Some(index) = reopen {
            self.show_popup(index);
        }
        self.publish_targets();
    }

    fn close_popup(&mut self) {
        self.open = None;
        self.popup.orderOut(None);
        self.popup.setContentView(None);
        let mut buttons = self.target.ivars().buttons.borrow_mut();
        buttons[APPLY] = None;
        buttons[DISMISS] = None;
    }

    pub(super) fn clear(&mut self) {
        publish_review_hit_regions([None; MARKS + 1]);
        self.target.ivars().clicked.set(None);
        self.close_popup();
        for (index, panel) in self.panels.iter().enumerate() {
            panel.orderOut(None);
            panel.setContentView(None);
            self.target.ivars().buttons.borrow_mut()[index] = None;
        }
        self.offer = None;
    }

    pub(super) fn close(&mut self) {
        self.clear();
        for panel in &self.panels {
            panel.close();
        }
        self.popup.close();
    }

    fn show_popup(&mut self, index: usize) {
        self.close_popup();
        let Some(mark) = self.offer.as_ref().and_then(|o| o.marks.get(index)) else {
            return;
        };
        if !visible(&self.panels[index]) {
            return;
        }
        let Some((anchor, screen)) = screen_rect(self.mtm, mark.rect) else {
            return;
        };
        let title = NSTextField::labelWithString(&NSString::from_str(mark.edit.label()), self.mtm);
        title.setFont(Some(&NSFont::boldSystemFontOfSize(13.)));
        title.setTextColor(Some(&NSColor::labelColor()));
        let original = NSTextField::wrappingLabelWithString(
            &NSString::from_str(&mark.edit.original),
            self.mtm,
        );
        original.setTextColor(Some(&NSColor::secondaryLabelColor()));
        let replacement = NSTextField::wrappingLabelWithString(
            &NSString::from_str(&mark.edit.replacement),
            self.mtm,
        );
        replacement.setFont(Some(&NSFont::systemFontOfSize(14.)));
        let text_width = POPUP_WIDTH - 28.;
        let height = |label: &NSTextField| {
            label.cell().map_or(20., |cell| {
                cell.cellSizeForBounds(rect([0., 0., text_width, 240.]))
                    .height
                    .ceil()
                    .max(20.)
                    + 4.
            })
        };
        let old_height = height(&original);
        let new_height = height(&replacement);
        let h = old_height + new_height + 84.;
        let Some(frame) = popup_frame(anchor, screen, h) else {
            return;
        };
        let surface = NSVisualEffectView::initWithFrame(
            NSVisualEffectView::alloc(self.mtm),
            rect([0., 0., POPUP_WIDTH, h]),
        );
        surface.setMaterial(NSVisualEffectMaterial::Popover);
        surface.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
        surface.setState(NSVisualEffectState::Active);
        surface.setWantsLayer(true);
        unsafe {
            if let Some(layer) = surface.layer() {
                let _: () = msg_send![&*layer, setCornerRadius: 9.0_f64];
                let _: () = msg_send![&*layer, setMasksToBounds: true];
            }
        }
        title.setFrame(rect([14., h - 30., text_width, 18.]));
        original.setFrame(rect([14., h - 40. - old_height, text_width, old_height]));
        replacement.setFrame(rect([14., 40., text_width, new_height]));
        replacement.setAccessibilityLabel(Some(&NSString::from_str(&format!(
            "Replace with {}",
            mark.edit.replacement
        ))));
        for label in [&title, &original, &replacement] {
            surface.addSubview(label);
        }
        let dismiss = self.button(
            DISMISS,
            rect([143., 9., 88., 26.]),
            "Dismiss",
            "Dismiss suggestion",
        );
        let apply = self.button(
            APPLY,
            rect([233., 9., 73., 26.]),
            "Apply",
            "Apply suggestion",
        );
        dismiss.setBezelStyle(NSBezelStyle::Push);
        apply.setBezelStyle(NSBezelStyle::Push);
        surface.addSubview(&dismiss);
        surface.addSubview(&apply);
        self.popup.setContentView(Some(&surface));
        self.popup.setFrame_display(frame, true);
        self.popup.orderFrontRegardless();
        self.popup.displayIfNeeded();
        if visible(&self.popup) {
            self.open = Some(index);
        }
    }

    fn publish_targets(&self) {
        let Some(first) = NSScreen::screens(self.mtm).firstObject() else {
            publish_review_hit_regions([None; MARKS + 1]);
            return;
        };
        let top = first.frame().origin.y + first.frame().size.height;
        let buttons = self.target.ivars().buttons.borrow();
        let region = |panel: &PassivePanel, indices: &[usize]| {
            if !visible(panel) || panel.windowNumber() <= 0 {
                return None;
            }
            let mut region = ChooserHitRegion {
                window_number: panel.windowNumber(),
                button_rects: [[0.; 4]; 9],
                button_count: 0,
            };
            for index in indices {
                let button = buttons.get(*index)?.as_ref()?;
                if button.window()?.windowNumber() != region.window_number || !button.isEnabled() {
                    return None;
                }
                let frame =
                    panel.convertRectToScreen(button.convertRect_toView(button.bounds(), None));
                region.button_rects[region.button_count] = [
                    frame.origin.x,
                    top - frame.origin.y - frame.size.height,
                    frame.size.width,
                    frame.size.height,
                ];
                region.button_count += 1;
            }
            Some(region)
        };
        let regions = std::array::from_fn(|index| {
            if index < MARKS {
                region(&self.panels[index], &[index])
            } else {
                region(&self.popup, &[APPLY, DISMISS])
            }
        });
        publish_review_hit_regions(regions);
    }

    pub(super) fn tick(&mut self) -> Option<Command> {
        self.offer.as_ref()?;
        let click = self.target.ivars().clicked.take()?;
        let command = match click {
            APPLY if visible(&self.popup) => {
                let command = self.open.zip(self.offer.as_ref()).map(|(index, offer)| {
                    Command::ApplyWritingReview {
                        id: offer.id,
                        index,
                    }
                });
                self.clear();
                return command;
            }
            DISMISS => {
                let command = self.open.zip(self.offer.as_ref()).map(|(index, offer)| {
                    Command::DismissWritingReview {
                        id: offer.id,
                        index,
                    }
                });
                self.close_popup();
                command
            }
            index if index < MARKS => {
                if self.open == Some(index) {
                    self.close_popup();
                } else {
                    self.show_popup(index);
                }
                None
            }
            _ => None,
        };
        self.publish_targets();
        command
    }
}

fn screen_rect(mtm: MainThreadMarker, bounds: Rect) -> Option<(NSRect, NSRect)> {
    if !bounds.iter().all(|n| n.is_finite()) || bounds[2] < 3. || bounds[3] < 6. {
        return None;
    }
    let screens = NSScreen::screens(mtm);
    let primary = screens.firstObject()?.frame();
    let anchor = rect([
        bounds[0],
        primary.origin.y + primary.size.height - bounds[1] - bounds[3],
        bounds[2],
        bounds[3],
    ]);
    let screen = screens
        .iter()
        .find(|screen| contains_rect(screen.visibleFrame(), anchor))?;
    Some((anchor, screen.visibleFrame()))
}

fn popup_frame(anchor: NSRect, screen: NSRect, h: f64) -> Option<NSRect> {
    let min = NSPoint::new(screen.origin.x + 8., screen.origin.y + 8.);
    let max = NSPoint::new(
        screen.origin.x + screen.size.width - 8.,
        screen.origin.y + screen.size.height - 8.,
    );
    if !h.is_finite() || h <= 0. || max.x - min.x < POPUP_WIDTH {
        return None;
    }
    let x = anchor.origin.x.clamp(min.x, max.x - POPUP_WIDTH);
    let below = anchor.origin.y - h - 7.;
    let above = anchor.origin.y + anchor.size.height + 7.;
    let y = [below, above]
        .into_iter()
        .find(|y| *y >= min.y && *y + h <= max.y)?;
    Some(rect([x, y, POPUP_WIDTH, h]))
}

#[cfg(feature = "native-smoke")]
pub(crate) fn smoke() -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    use serde_json::json;

    let mtm = MainThreadMarker::new().context("AppKit smoke requires the main thread")?;
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let key_before = app.keyWindow();
    let screen = NSScreen::screens(mtm)
        .firstObject()
        .context("No AppKit display available")?;
    let primary_top = screen.frame().origin.y + screen.frame().size.height;
    let v = screen.visibleFrame();
    let x = v.origin.x + 100.;
    let y = primary_top - v.origin.y - v.size.height + 180.;
    let mut overlay = Overlay::new(mtm);
    // Exercise only application-owned views and actions. No activation,
    // real pointer delivery, native input hooks, or external fields.
    for panel in overlay.panels.iter().chain(std::iter::once(&overlay.popup)) {
        panel.setAlphaValue(0.);
        panel.setIgnoresMouseEvents(true);
    }
    let mut event = json!({"id": 8, "marks": [
        {"rect": [x,y,40.,17.], "edit":{"kind":"grammar","original":"She go","replacement":"She goes"}},
        {"rect": [x+55.,y,100.,17.], "edit":{"kind":"style","original":"at this point in time","replacement":"now"}}
    ]});
    overlay.present(&event);
    for (index, panel) in overlay.panels[..2].iter().enumerate() {
        ensure!(visible(panel), "Owned underline panel is hidden");
        let surface = panel.contentView().context("Underline is missing")?;
        let line = surface
            .subviews()
            .firstObject()
            .context("Underline stroke is missing")?;
        let bitmap = line
            .bitmapImageRepForCachingDisplayInRect(line.bounds())
            .context("Underline could not rasterize")?;
        line.cacheDisplayInRect_toBitmapImageRep(line.bounds(), &bitmap);
        let pixel = bitmap
            .colorAtX_y(bitmap.pixelsWide() / 2, bitmap.pixelsHigh() / 2)
            .and_then(|color| color.colorUsingColorSpace(&NSColorSpace::sRGBColorSpace()))
            .context("Underline color is missing")?;
        ensure!(
            pixel.alphaComponent() > 0.8
                && if index == 0 {
                    pixel.redComponent() > pixel.greenComponent()
                } else {
                    pixel.greenComponent() > pixel.redComponent()
                },
            "Underline category has the wrong color"
        );
    }
    let press = |overlay: &Overlay, index: usize| -> anyhow::Result<_> {
        let button = overlay.target.ivars().buttons.borrow()[index]
            .clone()
            .context("Native control is missing")?;
        unsafe { button.performClick(None) };
        Ok(button)
    };
    press(&overlay, 0)?;
    ensure!(
        overlay.tick().is_none() && overlay.open == Some(0),
        "Grammar popup failed to open"
    );
    let old_apply = overlay.target.ivars().buttons.borrow()[APPLY]
        .clone()
        .context("Apply is missing")?;
    event["id"] = 9.into();
    overlay.present(&event);
    press(&overlay, 1)?;
    ensure!(
        overlay.tick().is_none() && overlay.open == Some(1),
        "Wording popup failed to open"
    );
    unsafe { old_apply.performClick(None) };
    ensure!(overlay.tick().is_none(), "A stale Apply remained active");
    press(&overlay, APPLY)?;
    ensure!(
        matches!(
            overlay.tick(),
            Some(Command::ApplyWritingReview { id: 9, index: 1 })
        ) && app.keyWindow() == key_before,
        "Apply did not target the current mark, or the popup took keyboard focus"
    );
    overlay.close();
    Ok(())
}
