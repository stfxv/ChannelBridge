//! What the control thread does ten times a second while a session is open.
//!
//! Listing every device takes about a hundred property reads, and HAL answers each one from
//! another process. A turn reads only what changes when one of the session's own devices does,
//! and compares it with the last look that found the session intact. Any difference, and any
//! failed read, leads to the full comparison. So a change is noticed in the same turn as with a
//! full comparison each time, and no notification is needed for it.
use crate::capture::CaptureStats;
use crate::output::OutputStats;
use crate::permission::Permission;
use crate::permission::PermissionWatch;
use crate::stream_health::StreamHealth;
use crate::{devices, permission};
use channelbridge_audio::drift::OffsetRequests;
use channelbridge_contract::ClockOffset;
use channelbridge_hal_abi as hal_abi;
use channelbridge_hal_abi::ObjectId;
use std::sync::Arc;
use std::time::Instant;

const SYSTEM: ObjectId = 1;
const GLOBAL: u32 = hal_abi::fourcc(b"glob");
/// Turns at the start of a silence that all ask for the permission, because the system may still
/// give the old answer when it has already silenced the input.
const ASKING_TURNS: u32 = 10;

/// The calls that leave this process. The CPU budget and the tests replace them.
pub trait Hal {
    /// Reads a property as `AudioObjectGetPropertyData` does, and returns its size in bytes.
    fn read(
        &self,
        object: ObjectId,
        selector: u32,
        scope: u32,
        output: &mut [u64],
    ) -> Result<usize, devices::Error>;
    fn set_clock_offset(&self, device: ObjectId, offset: ClockOffset)
    -> Result<(), devices::Error>;
    fn permission(&self) -> Permission;
}

pub struct LiveHal;
impl Hal for LiveHal {
    fn read(
        &self,
        object: ObjectId,
        selector: u32,
        scope: u32,
        output: &mut [u64],
    ) -> Result<usize, devices::Error> {
        devices::read(object, selector, scope, output)
    }
    fn set_clock_offset(
        &self,
        device: ObjectId,
        offset: ClockOffset,
    ) -> Result<(), devices::Error> {
        devices::set_clock_offset(device, offset)
    }
    fn permission(&self) -> Permission {
        permission::status()
    }
}

/// The values of a few properties, compared as bytes.
#[derive(Default)]
struct Fingerprint {
    confirmed: Option<Vec<u8>>,
    latest: Vec<u8>,
}
impl Fingerprint {
    /// Enough for the IDs of 1024 devices.
    const WORDS: usize = 512;

    /// Reads the properties, and returns whether they are as `confirm` last saw them.
    #[must_use]
    fn unchanged(&mut self, hal: &impl Hal, properties: &[(ObjectId, u32, u32)]) -> bool {
        self.latest.clear();
        for &(object, selector, scope) in properties {
            let mut words = [0; Self::WORDS];
            let Ok(size) = hal.read(object, selector, scope, &mut words) else {
                self.confirmed = None;
                return false;
            };
            // The size separates this value from the next one.
            self.latest.extend(size.to_ne_bytes());
            let bytes = words.iter().flat_map(|word| word.to_ne_bytes());
            self.latest.extend(bytes.take(size));
        }
        self.confirmed.as_ref() == Some(&self.latest)
    }

    /// Accepts what the last call of `unchanged` read. A change since then shows in the next one.
    fn confirm(&mut self) {
        let accepted = self.confirmed.get_or_insert_default();
        accepted.clone_from(&self.latest);
    }
}

const DEVICE_LIST: [(ObjectId, u32, u32); 1] = [(SYSTEM, hal_abi::fourcc(b"dev#"), GLOBAL)];

/// The devices of an open session.
pub struct SessionDevices<'session> {
    pub source: ObjectId,
    pub target: ObjectId,
    pub source_streams: &'session [ObjectId],
    /// Whether the target's clock can be steered.
    pub steerable: bool,
}

struct Watched {
    target: ObjectId,
    properties: Vec<(ObjectId, u32, u32)>,
    fingerprint: Fingerprint,
    requests: Option<OffsetRequests>,
    silent_turns: u32,
}

/// What the callbacks have reported by the time of a turn.
pub struct Turn {
    pub capture: CaptureStats,
    pub output: OutputStats,
    pub wanted_offset_ppb: Option<i32>,
    pub sending: bool,
    pub now: Instant,
    /// `now` in host ticks.
    pub now_tick: u64,
}

