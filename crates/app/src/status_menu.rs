//! Menu-bar item owns its menu; targets remain weak and main-thread only.
use channelbridge_core::CaptureState;
use channelbridge_core::worker::Snapshot;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::sel;
use objc2_app_kit::{NSApplication, NSImage, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem};
use objc2_foundation::{NSString, ns_string};
use std::cell::Cell;

pub(crate) fn send_action(wanted_send: bool) -> (&'static NSString, objc2::runtime::Sel) {
    if wanted_send {
        (ns_string!("停止"), sel!(stopSend:))
    } else {
        (ns_string!("送出開始"), sel!(startSend:))
    }
}

pub struct StatusMenu {
    item: Retained<NSStatusItem>,
    state: Retained<NSMenuItem>,
    send: Retained<NSMenuItem>,
    mute: Retained<NSMenuItem>,
    idle_image: Option<Retained<NSImage>>,
    send_image: Option<Retained<NSImage>>,
    mute_image: Option<Retained<NSImage>>,
    shown: Cell<Option<Shown>>,
}
/// The window and the menu show the same words for one state.
#[must_use]
pub(crate) fn state_text(state: CaptureState) -> &'static str {
    match state {
        CaptureState::Idle => "送出停止中",
        CaptureState::Connecting => "音声を接続しています",
        CaptureState::Previewing => "入力確認中 · 送出停止",
        CaptureState::Sending => "送出中",
        CaptureState::Recovering => "音声の再接続待ち",
        CaptureState::Suspended => "スリープ中 · 復帰を待っています",
        CaptureState::Blocked => "音声を開始できません",
    }
}
/// Everything the menu bar item depends on.
#[derive(Clone, Copy, PartialEq)]
struct Shown {
    state: CaptureState,
    wanted_send: bool,
    muted: bool,
    can_send: bool,
    can_mute: bool,
}
impl StatusMenu {
    pub fn new(main: MainThreadMarker, target: &AnyObject) -> Self {
        let item = NSStatusBar::systemStatusBar().statusItemWithLength(24.0);
        let menu = NSMenu::new(main);
        menu.setAutoenablesItems(false);
        // SAFETY: targets implement the matching one-argument selectors and
        // outlive this menu. NSApplication owns its terminate: implementation.
        let (state, send, mute) = unsafe {
            let state = menu.addItemWithTitle_action_keyEquivalent(
                ns_string!("入力確認待ち"),
                None,
                ns_string!(""),
            );
            state.setEnabled(false);
            let open = menu.addItemWithTitle_action_keyEquivalent(
                &NSString::from_str(&format!(
                    "{}を開く",
                    channelbridge_contract::DEPLOYMENT.app_name
                )),
                Some(sel!(showWindow:)),
                ns_string!(""),
            );
            open.setTarget(Some(target));
            let send = menu.addItemWithTitle_action_keyEquivalent(
                ns_string!("送出開始"),
                Some(sel!(startSend:)),
                ns_string!(""),
            );
            send.setTarget(Some(target));
            let mute = menu.addItemWithTitle_action_keyEquivalent(
                ns_string!("ミュート"),
                Some(sel!(toggleMute:)),
                ns_string!(""),
            );
            mute.setTarget(Some(target));
            let quit = menu.addItemWithTitle_action_keyEquivalent(
                ns_string!("終了"),
                Some(sel!(terminate:)),
                ns_string!(""),
            );
            quit.setTarget(Some(&NSApplication::sharedApplication(main)));
            (state, send, mute)
        };
        item.setMenu(Some(&menu));
        let image = |name| {
            let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                &NSString::from_str(name),
                Some(&NSString::from_str(
                    channelbridge_contract::DEPLOYMENT.app_name,
                )),
            );
            if let Some(image) = image.as_ref() {
                image.setTemplate(true);
            }
            image
        };
        Self {
            item,
            state,
            send,
            mute,
            idle_image: image("mic"),
            send_image: image("mic.fill"),
            mute_image: image("mic.slash"),
            shown: Cell::new(None),
        }
    }
    pub fn update(
        &self,
        main: MainThreadMarker,
        snapshot: &Snapshot,
        can_start: bool,
        can_mute: bool,
    ) {
        let shown = Shown {
            state: snapshot.state,
            wanted_send: snapshot.wanted_send,
            muted: snapshot.config.muted,
            can_send: !snapshot.finished && (snapshot.wanted_send || can_start),
            can_mute: can_mute && !snapshot.finished,
        };
        // AppKit redraws the menu bar item on every write, even if nothing changed.
        if self.shown.get() != Some(shown) {
            self.shown.set(self.write(main, shown).then_some(shown));
        }
    }
    /// Gets no snapshot, so a value that is missing from `Shown` cannot be written here.
    /// Returns false if the status bar had no button to receive the values.
    #[must_use]
    fn write(&self, main: MainThreadMarker, shown: Shown) -> bool {
        self.state
            .setTitle(&NSString::from_str(state_text(shown.state)));
        let (title, action) = send_action(shown.wanted_send);
        self.send.setTitle(title);
        // SAFETY: both selectors are implemented by the retained application delegate.
        unsafe {
            self.send.setAction(Some(action));
        }
        self.send.setEnabled(shown.can_send);
        self.mute.setTitle(if shown.muted {
            ns_string!("ミュート解除")
        } else {
            ns_string!("ミュート")
        });
        self.mute.setEnabled(shown.can_mute);
        let Some(button) = self.item.button(main) else {
            return false;
        };
        let image = if shown.muted {
            &self.mute_image
        } else if shown.state == CaptureState::Sending {
            &self.send_image
        } else {
            &self.idle_image
        };
        button.setImage(image.as_deref());
        button.setTitle(if image.is_none() {
            ns_string!("CB")
        } else {
            ns_string!("")
        });
        button.setToolTip(Some(&NSString::from_str(
            channelbridge_contract::DEPLOYMENT.app_name,
        )));
        true
    }
}
impl Drop for StatusMenu {
    fn drop(&mut self) {
        NSStatusBar::systemStatusBar().removeStatusItem(&self.item);
    }
}
