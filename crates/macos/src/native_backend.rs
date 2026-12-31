//! Native control backend for the selected deployment virtual microphone.
use crate::capture::CaptureStats;
use crate::devices;
use crate::output::OutputStats;
use crate::permission::PermissionWatch;
use crate::rate_follow::RateFollow;
use crate::rate_follow::Status;
use crate::session::TestSession;
use crate::session_monitor::LiveHal;
use crate::session_monitor::SessionDevices;
use crate::session_monitor::SessionMonitor;
use crate::session_monitor::Turn;
use channelbridge_audio::drift::{FOLLOWED_SPEEDS, PPM};
use channelbridge_audio::routing::{Mode, Selection};
use channelbridge_core::Config;
use channelbridge_core::controller::Backend;
use channelbridge_core::storage;
use channelbridge_hal_abi as hal_abi;
use channelbridge_hal_abi::StreamFormat;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioGetHostClockFrequency() -> f64;
    fn AudioGetCurrentHostTime() -> u64;
}
pub struct NativeBackend {
    startup_failed: bool,
    retained_io_contexts: u64,
    settings: PathBuf,
    output_gate: channelbridge_core::worker::OutputGate,
    ticks_per_second: u64,
    monitor: SessionMonitor<LiveHal>,
    /// The virtual device in the last inventory, or why there was none.
    target: Result<hal_abi::ObjectId, String>,
}
impl NativeBackend {
    pub fn try_new(settings: PathBuf, permission: Arc<PermissionWatch>) -> Result<Self, String> {
        // SAFETY: AudioGetHostClockFrequency has no pointer or initialization preconditions.
        let frequency = unsafe { AudioGetHostClockFrequency() };
        if !frequency.is_finite()
            || frequency <= 0.0
            || frequency.fract() != 0.0
            || frequency >= u64::MAX as f64
        {
            return Err("unsupported host clock frequency".into());
        }
        Ok(Self {
            startup_failed: false,
            retained_io_contexts: 0,
            settings,
            output_gate: Default::default(),
            ticks_per_second: frequency as u64,
            monitor: SessionMonitor::new(LiveHal, permission, frequency as u64),
            target: Err("no inventory yet".into()),
        })
    }
}
/// UI entry point. The native backend is constructed inside the control thread.
pub fn spawn_worker(
    settings: PathBuf,
    config: Config,
    permission: Arc<PermissionWatch>,
) -> std::io::Result<channelbridge_core::worker::Worker> {
    channelbridge_core::worker::Worker::spawn(config, move || {
        NativeBackend::try_new(settings, permission)
    })
}

/// What the window shows and the report has.
#[must_use]
pub fn audio_diagnostics(
    capture: &CaptureStats,
    output: &OutputStats,
) -> channelbridge_core::view::AudioDiagnostics {
    let ppm = |speed: f64| (speed - 1.0) * PPM;
    channelbridge_core::view::AudioDiagnostics {
        capture_callbacks: capture.callbacks,
        capture_rejected: capture.rejected,
        capture_written_frames: capture.written,
        capture_overflow_frames: capture.overflow,
        capture_invalid_clock: capture.invalid_clock,
        capture_discontinuities: capture.discontinuities,
        capture_unavailable_channel: capture.unavailable_channel,
        capture_clock_generation: capture.clock_generation,
        observed_source_speed_ppm: capture.source_speed.map(ppm),
        source_speed_range_ppm: capture.source_speed_range.map(|range| range.map(ppm)),
        source_beyond_correction: capture
            .source_speed
            .is_some_and(|speed| !FOLLOWED_SPEEDS.contains(&speed)),
        capture_failed: capture.failed,
        output_callbacks: output.callbacks,
        output_rejected: output.rejected,
        output_missing_frames: output.missing,
        output_priming_callbacks: output.priming_callbacks,
        output_dropped_lookahead_frames: output.dropped_lookahead,
        output_rendered_frames: output.rendered_frames,
        output_copied_frames: output.copied_frames,
        fifo_current_frames: output.fifo_current,
        fifo_min_frames: output.fifo_min,
        fifo_max_frames: output.fifo_max,
        buffered_input_target_frames: output.buffered_target,
        correction_ppm: output.correction_ppm,
        virtual_clock_deviation_ppm: output.clock_deviation_ppm,
        output_peak_dbfs: output
            .peak
            .map(|peak| peak.map(channelbridge_core::view::dbfs)),
        output_failed: output.failed,
    }
}