pub struct SessionMonitor<H> {
    hal: H,
    permission: Arc<PermissionWatch>,
    ticks_per_second: u64,
    health: StreamHealth,
    watched: Option<Watched>,
    /// The device list of the last inventory that was taken since `watched` last changed.
    listed: Fingerprint,
}
impl<H: Hal> SessionMonitor<H> {
    #[must_use]
    pub fn new(hal: H, permission: Arc<PermissionWatch>, ticks_per_second: u64) -> Self {
        Self {
            hal,
            permission,
            ticks_per_second,
            health: StreamHealth::default(),
            watched: None,
            listed: Fingerprint::default(),
        }
    }

    pub fn opened(&mut self, devices: &SessionDevices<'_>, now: Instant) {
        let rate = |device| (device, hal_abi::fourcc(b"nsrt"), GLOBAL);
        let formats = devices.source_streams.iter().flat_map(|&stream| {
            [hal_abi::fourcc(b"sfmt"), hal_abi::fourcc(b"pft ")]
                .map(|selector| (stream, selector, GLOBAL))
        });
        let streams = (
            devices.source,
            hal_abi::fourcc(b"stm#"),
            hal_abi::fourcc(b"inpt"),
        );
        let properties = DEVICE_LIST
            .into_iter()
            // The virtual device's own formats follow from its rate.
            .chain([rate(devices.target), rate(devices.source), streams])
            .chain(formats)
            .collect();
        self.watched = Some(Watched {
            target: devices.target,
            properties,
            fingerprint: Fingerprint::default(),
            requests: devices.steerable.then(OffsetRequests::default),
            silent_turns: 0,
        });
        self.listed = Fingerprint::default();
        self.health.started(now);
    }

    pub fn closed(&mut self) {
        self.watched = None;
        self.health.reset();
    }

    /// Whether another inventory may differ from the last one. A device can also change its rate or
    /// its channels and keep its ID. For the selected input, this ends the session. So the list
    /// alone is enough only after an inventory that was taken while the present session was open.
    #[must_use]
    pub fn inventory_outdated(&mut self) -> bool {
        self.watched.is_none() || !self.listed.unchanged(&self.hal, &DEVICE_LIST)
    }

    /// Call this before an inventory, so that a device which arrives meanwhile leads to another.
    pub fn inventory_begins(&mut self) {
        let _ = self.listed.unchanged(&self.hal, &DEVICE_LIST);
    }

    /// Call this after an inventory that could read every device.
    pub fn inventory_complete(&mut self) {
        self.listed.confirm();
    }

    /// Restarts the grace period for buffering if sending just began.
    pub(crate) fn routed(&mut self, sending: bool, rendered_frames: u64, now: Instant) {
        self.health.routed(sending, rendered_frames, now);
    }

    /// Returns the reason if the session has to end. `compare` looks at all devices, and returns
    /// `Ok(false)` if it could not read them.
    pub fn turn(
        &mut self,
        turn: &Turn,
        compare: impl FnOnce() -> Result<bool, String>,
    ) -> Result<(), String> {
        let fell_silent = self.watched.as_mut().is_some_and(|watched| {
            watched.silent_turns = if turn.capture.silent {
                watched.silent_turns.saturating_add(1)
            } else {
                0
            };
            (1..=ASKING_TURNS).contains(&watched.silent_turns)
        });
        let permission = self
            .permission
            .check(turn.now, fell_silent, || self.hal.permission());
        if !permission.allowed() {
            return Err("microphone permission was revoked".into());
        }
        if let Some(watched) = &mut self.watched {
            let Watched {
                properties,
                fingerprint,
                ..
            } = watched;
            // An unreadable device does not end the session. The progress check below still ends
            // a dead stream.
            if !fingerprint.unchanged(&self.hal, properties) && compare()? {
                fingerprint.confirm();
            }
        }
        self.health
            .check(turn.capture, turn.output, turn.sending, turn.now)?;
        self.steer(turn);
        Ok(())
    }

