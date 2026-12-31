//! Main-thread screen state and transactional control bindings.
use super::export::Export;
use crate::controls::enable;
use crate::controls::show_text;
use crate::controls::show_title;
use crate::input_meters::InputMeters;
use crate::overview::Overview;
use crate::routing_controls::RoutingControls;
use channelbridge_core::CaptureState;
use channelbridge_core::Command;
use channelbridge_core::Config;
use channelbridge_core::view::AudioDiagnostics;
use channelbridge_core::worker::Snapshot;
use channelbridge_core::worker::Worker;
use channelbridge_macos::permission::MicrophonePermission;
use channelbridge_macos::permission::Permission;
use objc2::MainThreadMarker;
use objc2::MainThreadOnly;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{
    NSBackingStoreType, NSButton, NSPopUpButton, NSTextField, NSWindow, NSWindowDelegate,
    NSWindowOcclusionState, NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString, ns_string};
use std::cell::Cell;
use std::cell::RefCell;

/// What may be wrong while the state looks right.
#[must_use]
fn warning_text(inventory_failed: bool, audio: Option<&AudioDiagnostics>) -> &'static str {
    if audio.is_some_and(|audio| audio.source_beyond_correction) {
        "入力機器の時計のずれが大きく、音が途切れます"
    } else if inventory_failed {
        "入力機器の一覧を確認できません"
    } else {
        ""
    }
}