fn project_inventory(
    entries: Result<Vec<Result<devices::Device, devices::Error>>, devices::Error>,
    mut read_streams: impl FnMut(
        channelbridge_hal_abi::ObjectId,
    ) -> Result<Vec<devices::Stream>, devices::Error>,
) -> Result<channelbridge_core::view::DeviceInventory, String> {
    use channelbridge_core::view::{DeviceChoice, InputFormat};

    let entries = entries.map_err(|error| error.to_string())?;
    let mut seen = std::collections::HashSet::new();
    let mut repeated = std::collections::HashSet::new();
    for device in entries.iter().flatten() {
        if !seen.insert(device.uid.as_str()) {
            repeated.insert(device.uid.clone());
        }
    }
    let mut ambiguous_inputs = std::collections::HashSet::new();
    let mut choices = Vec::new();
    let mut failed_entries = 0usize;
    let mut first_error = None;
    for entry in entries {
        let device = match entry {
            Ok(device) => device,
            Err(error) => {
                failed_entries += 1;
                first_error.get_or_insert_with(|| error.to_string());
                continue;
            }
        };
        if device.input_channels == 0
            || [
                channelbridge_contract::TEST_DEVICE_UID,
                channelbridge_contract::PRODUCTION_DEVICE_UID,
            ]
            .contains(&device.uid.as_str())
        {
            continue;
        }
        if repeated.contains(&device.uid) {
            ambiguous_inputs.insert(device.uid);
            continue;
        }
        let (physical_inputs, format_error) = match read_streams(device.id) {
            Ok(streams) => (
                streams
                    .into_iter()
                    .map(|stream| {
                        let format = stream.physical_format;
                        InputFormat {
                            channels: format.channels_per_frame,
                            rate: format.sample_rate,
                            bits: format.bits_per_channel,
                            float: format.format_flags & 1 != 0,
                        }
                    })
                    .collect(),
                None,
            ),
            Err(error) => (Vec::new(), Some(error.to_string())),
        };
        choices.push(DeviceChoice {
            uid: device.uid,
            name: device.name,
            channels: device.input_channels,
            rate: device.rate,
            physical_inputs,
            format_error,
        });
    }
    Ok(channelbridge_core::view::DeviceInventory {
        choices,
        ambiguous_inputs,
        completeness: match first_error {
            Some(error) => channelbridge_core::view::InventoryCompleteness::Partial {
                warning: format!("{failed_entries} device entries could not be read: {error}"),
            },
            None => channelbridge_core::view::InventoryCompleteness::Complete,
        },
    })
}

