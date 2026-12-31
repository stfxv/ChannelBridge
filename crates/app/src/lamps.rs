//! Lamps for the inputs. Each state has its own shape and words, so color only helps.
use crate::controls::show_text;
use channelbridge_core::lamp::Lamp;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{NSAccessibility, NSColor, NSFont, NSImage, NSImageView, NSTextField, NSView};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};
use std::cell::Cell;

const LAMP_SIZE: NSSize = NSSize::new(18.0, 18.0);
/// From the left edge of a lamp to the text beside it.
const TEXT_OFFSET: f64 = 20.0;
const NAME_WIDTH: f64 = 60.0;
/// Four entries fill the 340 points between the margins of a window.
const LEGEND_STEP: f64 = 85.0;

/// A system symbol that macOS 13 has.
#[must_use]
fn symbol(lamp: Lamp) -> &'static str {
    match lamp {
        Lamp::NoData => "circle.dashed",
        Lamp::Quiet => "circle",
        Lamp::Voice => "circle.fill",
        Lamp::Clipped => "exclamationmark.triangle.fill",
    }
}
/// These colors adapt to light and dark mode by themselves.
#[must_use]
fn color(lamp: Lamp) -> Retained<NSColor> {
    match lamp {
        Lamp::NoData | Lamp::Quiet => NSColor::secondaryLabelColor(),
        Lamp::Voice => NSColor::systemGreenColor(),
        Lamp::Clipped => NSColor::systemRedColor(),
    }
}
#[must_use]
fn words(lamp: Lamp) -> &'static str {
    match lamp {
        Lamp::NoData => "未取得",
        Lamp::Quiet => "音声なし",
        Lamp::Voice => "音声あり",
        Lamp::Clipped => "音割れ",
    }
}
/// What hovering says: the state, and what to do about it.
#[must_use]
fn help(lamp: Lamp) -> &'static str {
    match lamp {
        Lamp::NoData => "入力データが届いていません。",
        Lamp::Quiet => "データは届いていますが、直近3秒間に声の大きさの音はありません。",
        Lamp::Voice => "直近3秒間に声の大きさの音が届きました。",
        Lamp::Clipped => {
            "直近3秒間に入力が大きすぎて音割れしました。入力機器のゲインを下げてください。"
        }
    }
}

/// The picture of each state. All lamps of a window share one set.
pub(crate) struct LampImages([Option<Retained<NSImage>>; Lamp::ALL.len()]);
impl LampImages {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self(Lamp::ALL.map(|lamp| {
            NSImage::imageWithSystemSymbolName_accessibilityDescription(
                &NSString::from_str(symbol(lamp)),
                Some(&NSString::from_str(words(lamp))),
            )
        }))
    }
    #[must_use]
    fn get(&self, lamp: Lamp) -> Option<&NSImage> {
        self.0[lamp as usize].as_deref()
    }
}

#[must_use]
fn add_lamp(main: MainThreadMarker, view: &NSView, origin: NSPoint) -> Retained<NSImageView> {
    let lamp = NSImageView::new(main);
    lamp.setFrame(NSRect::new(origin, LAMP_SIZE));
    view.addSubview(&lamp);
    lamp
}
#[must_use]
fn add_text(
    main: MainThreadMarker,
    view: &NSView,
    lamp: NSPoint,
    width: f64,
) -> Retained<NSTextField> {
    let text = NSTextField::labelWithString(&NSString::new(), main);
    text.setFrame(NSRect::new(
        NSPoint::new(lamp.x + TEXT_OFFSET, lamp.y),
        NSSize::new(width, LAMP_SIZE.height),
    ));
    view.addSubview(&text);
    text
}