    /// A request that fails is due again in the next turn. If none gets through, the output
    /// notices that the clock does not follow, and resamples.
    fn steer(&mut self, turn: &Turn) {
        let Some(watched) = &mut self.watched else {
            return;
        };
        let (Some(requests), Some(ppb)) = (&mut watched.requests, turn.wanted_offset_ppb) else {
            return;
        };
        if requests.due(ppb, turn.now_tick, self.ticks_per_second)
            && self
                .hal
                .set_clock_offset(watched.target, ClockOffset { ppb })
                .is_ok()
        {
            requests.sent(ppb, turn.now_tick);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::time::Duration;

    const SOURCE: ObjectId = 40;
    const TARGET: ObjectId = 50;
    const STREAM: ObjectId = 41;
    const TICKS_PER_SECOND: u64 = 1_000;

    /// Answers from a table, and counts the calls.
    struct Table {
        values: RefCell<HashMap<(ObjectId, u32), Vec<u8>>>,
        reads: Cell<usize>,
        permission: Cell<Permission>,
        offsets: RefCell<Vec<i32>>,
        takes_offsets: Cell<bool>,
    }
    impl Table {
        fn new() -> Self {
            let values = [
                ((SYSTEM, b"dev#"), vec![SOURCE as u8, TARGET as u8]),
                ((SOURCE, b"nsrt"), vec![48]),
                ((TARGET, b"nsrt"), vec![48]),
                ((SOURCE, b"stm#"), vec![STREAM as u8]),
                ((STREAM, b"sfmt"), vec![32]),
                ((STREAM, b"pft "), vec![24]),
            ];
            let values = values
                .map(|((object, selector), value)| ((object, hal_abi::fourcc(selector)), value));
            Self {
                values: RefCell::new(HashMap::from(values)),
                reads: Cell::new(0),
                permission: Cell::new(Permission::Authorized),
                offsets: RefCell::default(),
                takes_offsets: Cell::new(true),
            }
        }
    }
    impl Hal for &Table {
        fn read(
            &self,
            object: ObjectId,
            selector: u32,
            _: u32,
            output: &mut [u64],
        ) -> Result<usize, devices::Error> {
            self.reads.set(self.reads.get() + 1);
            let values = self.values.borrow();
            let value = values
                .get(&(object, selector))
                .ok_or(devices::Error::Hal(-1))?;
            let mut word = [0; 8];
            word[..value.len()].copy_from_slice(value);
            output[0] = u64::from_ne_bytes(word);
            Ok(value.len())
        }
        fn set_clock_offset(
            &self,
            device: ObjectId,
            offset: ClockOffset,
        ) -> Result<(), devices::Error> {
            assert_eq!(device, TARGET);
            if !self.takes_offsets.get() {
                return Err(devices::Error::Hal(-2));
            }
            self.offsets.borrow_mut().push(offset.ppb);
            Ok(())
        }
        fn permission(&self) -> Permission {
            self.permission.get()
        }
    }

    /// Ten turns make a second, and the stream never stalls.
    struct Session<'table> {
        monitor: SessionMonitor<&'table Table>,
        start: Instant,
        turns: u64,
        comparisons: usize,
        silent: bool,
        wanted_offset_ppb: Option<i32>,
    }
    impl<'table> Session<'table> {
        fn new(table: &'table Table) -> Self {
            let start = Instant::now();
            let mut monitor = SessionMonitor::new(table, Arc::default(), TICKS_PER_SECOND);
            let devices = SessionDevices {
                source: SOURCE,
                target: TARGET,
                source_streams: &[STREAM],
                steerable: true,
            };
            monitor.opened(&devices, start);
            Self {
                monitor,
                start,
                turns: 0,
                comparisons: 0,
                silent: false,
                wanted_offset_ppb: None,
            }
        }
        fn turn(&mut self, compared: Result<bool, String>) -> Result<(), String> {
            self.turns += 1;
            let turn = Turn {
                capture: CaptureStats {
                    accepted_frames: self.turns,
                    silent: self.silent,
                    ..CaptureStats::default()
                },
                output: OutputStats {
                    accepted_frames: self.turns,
                    rendered_frames: self.turns,
                    ..OutputStats::default()
                },
                wanted_offset_ppb: self.wanted_offset_ppb,
                sending: true,
                now: self.start + Duration::from_millis(100 * self.turns),
                now_tick: 100 * self.turns,
            };
            self.monitor.turn(&turn, || {
                self.comparisons += 1;
                compared
            })
        }
    }

    #[test]
    fn a_change_of_any_watched_value_is_compared_in_the_same_turn() {
        let table = Table::new();
        let mut session = Session::new(&table);
        for _ in 0..50 {
            session.turn(Ok(true)).expect("nothing changed");
        }
        assert_eq!(session.comparisons, 1, "only the first turn compares");
        assert_eq!(table.reads.get(), 50 * 6);

        let keys = table.values.borrow().keys().copied().collect::<Vec<_>>();
        for key in keys {
            let value = table.values.borrow()[&key].clone();
            for changed in [Some(vec![value[0] + 1]), None, Some(value)] {
                match changed {
                    Some(value) => table.values.borrow_mut().insert(key, value),
                    None => table.values.borrow_mut().remove(&key),
                };
                let before = session.comparisons;
                assert_eq!(session.turn(Err("changed".into())), Err("changed".into()));
                assert_eq!(session.comparisons, before + 1);
                // A comparison that could not read everything proves nothing.
                session.turn(Ok(false)).expect("no proven change");
                assert_eq!(session.comparisons, before + 2);
                // One that found the session intact settles the new values, if they are readable.
                session.turn(Ok(true)).expect("no change");
                session.turn(Ok(true)).expect("no change");
                let readable = table.values.borrow().contains_key(&key);
                assert_eq!(session.comparisons, before + 3 + usize::from(!readable));
            }
        }
    }

    #[test]
    fn only_an_inventory_of_the_present_session_saves_the_next_one() {
        let table = Table::new();
        let devices = SessionDevices {
            source: SOURCE,
            target: TARGET,
            source_streams: &[STREAM],
            steerable: true,
        };
        let mut monitor = SessionMonitor::new(&table, Arc::default(), TICKS_PER_SECOND);
        let take = |monitor: &mut SessionMonitor<&Table>| {
            monitor.inventory_begins();
            monitor.inventory_complete();
        };
        take(&mut monitor);
        assert!(monitor.inventory_outdated(), "an input can keep its ID");
        monitor.opened(&devices, Instant::now());
        assert!(monitor.inventory_outdated(), "it may have changed before");
        take(&mut monitor);
        assert!(!monitor.inventory_outdated());
        let list = (SYSTEM, hal_abi::fourcc(b"dev#"));
        table.values.borrow_mut().insert(list, vec![99]);
        assert!(monitor.inventory_outdated(), "another device");
        take(&mut monitor);
        assert!(!monitor.inventory_outdated());
        monitor.closed();
        assert!(monitor.inventory_outdated());
    }

    #[test]
    fn a_lost_permission_ends_the_session_at_once_if_it_silences_the_input() {
        // The system may give the old answer for some turns after the sound is gone.
        for late_turns in 0..ASKING_TURNS {
            let table = Table::new();
            let mut session = Session::new(&table);
            session.turn(Ok(true)).expect("the permission is granted");
            session.silent = true;
            for _ in 0..late_turns {
                session.turn(Ok(true)).expect("the old answer still holds");
            }
            table.permission.set(Permission::Denied);
            let revoked = Err("microphone permission was revoked".into());
            assert_eq!(session.turn(Ok(true)), revoked, "{late_turns} turns late");
        }
    }

    #[test]
    fn a_lost_permission_ends_the_session_within_a_second_without_any_sign() {
        let table = Table::new();
        let mut session = Session::new(&table);
        session.turn(Ok(true)).expect("the permission is granted");
        table.permission.set(Permission::Denied);
        let turns = (1..=20).find(|_| session.turn(Ok(true)).is_err());
        assert!(turns.is_some_and(|turns| turns <= 10), "{turns:?}");
    }

    #[test]
    fn offsets_are_sent_when_due_and_again_after_a_failure() {
        let table = Table::new();
        let mut session = Session::new(&table);
        session.turn(Ok(true)).expect("nothing to send yet");
        assert!(table.offsets.borrow().is_empty());
        table.takes_offsets.set(false);
        session.wanted_offset_ppb = Some(0);
        session
            .turn(Ok(true))
            .expect("a failed request is no fault");
        table.takes_offsets.set(true);
        session.turn(Ok(true)).expect("nothing changed");
        assert_eq!(*table.offsets.borrow(), [0]);
        session.wanted_offset_ppb = Some(5_000);
        for _ in 0..12 {
            session.turn(Ok(true)).expect("nothing changed");
        }
        assert_eq!(*table.offsets.borrow(), [0, 5_000]);
        session.wanted_offset_ppb = Some(-50_000);
        session.turn(Ok(true)).expect("nothing changed");
        assert_eq!(*table.offsets.borrow(), [0, 5_000, -50_000]);
    }
}