fn selection(config: &Config) -> Result<Selection, String> {
    let mode = match config.mode {
        channelbridge_core::Mode::Mono => Mode::Mono,
        channelbridge_core::Mode::Stereo => Mode::Stereo,
        channelbridge_core::Mode::Mix => Mode::Mix,
    };
    Selection::new(config.left, config.right, mode).ok_or("invalid input selection".into())
}
#[must_use]
fn same_format(a: &StreamFormat, b: &StreamFormat) -> bool {
    a.sample_rate == b.sample_rate
        && a.format_id == b.format_id
        && a.format_flags == b.format_flags
        && a.bytes_per_packet == b.bytes_per_packet
        && a.frames_per_packet == b.frames_per_packet
        && a.bytes_per_frame == b.bytes_per_frame
        && a.channels_per_frame == b.channels_per_frame
        && a.bits_per_channel == b.bits_per_channel
}
#[must_use]
fn same_streams(current: &[devices::Stream], opened: &[devices::Stream]) -> bool {
    current.len() == opened.len()
        && current.iter().zip(opened).all(|(a, b)| {
            a.id == b.id
                && same_format(&a.virtual_format, &b.virtual_format)
                && same_format(&a.physical_format, &b.physical_format)
        })
}
/// What a look at the devices proves about an open session.
#[must_use]
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Unchanged,
    /// The reason is shown to the user.
    Changed(String),
    /// A read failed, and what could be read is unchanged.
    Unreadable,
}
/// What the open session was built on.
struct Opened<'session> {
    source: hal_abi::ObjectId,
    target: hal_abi::ObjectId,
    rate: f64,
    source_streams: &'session [devices::Stream],
    virtual_streams: &'session [devices::Stream],
}
impl Opened<'_> {
    fn compare(
        &self,
        list: Result<Vec<Result<devices::Device, devices::Error>>, devices::Error>,
        config: &Config,
        mut streams: impl FnMut(hal_abi::ObjectId, u32) -> Result<Vec<devices::Stream>, devices::Error>,
    ) -> Verdict {
        let Ok(list) = list else {
            return Verdict::Unreadable;
        };
        let changed = || Verdict::Changed("device or format changed".into());
        let mut verdict = Verdict::Unchanged;
        let source = devices::find(&list, &config.device_uid);
        let target = devices::find(&list, channelbridge_contract::DEPLOYMENT.device_uid);
        for (found, id) in [(source, self.source), (target, self.target)] {
            match found {
                Ok(device) if device.id == id && device.rate == self.rate => {}
                Ok(_) => return changed(),
                Err(devices::Missing::Unreadable(_)) => verdict = Verdict::Unreadable,
                Err(missing @ (devices::Missing::Absent | devices::Missing::Ambiguous)) => {
                    return Verdict::Changed(missing.to_string());
                }
            }
        }
        let channels = source.map_or(Ok(()), |source| {
            config.validate_available(source.input_channels)
        });
        if let Err(error) = channels {
            return Verdict::Changed(error.to_string());
        }
        let (input, output) = (hal_abi::fourcc(b"inpt"), hal_abi::fourcc(b"outp"));
        let source_streams = streams(self.source, input);
        let virtual_streams = streams(self.target, input).and_then(|mut both| {
            both.extend(streams(self.target, output)?);
            Ok(both)
        });
        for (current, opened) in [
            (source_streams, self.source_streams),
            (virtual_streams, self.virtual_streams),
        ] {
            match current {
                Ok(current) if same_streams(&current, opened) => {}
                Ok(_) => return changed(),
                Err(_) => verdict = Verdict::Unreadable,
            }
        }
        verdict
    }
}
fn compatible_driver() -> Result<(), String> {
    let counters = crate::diagnostics::read_target_driver()
        .map_err(|error| format!("仮想マイクの互換性を確認できません: {error}"))?;
    initialized_driver(counters)
}
fn initialized_driver(counters: channelbridge_contract::DriverCounters) -> Result<(), String> {
    // Decoding already rejects unsupported protocol/size/reserved fields.
    // Generation zero is the driver's uninitialized diagnostic fallback.
    if counters.generation == 0 {
        Err("仮想マイクの初期化が完了していません".into())
    } else {
        Ok(())
    }
}
impl Backend for NativeBackend {
    fn set_output_gate(&mut self, gate: channelbridge_core::worker::OutputGate) {
        self.output_gate = gate;
    }
    type Pending = RateFollow;
    type Session = TestSession;
    fn requested_rate(&self, pending: &RateFollow) -> Option<u32> {
        Some(pending.desired_rate())
    }
    fn driver_diagnostics(&mut self) -> Option<channelbridge_core::view::DriverReading> {
        use channelbridge_core::view::DriverReading;
        let counters = self.target.clone().and_then(|target| {
            let counters = crate::diagnostics::read_driver(target);
            Ok((target, counters.map_err(|error| error.to_string())?))
        });
        Some(match counters {
            Ok((target, counters)) => {
                let identity = crate::diagnostics::read_driver_identity(target);
                let (version, identity_error) = match identity {
                    Ok(version) => (Some(version), None),
                    Err(error) => (None, Some(error.to_string())),
                };
                DriverReading::Available {
                    diagnostic_protocol: channelbridge_contract::PROTOCOL_VERSION,
                    loaded_driver_package_version: version,
                    identity_error,
                    generation: counters.generation,
                    written_frames: counters.written_frames,
                    missing_read_frames: counters.missing_read_frames,
                    rejected_write_frames: counters.rejected_write_frames,
                    invalid_timestamps: counters.invalid_timestamps,
                }
            }
            Err(error) => DriverReading::Unavailable { error },
        })
    }
    fn diagnostics(
        &self,
        session: &TestSession,
    ) -> Option<channelbridge_core::view::AudioDiagnostics> {
        let (capture, output) = session.stats();
        Some(audio_diagnostics(&capture, &output))
    }
    fn devices_changed(&mut self) -> bool {
        self.monitor.inventory_outdated()
    }
    fn devices(&mut self) -> Result<channelbridge_core::view::DeviceInventory, String> {
        use channelbridge_core::view::InventoryCompleteness;
        self.monitor.inventory_begins();
        let list = devices::list();
        self.target = match &list {
            Ok(list) => devices::find(list, channelbridge_contract::DEPLOYMENT.device_uid)
                .map(|device| device.id)
                .map_err(|missing| missing.to_string()),
            Err(error) => Err(error.to_string()),
        };
        let inventory =
            project_inventory(list, |id| devices::streams(id, hal_abi::fourcc(b"inpt")))?;
        if inventory.completeness == InventoryCompleteness::Complete {
            self.monitor.inventory_complete();
        }
        Ok(inventory)
    }

