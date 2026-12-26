//! Lamps of all inputs in a bounded, scrollable grid, updated only while visible.
use crate::lamps;
use crate::lamps::InputLamp;
use crate::lamps::LampImages;
use channelbridge_core::lamp::Lamp;
use channelbridge_core::view::AudioView;
use channelbridge_core::view::InputLevel;
use channelbridge_core::worker::Snapshot;
use objc2::MainThreadMarker;
use objc2::MainThreadOnly;
use objc2::rc::Retained;
use objc2_app_kit::{NSBackingStoreType, NSScrollView, NSView, NSWindow, NSWindowStyleMask};
use objc2_foundation::{NSPoint, NSRect, NSSize, ns_string};
use std::cell::RefCell;

/// Interfaces have their inputs in groups of eight, so each group fills two rows.
const COLUMNS: usize = 4;
/// So low that the 64 inputs of a MADI cable fit into `VISIBLE_HEIGHT`.
const CELL: NSSize = NSSize::new(85.0, 23.0);
/// The part of the grid that shows without scrolling.
const VISIBLE_HEIGHT: f64 = 375.0;

pub struct Overview {
    pub window: Retained<NSWindow>,
    document: Retained<NSView>,
    images: LampImages,
    lamps: RefCell<Vec<InputLamp>>,
}
impl Overview {
    pub fn new(main: MainThreadMarker) -> Self {
        // SAFETY: main thread, valid native geometry and window style.
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(main),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(400.0, 440.0)),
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
        window.setTitle(ns_string!("入力レベル一覧"));
        let scroll = NSScrollView::initWithFrame(
            NSScrollView::alloc(main),
            NSRect::new(NSPoint::new(20.0, 45.0), NSSize::new(360.0, VISIBLE_HEIGHT)),
        );
        scroll.setHasVerticalScroller(true);
        let document = NSView::initWithFrame(
            NSView::alloc(main),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(340.0, VISIBLE_HEIGHT)),
        );
        scroll.setDocumentView(Some(&document));
        let content = window.contentView().expect("overview content");
        content.addSubview(&scroll);
        let images = LampImages::new();
        lamps::add_legend(main, &content, &images, NSPoint::new(20.0, 14.0));
        Self {
            window,
            document,
            images,
            lamps: Default::default(),
        }
    }
    pub fn update(&self, main: MainThreadMarker, snapshot: &Snapshot) {
        let count = snapshot
            .devices
            .iter()
            .find(|device| device.uid == snapshot.config.device_uid)
            .map_or(0, |device| device.channels.min(512) as usize);
        let mut lamps = self.lamps.borrow_mut();
        if lamps.len() != count {
            for lamp in lamps.drain(..) {
                lamp.remove();
            }
            let rows = count.div_ceil(COLUMNS);
            let height = (rows as f64 * CELL.height).max(VISIBLE_HEIGHT);
            self.document.setFrameSize(NSSize::new(340.0, height));
            for index in 0..count {
                let origin = NSPoint::new(
                    (index % COLUMNS) as f64 * CELL.width,
                    height - (index / COLUMNS + 1) as f64 * CELL.height,
                );
                lamps.push(InputLamp::new(main, &self.document, origin));
            }
            let first_row = NSPoint::new(0.0, height - CELL.height);
            self.document
                .scrollRectToVisible(NSRect::new(first_row, CELL));
        }
        for (lamp, channel) in lamps.iter().zip(1..) {
            let state = Lamp::of_channel(snapshot.audio.as_ref(), channel);
            lamp.show(&self.images, channel, state);
        }
    }
    pub fn smoke(&self, main: MainThreadMarker, snapshot: &Snapshot) {
        self.update(main, snapshot);
        assert!(!self.window.isVisible());
        assert!(self.lamps.borrow().len() <= 512);
        let mut missing = snapshot.clone();
        missing.config.device_uid = "missing-overview-source".into();
        self.update(main, &missing);
        assert!(self.lamps.borrow().is_empty());
        assert_eq!(self.document.subviews().len(), 0);
        let mut speaking = snapshot.clone();
        speaking.audio = Some(AudioView {
            physical_inputs: vec![],
            virtual_rate: 48000,
            virtual_bits: 32,
            levels: vec![InputLevel {
                channel: 1,
                fresh: true,
                current_dbfs: None,
                held_dbfs: Some(-20.0),
            }],
        });
        self.update(main, &speaking);
        for (lamp, channel) in self.lamps.borrow().iter().zip(1..) {
            let state = if channel == 1 {
                Lamp::Voice
            } else {
                Lamp::NoData
            };
            lamp.smoke(&self.images, channel, state);
        }
    }
}