/// A lamp with the name of its input.
pub(crate) struct InputLamp {
    lamp: Retained<NSImageView>,
    name: Retained<NSTextField>,
    shown: Cell<Option<(u32, Lamp)>>,
}
impl InputLamp {
    #[must_use]
    pub(crate) fn new(main: MainThreadMarker, view: &NSView, origin: NSPoint) -> Self {
        Self {
            lamp: add_lamp(main, view, origin),
            name: add_text(main, view, origin, NAME_WIDTH),
            shown: Cell::new(None),
        }
    }
    /// Costs nothing while the state stays, because AppKit draws only after a write.
    pub(crate) fn show(&self, images: &LampImages, channel: u32, lamp: Lamp) {
        let shown = Some((channel, lamp));
        if self.shown.replace(shown) == shown {
            return;
        }
        let name = format!("Ch {channel}");
        show_text(&self.name, &name);
        self.lamp.setImage(images.get(lamp));
        self.lamp.setContentTintColor(Some(&color(lamp)));
        let spoken = format!("{name} {}", words(lamp));
        self.lamp
            .setAccessibilityLabel(Some(&NSString::from_str(&spoken)));
        let help = NSString::from_str(help(lamp));
        self.lamp.setToolTip(Some(&help));
        self.name.setToolTip(Some(&help));
    }
    pub(crate) fn set_hidden(&self, hidden: bool) {
        if self.lamp.isHidden() != hidden {
            self.lamp.setHidden(hidden);
            self.name.setHidden(hidden);
        }
    }
    pub(crate) fn remove(&self) {
        self.lamp.removeFromSuperview();
        self.name.removeFromSuperview();
    }
    /// Checks what the views themselves show, not what was asked of them.
    pub(crate) fn smoke(&self, images: &LampImages, channel: u32, lamp: Lamp) {
        assert!(!self.lamp.isHidden() && !self.name.isHidden());
        assert_eq!(self.name.stringValue().to_string(), format!("Ch {channel}"));
        let image = self.lamp.image().expect("macOS has the symbol");
        assert!(std::ptr::eq(
            &*image,
            images.get(lamp).expect("macOS has the symbol")
        ));
        let spoken = self.lamp.accessibilityLabel().expect("a spoken state");
        assert_eq!(
            spoken.to_string(),
            format!("Ch {channel} {}", words(lamp)),
            "VoiceOver says the state that the shape shows"
        );
        let hover = self.lamp.toolTip().expect("a hover text");
        assert_eq!(hover.to_string(), help(lamp));
    }
    #[must_use]
    pub(crate) fn is_hidden(&self) -> bool {
        self.lamp.isHidden() && self.name.isHidden()
    }
}

/// Explains the shapes in one line. It stays gray, so that only a lamp in use has a color.
pub(crate) fn add_legend(
    main: MainThreadMarker,
    view: &NSView,
    images: &LampImages,
    origin: NSPoint,
) {
    let gray = NSColor::secondaryLabelColor();
    let font = NSFont::systemFontOfSize(NSFont::smallSystemFontSize());
    for (index, state) in Lamp::ALL.into_iter().enumerate() {
        let origin = NSPoint::new(origin.x + index as f64 * LEGEND_STEP, origin.y);
        let lamp = add_lamp(main, view, origin);
        lamp.setImage(images.get(state));
        lamp.setContentTintColor(Some(&gray));
        // The smaller font would stand above the middle of the lamp.
        let text_origin = NSPoint::new(origin.x, origin.y - 2.0);
        let text = add_text(main, view, text_origin, LEGEND_STEP - TEXT_OFFSET);
        text.setFont(Some(&font));
        text.setTextColor(Some(&gray));
        show_text(&text, words(state));
        let help = NSString::from_str(help(state));
        lamp.setToolTip(Some(&help));
        text.setToolTip(Some(&help));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_state_has_its_own_shape_and_words() {
        for describe in [symbol, words, help] {
            let descriptions = Lamp::ALL.map(describe);
            assert_eq!(HashSet::from(descriptions).len(), Lamp::ALL.len());
        }
        for lamp in Lamp::ALL {
            assert!(LampImages::new().get(lamp).is_some(), "{}", symbol(lamp));
        }
    }
}
