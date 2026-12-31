//! App-side single-producer/single-consumer queue, distinct from the HAL ring.
//! Endpoints are not Clone, and operations require exclusive access to their
//! endpoint. No allocation, waiting, locks or retry loop occurs during transfer.
use crate::StereoFrame;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

/// Packets in a row that share a generation and an offered length. While neither changes, a
/// queue has one run, so a steady stream reads and writes no metadata per frame.
struct Run {
    /// The queue position of its first frame.
    start: AtomicU64,
    generation: AtomicU64,
    publication_frames: AtomicUsize,
}
struct Shared {
    frames: Box<[AtomicU64]>,
    /// One entry per frame of capacity. Every run but the first unretired one has an unread
    /// frame, so a new run never overwrites one that the consumer still needs.
    runs: Box<[Run]>,
    mask: usize,
    write: AtomicU64,
    read: AtomicU64,
    runs_written: AtomicU64,
    arrival: AtomicU64,
}
pub struct Producer {
    shared: Arc<Shared>,
    generation: u64,
    publication_frames: usize,
}
pub struct Consumer {
    shared: Arc<Shared>,
    /// The run that holds the next frame to read, or the one before it.
    run: u64,
}

/// Allocates one producer and one consumer before either I/O callback starts.
/// Each endpoint has one owner. Returns `None` unless capacity is a power of
/// two in `2..=1_048_576`, or if frame storage cannot be reserved.
#[must_use]
pub fn stereo_queue(capacity: usize) -> Option<(Producer, Consumer)> {
    if !capacity.is_power_of_two() || !(2..=1_048_576).contains(&capacity) {
        return None;
    }
    let mut frames = Vec::new();
    frames.try_reserve_exact(capacity).ok()?;
    frames.extend((0..capacity).map(|_| AtomicU64::new(0)));
    let mut runs = Vec::new();
    runs.try_reserve_exact(capacity).ok()?;
    runs.extend((0..capacity).map(|_| Run {
        start: AtomicU64::new(0),
        generation: AtomicU64::new(0),
        publication_frames: AtomicUsize::new(0),
    }));
    let shared = Arc::new(Shared {
        frames: frames.into_boxed_slice(),
        runs: runs.into_boxed_slice(),
        mask: capacity - 1,
        write: AtomicU64::new(0),
        read: AtomicU64::new(0),
        // Run 0 has generation 0, which no packet has.
        runs_written: AtomicU64::new(1),
        arrival: AtomicU64::new(0),
    });
    Some((
        Producer {
            shared: Arc::clone(&shared),
            generation: 0,
            publication_frames: 0,
        },
        Consumer { shared, run: 0 },
    ))
}

impl Shared {
    /// The slots for `count` frames from `position` on, in order. `count` is at most the capacity.
    fn slots(&self, position: u64, count: usize) -> impl Iterator<Item = &AtomicU64> {
        let start = position as usize & self.mask;
        let first = count.min(self.frames.len() - start);
        self.frames[start..start + first]
            .iter()
            .chain(&self.frames[..count - first])
    }
}

/// When the last packet arrived, and how many frames had been queued by then.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Arrival {
    tick: u64,
    write: u64,
}
impl Arrival {
    /// More than the largest capacity, so that a difference of two positions is unambiguous.
    const WRITE_BITS: u32 = 21;
    const WRITE_MASK: u64 = (1 << Self::WRITE_BITS) - 1;

    /// Both values share a word, because a reader must not pair a new time with an old position.
    #[must_use]
    fn pack(self) -> u64 {
        self.tick << Self::WRITE_BITS | self.write & Self::WRITE_MASK
    }
}

impl Producer {
    /// Return the accepted prefix. Full queues never overwrite unread samples.
    /// The capture callback owns the policy/counter for the remaining frames.
    #[must_use]
    pub fn push(&mut self, input: &[StereoFrame]) -> usize {
        self.push_generation(input, 1)
    }

    /// Each accepted frame retains the offered slice length, including partial writes.
    /// Empty, rejected, and zero-generation writes publish no packet metadata.
    #[must_use]
    pub fn push_generation(&mut self, input: &[StereoFrame], generation: u64) -> usize {
        if generation == 0 {
            return 0;
        }
        let shared = &self.shared;
        let write = shared.write.load(Ordering::Relaxed);
        let read = shared.read.load(Ordering::Acquire);
        let used = write.wrapping_sub(read) as usize;
        let available = shared.frames.len().saturating_sub(used);
        let count = input.len().min(available);
        if count == 0 {
            return 0;
        }
        if (generation, input.len()) != (self.generation, self.publication_frames) {
            let index = shared.runs_written.load(Ordering::Relaxed);
            let run = &shared.runs[index as usize & shared.mask];
            run.start.store(write, Ordering::Relaxed);
            run.generation.store(generation, Ordering::Relaxed);
            run.publication_frames.store(input.len(), Ordering::Relaxed);
            // Before the frames, so that no frame is visible without its run.
            shared
                .runs_written
                .store(index.wrapping_add(1), Ordering::Release);
            self.generation = generation;
            self.publication_frames = input.len();
        }
        for (slot, frame) in shared.slots(write, count).zip(input) {
            slot.store(frame.pack(), Ordering::Relaxed);
        }
        // Publish the complete prefix after all its sample writes.
        shared
            .write
            .store(write.wrapping_add(count as u64), Ordering::Release);
        count
    }

