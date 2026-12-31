//! Read-only lamps of the chosen inputs. They do not depend on sending or mute.
use crate::controls::show_text;
use crate::lamps;
use crate::lamps::InputLamp;
use crate::lamps::LampImages;
use channelbridge_core::Config;
use channelbridge_core::Mode;
use channelbridge_core::lamp::Lamp;
use channelbridge_core::view::AudioView;
use channelbridge_core::view::InputLevel;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{NSTextField, NSView};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

pub struct InputMeters {
    images: LampImages,
    left: InputLamp,
    right: InputLamp,
    virtual_format: Retained<NSTextField>,
}
impl InputMeters {
    pub fn new(main: MainThreadMarker, view: &NSView) -> Self {
        let images = LampImages::new();
        // Each lamp stands below the menu that chooses its input.
        let left = InputLamp::new(main, view, NSPoint::new(20.0, 107.0));
        let right = InputLamp::new(main, view, NSPoint::new(200.0, 107.0));
        lamps::add_legend(main, view, &images, NSPoint::new(20.0, 82.0));
        let virtual_format = NSTextField::labelWithString(&NSString::from_str("—"), main);
        virtual_format.setFrame(NSRect::new(
            NSPoint::new(20.0, 55.0),
            NSSize::new(340.0, 20.0),
        ));
        view.addSubview(&virtual_format);
        Self {
            images,
            left,
            right,
            virtual_format,
        }
    }
    pub fn update(&self, config: &Config, audio: Option<&AudioView>) {
        let show = |lamp: &InputLamp, channel| {
            lamp.show(&self.images, channel, Lamp::of_channel(audio, channel));
        };
        show(&self.left, config.left);
        let hidden = config.mode == Mode::Mono || config.left == config.right;
        self.right.set_hidden(hidden);
        if !hidden {
            show(&self.right, config.right);
        }
        let format = audio.map_or_else(
            || "仮想マイク: 未接続".into(),
            |audio| {
                format!(
                    "仮想マイク: {} kHz · {}bit float",
                    audio.virtual_rate as f64 / 1000.0,
                    audio.virtual_bits
                )
            },
        );
        show_text(&self.virtual_format, &format);
    }
    pub fn smoke(&self) {
        let config = Config {
            left: 9,
            right: 16,
            mode: Mode::Stereo,
            muted: true,
            ..Config::default()
        };
        let mut audio = AudioView {
            physical_inputs: vec![],
            virtual_rate: 48000,
            virtual_bits: 32,
            levels: vec![InputLevel {
                channel: 9,
                fresh: true,
                current_dbfs: Some(-12.0),
                held_dbfs: None,
            }],
        };
        for (held, lamp) in [
            (None, Lamp::Quiet),
            (Some(-20.0), Lamp::Voice),
            (Some(0.0), Lamp::Clipped),
        ] {
            audio.levels[0].held_dbfs = held;
            self.update(&config, Some(&audio));
            self.left.smoke(&self.images, 9, lamp);
            self.right.smoke(&self.images, 16, Lamp::NoData);
        }
        assert!(
            self.virtual_format
                .stringValue()
                .to_string()
                .contains("48 kHz · 32bit float")
        );
        audio.levels[0].fresh = false;
        self.update(
            &Config {
                mode: Mode::Mono,
                ..config
            },
            Some(&audio),
        );
        self.left.smoke(&self.images, 9, Lamp::NoData);
        assert!(self.right.is_hidden());
    }
}