    fn audio_view(
        &self,
        session: &TestSession,
        config: &Config,
        overview: bool,
    ) -> Option<channelbridge_core::view::AudioView> {
        use channelbridge_core::view;
        use channelbridge_core::view::AudioView;
        use channelbridge_core::view::InputFormat;
        use channelbridge_core::view::InputLevel;
        let selected = selection(config).ok()?;
        let channels = session
            .source_streams
            .iter()
            .map(|stream| stream.virtual_format.channels_per_frame as usize)
            .sum::<usize>();
        let indices = if overview {
            (0..channels).collect::<Vec<_>>()
        } else if selected.left() == selected.right() {
            vec![selected.left()]
        } else {
            vec![selected.left(), selected.right()]
        };
        // SAFETY: AudioGetCurrentHostTime has no pointer or initialization preconditions.
        let now = unsafe { AudioGetCurrentHostTime() };
        let levels = indices
            .into_iter()
            .filter(|channel| *channel < channels)
            .map(|channel| {
                let level = session.meters.level(channel, now);
                InputLevel {
                    channel: channel as u32 + 1,
                    fresh: level.fresh,
                    current_dbfs: view::dbfs(level.current),
                    held_dbfs: view::dbfs(level.held_peak),
                }
            })
            .collect();
        let physical_inputs = session
            .source_streams
            .iter()
            .map(|stream| {
                let format = stream.physical_format;
                InputFormat {
                    channels: format.channels_per_frame,
                    rate: format.sample_rate,
                    bits: format.bits_per_channel,
                    float: format.format_flags & 1 != 0,
                }
            })
            .collect();
        Some(AudioView {
            physical_inputs,
            virtual_rate: session.rate,
            virtual_bits: 32,
            levels,
        })
    }
    fn save(&mut self, config: &Config) -> Result<(), String> {
        selection(config)?;
        storage::save(&self.settings, config).map_err(|error| error.to_string())
    }
    fn negotiate(&mut self, config: &Config) -> Result<RateFollow, String> {
        if !crate::permission::status().allowed() {
            return Err("microphone permission is not authorized".into());
        }
        selection(config)?;
        compatible_driver()?;
        let desired =
            RateFollow::source_rate(&config.device_uid).map_err(|error| error.to_string())?;
        RateFollow::request_target(desired)
            .map_err(|error| format!("仮想マイクの{desired} Hzへの交渉に失敗しました: {error}"))
    }
    fn ready(&mut self, pending: &RateFollow) -> Result<bool, String> {
        pending
            .poll()
            .map(|status| status == Status::Ready)
            .map_err(|error| error.to_string())
    }
    fn open(&mut self, config: &Config) -> Result<TestSession, String> {
        self.startup_failed = false;
        if !crate::permission::status().allowed() {
            return Err("microphone permission is not authorized".into());
        }
        // Check again after negotiation, before registering either IOProc.
        compatible_driver()?;
        let session = match TestSession::preview(
            &config.device_uid,
            selection(config)?,
            self.ticks_per_second,
            self.output_gate.clone(),
        ) {
            Ok(session) => session,
            Err(error) => {
                self.startup_failed = error
                    .downcast_ref::<crate::session::StartupError>()
                    .is_some_and(|error| error.requires_stop)
                    || error
                        .downcast_ref::<crate::io::IoError>()
                        .is_some_and(|error| error.context_retained);
                self.retained_io_contexts += error
                    .downcast_ref::<crate::session::StartupError>()
                    .map_or_else(
                        || {
                            error
                                .downcast_ref::<crate::io::IoError>()
                                .map_or(0, |error| u64::from(error.context_retained))
                        },
                        |error| error.retained_io_contexts,
                    );
                return Err(error.to_string());
            }
        };
        let source_streams = session
            .source_streams
            .iter()
            .map(|stream| stream.id)
            .collect::<Vec<_>>();
        self.monitor.opened(
            &SessionDevices {
                source: session.source_id,
                target: session.target_id,
                source_streams: &source_streams,
                steerable: session.steers_clock,
            },
            Instant::now(),
        );
        Ok(session)
    }
    fn healthy(&mut self, session: &TestSession, config: &Config) -> Result<bool, String> {
        let (capture, output) = session.stats();
        let turn = Turn {
            capture,
            output,
            wanted_offset_ppb: session.wanted_offset_ppb(),
            sending: session.routing.load().sending,
            now: Instant::now(),
            // SAFETY: AudioGetCurrentHostTime has no pointer or initialization preconditions.
            now_tick: unsafe { AudioGetCurrentHostTime() },
        };
        let compare = || {
            let opened = Opened {
                source: session.source_id,
                target: session.target_id,
                rate: f64::from(session.rate),
                source_streams: &session.source_streams,
                virtual_streams: &session.virtual_streams,
            };
            match opened.compare(devices::list(), config, devices::streams) {
                Verdict::Changed(reason) => Err(reason),
                Verdict::Unchanged => Ok(true),
                Verdict::Unreadable => Ok(false),
            }
        };
        self.monitor.turn(&turn, compare).map(|()| true)
    }
    fn route(
        &mut self,
        session: &TestSession,
        config: &Config,
        sending: bool,
        overview: bool,
    ) -> Result<(), String> {
        let channels = session
            .source_streams
            .iter()
            .map(|stream| stream.virtual_format.channels_per_frame)
            .sum();
        config
            .validate_available(channels)
            .map_err(|error| error.to_string())?;
        session
            .routing
            .configure(selection(config)?, sending, overview)
            .ok_or("routing generation changed concurrently")?;
        self.monitor
            .routed(sending, session.stats().1.rendered_frames, Instant::now());
        Ok(())
    }
    fn open_failure_requires_stop(&self) -> bool {
        self.startup_failed
    }
    fn retained_io_contexts(&self) -> u64 {
        self.retained_io_contexts
    }
    fn close(&mut self, session: TestSession) -> Result<(), String> {
        self.monitor.closed();
        match session.close() {
            Ok(()) => Ok(()),
            Err(error) => {
                self.retained_io_contexts += error.retained_io_contexts();
                if error.requires_stop() {
                    Err(error.to_string())
                } else {
                    Ok(())
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn input(uid: &str) -> devices::Device {
        devices::Device {
            id: 42,
            uid: uid.into(),
            name: uid.into(),
            rate: 48000.0,
            input_channels: 2,
            output_channels: 0,
        }
    }
    #[test]
    fn live_route_requires_unambiguous_source_and_target_uids() {
        let target = channelbridge_contract::DEPLOYMENT.device_uid;
        let mut entries = vec![Ok(input("source")), Err(devices::Error::Hal(-1))];
        assert!(matches!(
            devices::route_devices(&entries, "source"),
            Err(devices::Missing::Unreadable(_))
        ));
        assert!(matches!(
            devices::route_devices(&entries[..1], "source"),
            Err(devices::Missing::Absent)
        ));
        entries.push(Ok(devices::Device {
            id: 56,
            ..input(target)
        }));
        assert!(devices::route_devices(&entries, "source").is_ok());
        for uid in ["source", target] {
            let mut alias = input(uid);
            alias.id = 71;
            entries.push(Ok(alias));
            assert!(matches!(
                devices::route_devices(&entries, "source"),
                Err(devices::Missing::Ambiguous)
            ));
            entries.pop();
        }
    }

    #[test]
    fn only_a_proven_device_change_ends_a_session() {
        let target = channelbridge_contract::DEPLOYMENT.device_uid;
        let config = Config {
            device_uid: "source".into(),
            ..Config::default()
        };
        let stream = |id| devices::Stream {
            id,
            virtual_format: StreamFormat::default(),
            physical_format: StreamFormat::default(),
        };
        let device = |id, uid| devices::Device { id, ..input(uid) };
        let opened = Opened {
            source: 1,
            target: 2,
            rate: input("source").rate,
            source_streams: &[stream(10)],
            virtual_streams: &[stream(20), stream(20)],
        };
        let read = |id, _| Ok(vec![stream(id * 10)]);
        let unreadable = devices::Error::Hal(-1);
        let verdict = |list| opened.compare(Ok(list), &config, read);
        let both = || Ok(vec![Ok(device(1, "source")), Ok(device(2, target))]);
        let changed = |reason: &str| Verdict::Changed(reason.into());

        assert_eq!(
            verdict(vec![
                Ok(device(1, "source")),
                Ok(device(2, target)),
                Err(unreadable)
            ]),
            Verdict::Unchanged
        );
        assert_eq!(
            verdict(vec![Err(unreadable), Ok(device(2, target))]),
            Verdict::Unreadable
        );
        assert_eq!(
            opened.compare(Err(unreadable), &config, read),
            Verdict::Unreadable
        );
        assert_eq!(
            opened.compare(both(), &config, |_, _| Err(unreadable)),
            Verdict::Unreadable
        );

        assert!(matches!(
            verdict(vec![Ok(device(2, target))]),
            Verdict::Changed(_)
        ));
        assert_eq!(
            verdict(vec![Ok(device(3, "source")), Ok(device(2, target))]),
            changed("device or format changed")
        );
        assert_eq!(
            opened.compare(both(), &config, |id, _| Ok(vec![stream(id)])),
            changed("device or format changed")
        );
        assert_eq!(
            verdict(vec![
                Ok(device(1, "source")),
                Ok(device(2, target)),
                Ok(device(4, "source")),
            ]),
            changed("duplicate device UID")
        );
        let mut no_channels = device(1, "source");
        no_channels.input_channels = 0;
        assert!(matches!(
            verdict(vec![Ok(no_channels), Ok(device(2, target))]),
            Verdict::Changed(reason) if reason != "device or format changed"
        ));

        // A failed read of one device does not hide a proven change of the other.
        assert_eq!(
            verdict(vec![Err(unreadable), Ok(device(3, target))]),
            changed("device or format changed")
        );
        for failing in [1, 2] {
            assert_eq!(
                opened.compare(both(), &config, |id, _| if id == failing {
                    Err(unreadable)
                } else {
                    Ok(Vec::new())
                }),
                changed("device or format changed")
            );
        }
    }
    #[test]
    fn inventory_excludes_ambiguous_uids_before_reading_formats() {
        use channelbridge_core::view::InventoryCompleteness;
        let mut output = input("collision");
        output.id = 43;
        output.input_channels = 0;
        output.output_channels = 2;
        let mut unique = input("unique");
        unique.id = 44;
        unique.name = "collision".into();
        let mut queried = Vec::new();
        let inventory = project_inventory(
            Ok(vec![
                Ok(input("collision")),
                Ok(output),
                Ok(unique),
                Err(devices::Error::Hal(-1)),
            ]),
            |id| {
                queried.push(id);
                Ok(Vec::new())
            },
        )
        .expect("the device list was read and only individual entries failed");
        assert_eq!(queried, vec![44]);
        assert_eq!(inventory.choices.len(), 1);
        assert_eq!(inventory.choices[0].uid, "unique");
        assert!(matches!(
            inventory.completeness,
            InventoryCompleteness::Partial { .. }
        ));
        assert!(inventory.ambiguous_inputs.contains("collision"));
        let warning = inventory
            .warning()
            .expect("the unread entry and duplicate UID are reported");
        assert!(warning.contains("duplicate input device UIDs: 1"));
        assert!(warning.contains("CoreAudio status -1"));
        assert!(warning.len() < 200);
    }

    #[test]
    fn inventory_retains_inputs_before_and_after_entry_failures() {
        use channelbridge_core::view::InventoryCompleteness;
        for entries in [
            vec![Ok(input("input")), Err(devices::Error::Hal(-1))],
            vec![Err(devices::Error::Hal(-1)), Ok(input("input"))],
        ] {
            let inventory = super::project_inventory(Ok(entries), |_| Ok(Vec::new())).expect(
                "a successful device list preserves per-entry failures as partial inventory",
            );
            assert_eq!(inventory.choices.len(), 1);
            assert_eq!(inventory.choices[0].uid, "input");
            assert!(matches!(
                inventory.completeness,
                InventoryCompleteness::Partial { .. }
            ));
        }
    }
    #[test]
    fn inventory_all_entry_failures_have_one_bounded_warning() {
        use channelbridge_core::view::InventoryCompleteness;
        let inventory = super::project_inventory(
            Ok((0..100).map(|_| Err(devices::Error::Hal(-7))).collect()),
            |_| panic!("failed entries have no stream query"),
        )
        .expect("a successful device list preserves all entry failures as partial inventory");
        assert!(inventory.choices.is_empty());
        let InventoryCompleteness::Partial { warning } = inventory.completeness else {
            panic!("entry errors must mark inventory partial");
        };
        assert!(warning.contains("CoreAudio status -7"));
        assert!(warning.contains("100"));
        assert!(warning.len() < 200);
    }
    #[test]
    fn inventory_whole_list_failure_remains_an_error() {
        let error = super::project_inventory(Err(devices::Error::Hal(-8)), |_| {
            panic!("failed list has no stream query")
        })
        .expect_err("the injected whole-list HAL error prevents inventory projection");
        assert_eq!(error, "CoreAudio status -8");
    }
    #[test]
    fn inventory_stream_failure_keeps_definite_input_presence() {
        use channelbridge_core::view::InventoryCompleteness;
        let inventory = super::project_inventory(Ok(vec![Ok(input("input"))]), |_| {
            Err(devices::Error::Hal(-9))
        })
        .expect("a stream query error stays on the listed input rather than failing inventory");
        assert_eq!(inventory.completeness, InventoryCompleteness::Complete);
        assert_eq!(inventory.choices[0].uid, "input");
        assert!(inventory.choices[0].physical_inputs.is_empty());
        assert_eq!(
            inventory.choices[0].format_error.as_deref(),
            Some("CoreAudio status -9")
        );
    }
    #[test]
    fn driver_initialization_requires_a_nonzero_generation_not_audio_activity() {
        use channelbridge_contract::DriverCounters;
        let counters = DriverCounters {
            generation: 0,
            written_frames: 0,
            missing_read_frames: 0,
            rejected_write_frames: 0,
            invalid_timestamps: 0,
        };
        assert!(super::initialized_driver(counters).is_err());
        // A newly initialized device with no writer is compatible. Silence
        // and cumulative missing reads must not prevent recovery or startup.
        assert!(
            super::initialized_driver(DriverCounters {
                generation: 1,
                missing_read_frames: u64::MAX,
                ..counters
            })
            .is_ok()
        );
    }
    #[test]
    fn native_policy_keeps_saved_mono_right_and_detects_same_rate_format_changes() {
        let config = Config {
            device_uid: "source".into(),
            left: 2,
            right: 16,
            ..Config::default()
        };
        let selected = super::selection(&config).expect(
            "saved mono selection uses its valid left channel and ignores its stale right channel",
        );
        assert_eq!((selected.left(), selected.right()), (1, 1));
        assert_eq!(config.right, 16);
        let original = StreamFormat {
            sample_rate: 48000.0,
            channels_per_frame: 10,
            bits_per_channel: 24,
            ..Default::default()
        };
        let changed = StreamFormat {
            channels_per_frame: 2,
            ..original
        };
        assert!(!super::same_format(&original, &changed));
        let changed = StreamFormat {
            bits_per_channel: 32,
            ..original
        };
        assert!(!super::same_format(&original, &changed));
    }
}