    /// Records when the packet that was just pushed arrived.
    pub fn stamp(&mut self, tick: u64) {
        let write = self.shared.write.load(Ordering::Relaxed);
        self.shared
            .arrival
            .store(Arrival { tick, write }.pack(), Ordering::Relaxed);
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[must_use]
pub struct PopResult {
    pub received: usize,
    pub discarded: usize,
    /// Largest offered publication among matching frames copied into output.
    pub publication_frames: usize,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct GenerationView {
    pub pending: usize,
    pub publication_frames: usize,
}
/// The part of a run that is still in the queue.
struct Unread {
    index: u64,
    generation: u64,
    publication_frames: usize,
    frames: usize,
}
impl Consumer {
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.shared.frames.len()
    }

    #[must_use]
    pub fn available(&self) -> usize {
        let read = self.shared.read.load(Ordering::Relaxed);
        let write = self.shared.write.load(Ordering::Acquire);
        (write.wrapping_sub(read) as usize).min(self.shared.frames.len())
    }

    /// The runs of the `count` frames from `read` on, oldest first.
    fn unread(&self, read: u64, count: usize) -> impl Iterator<Item = Unread> {
        let shared = &*self.shared;
        let written = shared.runs_written.load(Ordering::Acquire);
        let mut index = self.run;
        let mut covered = 0;
        std::iter::from_fn(move || {
            while covered < count {
                // A run ends where the next one starts.
                let end = if index.wrapping_add(1) == written {
                    count
                } else {
                    let next = &shared.runs[index.wrapping_add(1) as usize & shared.mask];
                    let start = next.start.load(Ordering::Relaxed);
                    // A start before `read` wraps around to a huge distance.
                    let distance = start.wrapping_sub(read);
                    if distance > shared.frames.len() as u64 {
                        0
                    } else {
                        (distance as usize).min(count)
                    }
                };
                let run = &shared.runs[index as usize & shared.mask];
                let unread = Unread {
                    index,
                    generation: run.generation.load(Ordering::Relaxed),
                    publication_frames: run.publication_frames.load(Ordering::Relaxed),
                    frames: end.saturating_sub(covered),
                };
                if end < count {
                    index = index.wrapping_add(1);
                }
                if unread.frames != 0 {
                    covered = end;
                    return Some(unread);
                }
            }
            None
        })
    }

    #[must_use]
    pub(crate) fn generation_view(&self, generation: u64) -> GenerationView {
        let read = self.shared.read.load(Ordering::Relaxed);
        let mut view = GenerationView::default();
        for run in self.unread(read, self.available()) {
            if run.generation > generation {
                break;
            }
            if run.generation == generation {
                view.pending += run.frames;
                view.publication_frames = view.publication_frames.max(run.publication_frames);
            }
        }
        view
    }

    /// How many frames would be queued now if the producer added them one by one. Between two
    /// packets the queue only shrinks, so its plain length depends on when a caller looks. This
    /// does not. Returns `None` before the first stamp.
    ///
    /// `frames_per_tick` is the producer's rate, and `limit` bounds the frames that are added for
    /// the time since the last packet.
    #[must_use]
    pub(crate) fn level(&self, now_tick: u64, frames_per_tick: f64, limit: f64) -> Option<f64> {
        let word = self.shared.arrival.load(Ordering::Relaxed);
        if word == 0 {
            return None;
        }
        let read = self.shared.read.load(Ordering::Relaxed);
        let queued = word.wrapping_sub(read) & Arrival::WRITE_MASK;
        // The time lost its upper bits. A callback that starts just before a packet arrives can
        // read a clock behind the packet's, so a difference in the upper half is negative.
        let elapsed = (now_tick << Arrival::WRITE_BITS).wrapping_sub(word & !Arrival::WRITE_MASK)
            as i64
            >> Arrival::WRITE_BITS;
        Some(queued as f64 + (elapsed as f64 * frames_per_tick).clamp(-limit, limit))
    }

    /// Return the valid prefix. The remainder of output is untouched.
    #[must_use]
    pub fn pop(&mut self, output: &mut [StereoFrame]) -> usize {
        self.pop_generation(output, 1).received
    }

    /// Discard only older generations. A future generation remains queued so
    /// an output callback racing with a control change cannot erase new audio.
    /// Empty output can be used to retire the older prefix during a reset.
    pub fn pop_generation(&mut self, output: &mut [StereoFrame], generation: u64) -> PopResult {
        let mut result = PopResult::default();
        if generation == 0 {
            return result;
        }
        let read = self.shared.read.load(Ordering::Relaxed);
        let mut last = self.run;
        for run in self.unread(read, self.available()) {
            if run.generation > generation {
                break;
            }
            if run.generation < generation {
                last = run.index;
                result.discarded += run.frames;
                continue;
            }
            let count = run.frames.min(output.len() - result.received);
            if count == 0 {
                break;
            }
            last = run.index;
            let position = read.wrapping_add((result.discarded + result.received) as u64);
            let slots = self.shared.slots(position, count);
            for (frame, slot) in output[result.received..].iter_mut().zip(slots) {
                *frame = StereoFrame::unpack(slot.load(Ordering::Relaxed));
            }
            result.publication_frames = result.publication_frames.max(run.publication_frames);
            result.received += count;
        }
        self.run = last;
        self.advance(result.discarded + result.received);
        result
    }

    /// Drops up to `frames` frames, whatever generation they have.
    pub(crate) fn skip(&mut self, frames: usize) {
        self.advance(frames.min(self.available()));
    }

    fn advance(&mut self, frames: usize) {
        // Reclaim slots only after the consumer has copied the entire prefix.
        let read = self.shared.read.load(Ordering::Relaxed);
        self.shared
            .read
            .store(read.wrapping_add(frames as u64), Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn generations_do_not_replay_old_input_or_erase_future_input() {
        let (mut producer, mut consumer) =
            super::stereo_queue(8).expect("fixture queue capacity is a nonzero power of two");
        let old = [StereoFrame::new(0.1, -0.1); 3];
        let new = [StereoFrame::new(0.7, -0.7); 3];
        let _ = producer.push_generation(&old, 1);
        let _ = producer.push_generation(&new, 2);
        let mut output = [StereoFrame::SILENCE; 8];
        assert_eq!(
            consumer.pop_generation(&mut output, 1),
            PopResult {
                received: 3,
                discarded: 0,
                publication_frames: 3,
            }
        );
        assert_eq!(consumer.available(), 3);
        assert_eq!(
            consumer.pop_generation(&mut output, 2),
            PopResult {
                received: 3,
                discarded: 0,
                publication_frames: 3,
            }
        );
        assert_eq!(&output[..3], &new);
        let _ = producer.push_generation(&old, 2);
        let _ = producer.push_generation(&new, 3);
        assert_eq!(
            consumer.pop_generation(&mut [], 3),
            PopResult {
                received: 0,
                discarded: 3,
                publication_frames: 0,
            }
        );
        assert_eq!(consumer.pop_generation(&mut output, 3).received, 3);
        assert_eq!(&output[..3], &new);
    }
    #[test]
    fn shortage_full_queue_and_counter_wrap_preserve_order() {
        let (mut producer, mut consumer) =
            super::stereo_queue(4).expect("fixture queue capacity is a nonzero power of two");
        producer.shared.write.store(u64::MAX - 1, Ordering::Relaxed);
        producer.shared.read.store(u64::MAX - 1, Ordering::Relaxed);
        let input: Vec<_> = (0..6)
            .map(|i| StereoFrame::new(i as f32, -(i as f32)))
            .collect();
        assert_eq!(producer.push(&input), 4);
        assert_eq!(producer.push(&input[4..]), 0);
        let mut output = [StereoFrame::SILENCE; 6];
        assert_eq!(consumer.pop(&mut output[..2]), 2);
        assert_eq!(producer.push(&input[4..]), 2);
        assert_eq!(consumer.pop(&mut output[2..]), 4);
        assert_eq!(&output[..], &input[..]);
        assert_eq!(consumer.available(), 0);
        assert_eq!(consumer.pop(&mut output), 0);
        assert_eq!(&output[..], &input[..]);
    }

    #[test]
    fn publication_metadata_preserves_partial_writes_and_generation_barriers() {
        let (mut producer, mut consumer) =
            super::stereo_queue(8).expect("fixture capacity is supported");
        let pcm = [StereoFrame::new(0.5, -0.5); 16];
        let generation = u64::MAX - 1;
        assert_eq!(producer.push_generation(&pcm[..2], generation - 1), 2);
        assert_eq!(producer.push_generation(&pcm, generation), 6);
        assert_eq!(producer.push_generation(&pcm, generation), 0);
        assert_eq!(producer.push_generation(&[], generation), 0);
        assert_eq!(producer.push_generation(&pcm, 0), 0);
        assert_eq!(
            consumer.generation_view(generation),
            GenerationView {
                pending: 6,
                publication_frames: 16
            }
        );
        let mut output = [StereoFrame::SILENCE; 3];
        assert_eq!(
            consumer.pop_generation(&mut output, generation),
            PopResult {
                received: 3,
                discarded: 2,
                publication_frames: 16
            }
        );
        assert_eq!(output, [pcm[0]; 3]);
        assert_eq!(producer.push_generation(&pcm[..2], u64::MAX), 2);
        assert_eq!(producer.push_generation(&pcm[..1], generation), 1);
        assert_eq!(consumer.generation_view(generation).pending, 3);
        assert_eq!(consumer.generation_view(generation).publication_frames, 16);
        assert_eq!(consumer.pop_generation(&mut output, generation).received, 3);
        assert_eq!(
            consumer.generation_view(generation),
            GenerationView::default()
        );
        assert_eq!(consumer.pop_generation(&mut output, generation).received, 0);
        assert_eq!(consumer.pop_generation(&mut output, u64::MAX).received, 2);
        assert_eq!(consumer.available(), 0);
    }

    #[test]
    fn transfer_observes_a_publication_after_the_queue_snapshot() {
        let (mut producer, mut consumer) =
            super::stereo_queue(8).expect("fixture capacity is supported");
        assert_eq!(consumer.generation_view(1), GenerationView::default());
        let pcm = [StereoFrame::new(0.25, -0.25); 7];
        assert_eq!(producer.push(&pcm), 7);
        let mut output = [StereoFrame::SILENCE; 3];
        let report = consumer.pop_generation(&mut output, 1);
        assert_eq!(report.received, 3);
        assert_eq!(report.publication_frames, 7);
        assert_eq!(output, [pcm[0]; 3]);
    }

    #[test]
    fn independent_callbacks_publish_samples_and_packet_metadata_together() {
        let (mut producer, mut consumer) =
            super::stereo_queue(64).expect("fixture capacity is supported");
        let writer = std::thread::spawn(move || {
            for publication in 0..10_000 {
                let offered = publication % 17 + 1;
                let pcm = [StereoFrame::new(offered as f32, publication as f32); 17];
                let generation = u64::MAX - 9 + publication as u64 / 1000;
                loop {
                    let write = producer.shared.write.load(Ordering::Relaxed);
                    let read = producer.shared.read.load(Ordering::Acquire);
                    if 64 - write.wrapping_sub(read) as usize >= offered {
                        break;
                    }
                    std::thread::yield_now();
                }
                assert_eq!(
                    producer.push_generation(&pcm[..offered], generation),
                    offered
                );
            }
        });
        let reader = std::thread::spawn(move || {
            let mut output = [StereoFrame::SILENCE; 1];
            let mut publication = 0;
            let mut offset = 0;
            while publication < 10_000 {
                let generation = u64::MAX - 9 + publication as u64 / 1000;
                let report = consumer.pop_generation(&mut output, generation);
                if report.received == 0 {
                    std::thread::yield_now();
                    continue;
                }
                let offered = publication % 17 + 1;
                assert_eq!(report.discarded, 0);
                assert_eq!(report.publication_frames, offered);
                assert_eq!(
                    output[0],
                    StereoFrame::new(offered as f32, publication as f32)
                );
                offset += 1;
                if offset == offered {
                    publication += 1;
                    offset = 0;
                }
            }
        });
        writer.join().expect("fixture producer completes");
        reader.join().expect("fixture consumer completes");
    }

    #[test]
    fn independent_callbacks_transfer_without_torn_pairs() {
        let (mut producer, mut consumer) =
            super::stereo_queue(128).expect("fixture queue capacity is a nonzero power of two");
        let writer = std::thread::spawn(move || {
            for index in 0..50_000 {
                let frame = StereoFrame::new(index as f32, -(index as f32));
                while producer.push(&[frame]) == 0 {
                    std::thread::yield_now();
                }
            }
        });
        let reader = std::thread::spawn(move || {
            let mut block = [StereoFrame::SILENCE; 63];
            let mut expected = 0;
            while expected < 50_000 {
                let count = consumer.pop(&mut block);
                let received_frames = block.iter().take(count);
                for frame in received_frames {
                    assert_eq!(
                        *frame,
                        StereoFrame::new(expected as f32, -(expected as f32))
                    );
                    expected += 1;
                }
                if count == 0 {
                    std::thread::yield_now();
                }
            }
        });
        writer
            .join()
            .expect("fixture worker completes without panic");
        reader
            .join()
            .expect("fixture worker completes without panic");
    }
}