pub(super) struct Screen {
    pub(super) export: Export,
    overview: RefCell<Option<Overview>>,
    overview_sent: Cell<bool>,
    pub(super) overview_button: Retained<NSButton>,
    pub(super) permission: MicrophonePermission,
    observed_permission: Cell<Option<Permission>>,
    pub(super) permission_button: Retained<NSButton>,
    pub(super) send_button: Retained<NSButton>,
    pub(super) mute_button: Retained<NSButton>,
    pub(super) auto_send_button: Retained<NSButton>,
    pub(super) meters: InputMeters,
    pub(super) routing: RoutingControls,
    pub(super) window: Retained<NSWindow>,
    pub(super) devices: Retained<NSPopUpButton>,
    format: Retained<NSTextField>,
    pub(super) status: Retained<NSTextField>,
    pub(super) warning: Retained<NSTextField>,
    settings_error: Option<String>,
    pub(super) device_items: RefCell<Vec<(String, String)>>,
    displayed_uid: RefCell<String>,
    pub(super) pending_attempt: Cell<Option<u64>>,
    pub(super) action_error: RefCell<Option<String>>,
    pub(super) menu_open: Cell<bool>,
}
/// False for a window that is closed, minimized or covered, and while the display sleeps.
#[must_use]
fn on_screen(window: &NSWindow) -> bool {
    window.isVisible()
        && window
            .occlusionState()
            .contains(NSWindowOcclusionState::Visible)
}
impl Screen {
    pub(super) fn new(main: MainThreadMarker, settings_error: Option<String>) -> Self {
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(380.0, 500.0));
        // SAFETY: main-thread allocation, initialized geometry and valid style.
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(main),
                frame,
                NSWindowStyleMask::Titled
                    | NSWindowStyleMask::Closable
                    | NSWindowStyleMask::Miniaturizable,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        // SAFETY: The retained window is live on the main thread; disabling release-on-
        // close preserves Rust ownership.
        unsafe {
            window.setReleasedWhenClosed(false);
        }
        window.setTitle(&NSString::from_str(
            channelbridge_contract::DEPLOYMENT.app_name,
        ));
        let devices = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(main),
            NSRect::new(NSPoint::new(20.0, 275.0), NSSize::new(340.0, 32.0)),
            false,
        );
        // Enabled after a valid settings snapshot arrives.
        devices.setEnabled(false);
        let format = NSTextField::labelWithString(ns_string!("—"), main);
        format.setFrame(NSRect::new(
            NSPoint::new(20.0, 240.0),
            NSSize::new(340.0, 24.0),
        ));
        let status = NSTextField::labelWithString(ns_string!("入力機器を確認しています"), main);
        status.setFrame(NSRect::new(
            NSPoint::new(20.0, 10.0),
            NSSize::new(340.0, 25.0),
        ));
        let warning = NSTextField::labelWithString(ns_string!(""), main);
        let view = window.contentView().expect("window content view");
        let meters = InputMeters::new(main, &view);
        let routing = RoutingControls::new(main, &view);
        view.addSubview(&devices);
        view.addSubview(&format);
        view.addSubview(&status);
        let children = view.subviews();
        for index in 0..children.len() {
            let child = children.objectAtIndex(index);
            let mut frame = child.frame();
            frame.origin.y += 70.0;
            child.setFrame(frame);
        }
        status.setFrame(NSRect::new(
            NSPoint::new(20.0, 10.0),
            NSSize::new(340.0, 25.0),
        ));
        let button = |title, x| {
            // SAFETY: no target/action yet; main-thread construction only.
            let button = unsafe {
                NSButton::buttonWithTitle_target_action(
                    &NSString::from_str(title),
                    None,
                    None,
                    main,
                )
            };
            button.setFrame(NSRect::new(NSPoint::new(x, 55.0), NSSize::new(105.0, 32.0)));
            view.addSubview(&button);
            button
        };
        let permission_button = button("マイクを許可", 20.0);
        let send_button = button("送出開始", 137.0);
        let mute_button = button("ミュート", 255.0);
        let overview_button = button("全入力のレベルを確認", 20.0);
        overview_button.setFrame(NSRect::new(
            NSPoint::new(20.0, 90.0),
            NSSize::new(340.0, 28.0),
        ));
        for index in 0..view.subviews().len() {
            let child = view.subviews().objectAtIndex(index);
            let mut frame = child.frame();
            frame.origin.y += 72.0;
            child.setFrame(frame);
        }
        status.setFrame(NSRect::new(
            NSPoint::new(20.0, 10.0),
            NSSize::new(340.0, 25.0),
        ));
        // SAFETY: the retained main-thread delegate installs target/action later.
        let auto_send_button = unsafe {
            NSButton::checkboxWithTitle_target_action(
                ns_string!("復帰時に自動送出"),
                None,
                None,
                main,
            )
        };
        auto_send_button.setFrame(NSRect::new(
            NSPoint::new(20.0, 86.0),
            NSSize::new(340.0, 24.0),
        ));
        auto_send_button.setToolTip(Some(ns_string!(
            "有効にすると、現在停止中でも次のシステムのスリープ復帰時や入力機器の再接続時に送出を開始します。ミュート設定は維持します。有効にした直後やアプリ起動時には開始しません。"
        )));
        auto_send_button.setEnabled(false);
        view.addSubview(&auto_send_button);
        warning.setFrame(NSRect::new(
            NSPoint::new(20.0, 463.0),
            NSSize::new(340.0, 24.0),
        ));
        view.addSubview(&warning);
        let export = Export::new(main);
        view.addSubview(&export.button);
        view.addSubview(&export.label);
        Self {
            export,
            overview: Default::default(),
            overview_sent: Default::default(),
            overview_button,
            permission: Default::default(),
            observed_permission: Default::default(),
            permission_button,
            send_button,
            mute_button,
            auto_send_button,
            meters,
            routing,
            window,
            devices,
            format,
            status,
            warning,
            settings_error,
            device_items: Default::default(),
            displayed_uid: Default::default(),
            pending_attempt: Default::default(),
            action_error: Default::default(),
            menu_open: Default::default(),
        }
    }
    pub(super) fn update(&self, snapshot: &Snapshot) {
        self.export.poll();
        // Without this, the first look at a window that was covered would show missing levels.
        if snapshot.watched {
            self.meters
                .update(&snapshot.config, snapshot.audio.as_ref());
        }
        if self
            .pending_attempt
            .get()
            .is_some_and(|attempt| snapshot.configuration_attempt > attempt)
        {
            self.pending_attempt.set(None);
        }
        enable(
            &self.devices,
            self.settings_error.is_none()
                && self.pending_attempt.get().is_none()
                && !snapshot.finished,
        );
        let items: Vec<_> = snapshot
            .devices
            .iter()
            .map(|device| (device.uid.clone(), device.name.clone()))
            .collect();
        let changed = *self.device_items.borrow() != items
            || *self.displayed_uid.borrow() != snapshot.config.device_uid;
        let selected = snapshot
            .devices
            .iter()
            .position(|device| device.uid == snapshot.config.device_uid);
        let permission = self.permission.watch().current();
        let pending = self.permission.pending();
        let permission_title = match permission {
            Permission::NotDetermined if pending => "許可待ち",
            Permission::NotDetermined => "マイクを許可",
            Permission::Authorized => "マイク許可済み",
            Permission::Denied => "マイク権限なし",
            Permission::Restricted => "マイク利用制限",
            Permission::Unavailable => "権限確認不可",
        };
        show_title(
            &self.permission_button,
            &NSString::from_str(permission_title),
        );
        enable(
            &self.permission_button,
            permission == Permission::NotDetermined && !pending && !snapshot.finished,
        );
        let valid = selected.is_some_and(|index| {
            snapshot
                .config
                .validate_available(snapshot.devices[index].channels)
                .is_ok()
        });
        let (title, action) = crate::status_menu::send_action(snapshot.wanted_send);
        show_title(&self.send_button, title);
        if self.send_button.action() != Some(action) {
            // SAFETY: both selectors are implemented by the retained application delegate.
            unsafe {
                self.send_button.setAction(Some(action));
            }
        }
        enable(
            &self.send_button,
            !snapshot.finished
                && (snapshot.wanted_send
                    || (valid && permission.allowed() && self.devices.isEnabled())),
        );
        let mute_title = if snapshot.config.muted {
            ns_string!("ミュート解除")
        } else {
            ns_string!("ミュート")
        };
        show_title(&self.mute_button, mute_title);
        // Stays enabled during a save, because a mute must not wait for one.
        enable(
            &self.mute_button,
            self.settings_error.is_none()
                && !snapshot.finished
                && !snapshot.config.device_uid.is_empty(),
        );
        // A click has changed the state already, so this also takes back a failed edit.
        let auto_send = isize::from(snapshot.config.auto_send_on_resume);
        if self.auto_send_button.state() != auto_send {
            self.auto_send_button.setState(auto_send);
        }
        enable(
            &self.auto_send_button,
            self.devices.isEnabled() && !snapshot.config.device_uid.is_empty(),
        );
        enable(
            &self.overview_button,
            selected.is_some() && !snapshot.finished,
        );
        self.routing.update(
            &snapshot.config,
            selected.map_or(0, |index| snapshot.devices[index].channels),
            self.devices.isEnabled(),
            self.menu_open.get(),
        );
        let placeholder = if snapshot.config.device_uid.is_empty() {
            "入力機器を選択してください"
        } else {
            "保存した入力機器（未接続）"
        };
        if !self.menu_open.get() && (changed || self.devices.numberOfItems() == 0) {
            self.devices.removeAllItems();
            self.devices
                .addItemWithTitle(&NSString::from_str(placeholder));
            let menu = self.devices.menu().expect("device menu");
            for device in snapshot.devices.iter() {
                let duplicate = snapshot
                    .devices
                    .iter()
                    .filter(|other| other.name == device.name)
                    .count()
                    > 1;
                let title = if duplicate {
                    format!("{} ({})", device.name, device.uid)
                } else {
                    device.name.clone()
                };
                // SAFETY: no action selector or key equivalent. The menu item retains
                // its immutable UID for the lifetime of the displayed selection.
                unsafe {
                    let item = menu.addItemWithTitle_action_keyEquivalent(
                        &NSString::from_str(&title),
                        None,
                        ns_string!(""),
                    );
                    item.setRepresentedObject(Some(&NSString::from_str(&device.uid)));
                }
            }
            self.devices
                .selectItemAtIndex(selected.map_or(0, |index| index as isize + 1));
            *self.device_items.borrow_mut() = items;
            *self.displayed_uid.borrow_mut() = snapshot.config.device_uid.clone();
        }
        let format = selected
            .map(|index| &snapshot.devices[index])
            .map(|device| {
                let bits = device
                    .physical_inputs
                    .iter()
                    .map(|format| {
                        format!(
                            "{}bit{}",
                            format.bits,
                            if format.float { " float" } else { "" }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(" / ");
                format!(
                    "{} kHz · {} · {}入力",
                    device.rate / 1000.0,
                    if bits.is_empty() {
                        "形式を取得できません"
                    } else {
                        &bits
                    },
                    device.channels
                )
            })
            .unwrap_or_else(|| "—".into());
        show_text(&self.format, &format);
        let terminal_error = if snapshot.finished {
            snapshot
                .error
                .as_deref()
                .or(snapshot.command_error.as_deref())
        } else {
            None
        };
        let action_error = self.action_error.borrow();
        let status = if let Some(error) = terminal_error
            .or(action_error.as_deref())
            .or(self.settings_error.as_deref())
        {
            error
        } else if self.pending_attempt.get().is_some() {
            "設定を保存しています"
        } else if let Some(error) = snapshot.command_error.as_deref() {
            error
        } else if let Some(error) = snapshot.error.as_deref() {
            error
        } else if snapshot.config.device_uid.is_empty() {
            "入力機器を選択してください"
        } else if selected.is_none() && snapshot.state != CaptureState::Sending {
            "選択した入力機器が接続されていません"
        } else {
            match snapshot.state {
                CaptureState::Idle if !permission.allowed() => "マイク権限を確認してください",
                CaptureState::Blocked if !permission.allowed() => match permission {
                    Permission::NotDetermined => "入力確認にはマイクの許可が必要です",
                    Permission::Denied => "システム設定でマイクの許可を確認してください",
                    Permission::Restricted => "マイクの利用が制限されています",
                    _ => "マイク権限を確認できません",
                },
                state => crate::status_menu::state_text(state),
            }
        };
        show_text(&self.status, status);
        let warning = warning_text(
            snapshot.device_error.is_some(),
            snapshot.diagnostics.as_ref(),
        );
        show_text(&self.warning, warning);
    }
    /// `delegate` hears when the window is covered or shown again.
    pub(super) fn show_overview(&self, delegate: &ProtocolObject<dyn NSWindowDelegate>) {
        let main = MainThreadMarker::new().expect("overview on main thread");
        // AppKit can call the delegate from here, and the delegate reads this cell.
        let window = self
            .overview
            .borrow_mut()
            .get_or_insert_with(|| {
                let overview = Overview::new(main);
                overview.window.setDelegate(Some(delegate));
                overview
            })
            .window
            .clone();
        window.center();
        window.makeKeyAndOrderFront(None);
    }
    /// Whether the user can see the levels in one of the windows.
    #[must_use]
    pub(super) fn seen(&self) -> bool {
        let overview = self.overview.borrow();
        on_screen(&self.window)
            || overview
                .as_ref()
                .is_some_and(|overview| on_screen(&overview.window))
    }
    pub(super) fn sync_overview(&self, worker: &Worker, snapshot: &Snapshot) {
        let overview = self.overview.borrow();
        let visible = overview
            .as_ref()
            .is_some_and(|overview| on_screen(&overview.window));
        if !snapshot.finished
            && visible != self.overview_sent.get()
            && worker.send(Command::Overview(visible)).is_ok()
        {
            self.overview_sent.set(visible);
        }
        if let Some(overview) = overview.as_ref().filter(|_| visible && snapshot.watched) {
            overview.update(
                MainThreadMarker::new().expect("overview refresh on main thread"),
                snapshot,
            );
        }
    }
    pub(super) fn sync_permission(&self, worker: &Worker) {
        let current = self.permission.watch().current();
        if self.observed_permission.get() != Some(current)
            && worker
                .send(Command::PermissionChanged(current.allowed()))
                .is_ok()
        {
            self.observed_permission.set(Some(current));
        }
    }
    pub(super) fn set_send(&self, worker: &Worker, command: Command) {
        *self.action_error.borrow_mut() = worker.send(command).err();
    }
    pub(super) fn toggle_mute(&self, worker: &Worker) {
        if self.settings_error.is_some() {
            return;
        }
        worker.set_muted(!worker.snapshot().config.muted);
        self.update(&worker.snapshot());
    }
    pub(super) fn toggle_auto_send(&self, worker: &Worker) {
        let snapshot = worker.snapshot();
        if !self.auto_send_button.isEnabled() {
            self.update(&snapshot);
            return;
        }
        let mut config = snapshot.config.clone();
        config.auto_send_on_resume = !config.auto_send_on_resume;
        self.submit_config(worker, &snapshot, config);
    }
    pub(super) fn select_device(&self, worker: &Worker) {
        if self.settings_error.is_some() || self.pending_attempt.get().is_some() {
            return;
        }
        let snapshot = worker.snapshot();
        let committed_index = self
            .device_items
            .borrow()
            .iter()
            .position(|item| item.0 == snapshot.config.device_uid)
            .map_or(0, |index| index as isize + 1);
        let uid = self
            .devices
            .selectedItem()
            .and_then(|item| item.representedObject())
            .and_then(|object| object.downcast_ref::<NSString>().map(|uid| uid.to_string()));
        // Map the displayed UID, never a fresh enumeration index. Hot-plugging
        // while the menu is open cannot silently select another device.
        let Some(uid) = uid else {
            self.devices.selectItemAtIndex(committed_index);
            self.update(&snapshot);
            return;
        };
        if uid == snapshot.config.device_uid {
            return;
        }
        let mut config = snapshot.config.clone();
        config.device_uid = uid;
        // Restore the committed selection until Configure has completed.
        self.devices.selectItemAtIndex(committed_index);
        self.submit_config(worker, &snapshot, config);
    }
    pub(super) fn select_routing(&self, sender: &NSPopUpButton, worker: &Worker) {
        if self.settings_error.is_some() || self.pending_attempt.get().is_some() {
            return;
        }
        let snapshot = worker.snapshot();
        let config = self.routing.selected_config(sender, &snapshot.config);
        self.routing.restore(&snapshot.config);
        if let Some(config) = config.filter(|config| config != &snapshot.config) {
            self.submit_config(worker, &snapshot, config);
        } else {
            self.update(&snapshot);
        }
    }
    fn submit_config(&self, worker: &Worker, snapshot: &Snapshot, config: Config) {
        match worker.send(Command::Configure(config)) {
            Ok(()) => {
                self.pending_attempt
                    .set(Some(snapshot.configuration_attempt));
                *self.action_error.borrow_mut() = None;
            }
            Err(error) => *self.action_error.borrow_mut() = Some(error),
        }
        self.update(snapshot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_source_beyond_the_correction_shows_before_a_failed_inventory() {
        let mut audio = AudioDiagnostics::default();
        assert_eq!(warning_text(false, None), "");
        assert_eq!(warning_text(false, Some(&audio)), "");
        let inventory = warning_text(true, Some(&audio));
        audio.source_beyond_correction = true;
        let clock = warning_text(true, Some(&audio));
        assert!(inventory.contains("一覧") && clock.contains("時計"));
        assert_eq!(warning_text(false, Some(&audio)), clock);
    }
}
