//! Own bandlimited interpolation, prepared before I/O starts.
//! Windowed sinc construction: Julius O. Smith, Physical Audio Signal Processing,
//! https://dsprelated.com/freebooks/pasp/Windowed_Sinc_Interpolation.html
//! Kaiser window length and shape: Oppenheim and Schafer, Discrete-Time Signal Processing.
//! Each table row holds one phase's weights side by side, so a callback only reads memory in
//! order. Callback work has no allocation and no trigonometric calls.
use crate::StereoFrame;

/// Input frames on each side of the output position while the step is at most one. The Kaiser
/// formula asks for 77 weights to fall by 100 dB between 5/12 and 1/2 of the input rate.
const HALF_WIDTH: usize = 40;
const PHASES: usize = 512;
/// The shape of the window. The same formula gives 0.1102 (100 - 8.7) for 100 dB.
const BETA: f64 = 10.06;
/// The middle of that transition, as a share of half the input rate.
const CUTOFF: f64 = 11.0 / 12.0;
/// Weights that one pass of the inner loop applies. A row is a whole number of passes.
const LANES: usize = 8;
/// From 768 kHz to 8 kHz, the limits of the supported rates, a step is 96.
const LARGEST_STEP: f64 = 128.0;

/// The weights of one input frame at one phase, and their change up to the next phase.
#[derive(Clone, Copy, Default)]
struct Weight {
    value: f32,
    slope: f32,
}

pub struct SincKernel {
    /// `phases` rows of `taps` weights.
    rows: Box<[Weight]>,
    phases: usize,
    taps: usize,
    radius: usize,
    maximum_step: f64,
}

impl SincKernel {
    /// step = input frames consumed per output frame. Include the permitted
    /// clock correction in maximum_step; changing the filter requires a restart.
    /// Returns `None` for a non-finite step, a step outside `1/128..=128`,
    /// or a failed reservation of the coefficient table.
    #[must_use]
    pub fn new(maximum_step: f64) -> Option<Self> {
        if !maximum_step.is_finite() || !(1.0 / LARGEST_STEP..=LARGEST_STEP).contains(&maximum_step)
        {
            return None;
        }
        // A larger step stretches the filter over more input frames. Its phases may then be
        // further apart, which keeps the table size about the same for every step.
        let stretch = maximum_step.max(1.0);
        let radius = ((HALF_WIDTH as f64 * stretch).ceil() as usize).next_multiple_of(LANES / 2);
        let taps = 2 * radius;
        let phases = (PHASES as f64 / stretch).ceil() as usize;
        let row = |phase: usize| {
            let fraction = phase as f64 / phases as f64;
            let weights = (0..taps).map(move |index| {
                // The first weight belongs to the frame `radius - 1` before the cursor.
                let distance = index as f64 + 1.0 - radius as f64 - fraction;
                windowed_sinc(distance / stretch)
            });
            let total: f64 = weights.clone().sum();
            // Every phase then has unity gain at DC.
            weights.map(move |weight| (weight / total) as f32)
        };
        let mut rows = Vec::new();
        rows.try_reserve_exact(phases * taps).ok()?;
        for phase in 0..phases {
            rows.extend(row(phase).zip(row(phase + 1)).map(|(value, next)| Weight {
                value,
                slope: next - value,
            }));
        }
        Some(Self {
            rows: rows.into_boxed_slice(),
            phases,
            taps,
            radius,
            maximum_step,
        })
    }

    #[must_use]
    pub fn radius(&self) -> usize {
        self.radius
    }

    /// `window` starts `radius - 1` frames before the cursor. All phases have unity DC gain;
    /// left and right use exactly the same weights and position.
    #[must_use]
    fn interpolate(&self, fraction: f64, window: &[StereoFrame]) -> StereoFrame {
        let position = fraction * self.phases as f64;
        let phase = (position as usize).min(self.phases - 1);
        let between = (position - phase as f64) as f32;
        let row = &self.rows[phase * self.taps..][..self.taps];
        let mut left = [0.0_f32; LANES];
        let mut right = [0.0_f32; LANES];
        let passes = row.chunks_exact(LANES).zip(window.chunks_exact(LANES));
        for (weights, frames) in passes {
            for lane in 0..LANES {
                let weight = weights[lane].slope.mul_add(between, weights[lane].value);
                left[lane] = weight.mul_add(frames[lane].left, left[lane]);
                right[lane] = weight.mul_add(frames[lane].right, right[lane]);
            }
        }
        StereoFrame::new(left.iter().sum(), right.iter().sum())
    }
}

/// A sinc with the cutoff frequency `CUTOFF`, faded out by a Kaiser window at `HALF_WIDTH`.
#[must_use]
fn windowed_sinc(x: f64) -> f64 {
    let edge = x / HALF_WIDTH as f64;
    if edge.abs() >= 1.0 {
        return 0.0;
    }
    let window = bessel_i0(BETA * (1.0 - edge * edge).sqrt());
    let argument = std::f64::consts::PI * CUTOFF * x;
    if argument == 0.0 {
        window
    } else {
        window * argument.sin() / argument
    }
}

#[must_use]
fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    for index in 1..=64 {
        term *= (x / 2.0 / f64::from(index)).powi(2);
        sum += term;
        if term < sum * f64::EPSILON {
            break;
        }
    }
    sum
}

/// Owned only by the virtual-output callback. Input FIFO samples are copied in
/// using push; capture never accesses this non-atomic working history.
pub struct StreamingResampler {
    kernel: SincKernel,
    /// Twice `capacity` frames, so that the filter window is always one slice. When the end is
    /// reached, `push` moves the frames still in use to the front.
    history: Box<[StereoFrame]>,
    capacity: usize,
    /// The input position of `history[0]`.
    base: u64,
    oldest: u64,
    written: u64,
    cursor: u64,
    fraction: f64,
}

impl StreamingResampler {
    /// Preallocates history for the filter window and an input block.
    /// Returns `None` for an invalid kernel step, a block capacity outside
    /// `1..=65_536`, a capacity overflow, or a failed history reservation.
    #[must_use]
    pub fn new(maximum_step: f64, block_capacity: usize) -> Option<Self> {
        if !(1..=65_536).contains(&block_capacity) {
            return None;
        }
        Self::with_future_capacity(maximum_step, block_capacity)
    }

    #[must_use]
    pub(crate) fn with_future_capacity(maximum_step: f64, future_capacity: usize) -> Option<Self> {
        let kernel = SincKernel::new(maximum_step)?;
        let capacity = kernel
            .radius
            .checked_mul(2)?
            .checked_add(future_capacity)?
            .checked_add(2)?
            .checked_next_power_of_two()?;
        let length = capacity.checked_mul(2)?;
        let mut history = Vec::new();
        history.try_reserve_exact(length).ok()?;
        history.resize(length, StereoFrame::SILENCE);
        let radius = kernel.radius as u64;
        Some(Self {
            kernel,
            history: history.into_boxed_slice(),
            capacity,
            base: 0,
            oldest: 0,
            written: radius,
            cursor: radius,
            fraction: 0.0,
        })
    }

    #[must_use]
    pub(crate) fn pending_capacity(&self) -> usize {
        self.capacity - self.kernel.radius
    }

    #[must_use]
    pub fn lookahead_frames(&self) -> usize {
        self.kernel.radius
    }

    #[must_use]
    pub fn writable_frames(&self) -> usize {
        self.capacity
            .saturating_sub(self.written.saturating_sub(self.oldest) as usize)
    }
    /// Include this when measuring queued input; moving FIFO data into working
    /// history must not make clock control believe the samples were consumed.
    #[must_use]
    pub fn queued_input_frames(&self) -> usize {
        self.written.saturating_sub(self.cursor) as usize
    }

    /// Bounded reset after an input discontinuity. Never reuse old samples or
    /// coefficients from a different route; the immutable kernel remains valid.
    pub fn reset(&mut self) {
        let radius = self.kernel.radius;
        self.history[..radius].fill(StereoFrame::SILENCE);
        self.base = 0;
        self.oldest = 0;
        self.written = radius as u64;
        self.cursor = radius as u64;
        self.fraction = 0.0;
    }

    /// Copies the accepted prefix into history without allocation.
    /// A full history leaves the remaining input for the caller to retain.
    #[must_use]
    pub fn push(&mut self, input: &[StereoFrame]) -> usize {
        let count = input.len().min(self.writable_frames());
        let mut start = (self.written - self.base) as usize;
        if start + count > self.history.len() {
            let used = (self.oldest - self.base) as usize..start;
            start = used.len();
            self.history.copy_within(used, 0);
            self.base = self.oldest;
        }
        let slots = &mut self.history[start..start + count];
        for (slot, frame) in slots.iter_mut().zip(input) {
            *slot = StereoFrame::new(frame.left, frame.right);
        }
        self.written += count as u64;
        count
    }

    /// Hands out the next queued frames unchanged, up to the last one, and returns their number.
    /// `render` can continue after them without a jump.
    #[must_use]
    pub(crate) fn pass(&mut self, output: &mut [StereoFrame]) -> usize {
        let count = output.len().min(self.queued_input_frames());
        let start = (self.cursor - self.base) as usize;
        output[..count].copy_from_slice(&self.history[start..start + count]);
        self.cursor += count as u64;
        self.oldest = self.cursor - self.kernel.radius as u64;
        count
    }

    /// Return the produced prefix. A shortage leaves the unwritten suffix alone;
    /// caller owns silence/fade/diagnostic policy and must not repeat old output.
    #[must_use]
    pub fn render(&mut self, output: &mut [StereoFrame], step: f64) -> usize {
        if !step.is_finite() || step <= 0.0 || step > self.kernel.maximum_step {
            return 0;
        }
        let radius = self.kernel.radius as u64;
        let mut produced = 0;
        for frame in output {
            if self.cursor + radius >= self.written {
                break;
            }
            let start = (self.cursor + 1 - radius - self.base) as usize;
            let window = &self.history[start..start + self.kernel.taps];
            *frame = self.kernel.interpolate(self.fraction, window);
            let phase = self.fraction + step;
            let advance = phase as u64;
            self.cursor += advance;
            self.fraction = phase - advance as f64;
            self.oldest = self.cursor - radius;
            produced += 1;
        }
        produced
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Interpolates a signal given by its value at each distance from the cursor.
    fn interpolate(
        kernel: &SincKernel,
        fraction: f64,
        signal: impl Fn(f64) -> StereoFrame,
    ) -> StereoFrame {
        let window: Vec<_> = (0..kernel.taps)
            .map(|index| signal(index as f64 + 1.0 - kernel.radius as f64))
            .collect();
        kernel.interpolate(fraction, &window)
    }
    #[test]
    fn rendering_continues_where_passing_stopped() {
        let mut resampler = StreamingResampler::new(1.002, 1_024).expect("valid step and capacity");
        let tone = |index: usize| {
            let sample = (index as f32 * 0.05).sin();
            StereoFrame::new(sample, -sample)
        };
        let input: Vec<_> = (0..1_000).map(tone).collect();
        assert_eq!(resampler.push(&input), input.len());
        let mut output = vec![StereoFrame::SILENCE; 800];
        let (passed, rendered) = output.split_at_mut(300);
        assert_eq!(resampler.pass(passed), 300);
        assert_eq!(resampler.render(rendered, 1.0), 500);
        assert_eq!(passed, &input[..300]);
        for (index, frame) in output.iter().enumerate() {
            assert!((frame.left - input[index].left).abs() < 0.001, "{index}");
            assert!((frame.right - input[index].right).abs() < 0.001, "{index}");
        }
        // Passing also hands out what the resampler would keep as lookahead.
        assert_eq!(resampler.pass(&mut output), 200);
        assert_eq!(output[..200], input[800..]);
    }
    /// A reproducible dense diagnostic; intentionally excluded from fast tests.
    /// Run in release mode and retain the printed extrema and grid definition.
    #[test]
    #[ignore = "dense response sweep; use release mode explicitly"]
    fn response_grid_meets_declared_passband_and_stopband_targets() {
        println!("maximum_step\tmax_gain_error_db\tmax_phase_component_error\tmax_stopband_db");
        for step in [0.501, 1.002, 2.004, 4.008, 16.032, 96.192] {
            let kernel = SincKernel::new(step)
                .expect("fixture resampling step is finite and within the supported range");
            let mut gain_error = 0_f64;
            let mut phase_error = 0_f64;
            let mut stop_amplitude = 0_f64;
            for phase_index in 0..16 {
                let fraction = f64::from(phase_index) / 16.0;
                for frequency_index in 1..=32 {
                    let frequency =
                        f64::from(frequency_index) / 32.0 * (5.0 / 12.0) / step.max(1.0);
                    let omega = frequency * std::f64::consts::TAU;
                    let tone = interpolate(&kernel, fraction, |distance| {
                        let phase = omega * distance;
                        StereoFrame::new(phase.cos() as f32, phase.sin() as f32)
                    });
                    let amplitude = f64::from(tone.left).hypot(f64::from(tone.right));
                    gain_error = gain_error.max((20.0 * amplitude.log10()).abs());
                    phase_error = phase_error.max(
                        (f64::from(tone.left) - (omega * fraction).cos())
                            .abs()
                            .max((f64::from(tone.right) - (omega * fraction).sin()).abs()),
                    );
                }
                if step > 1.0 {
                    for frequency_index in 0..=32 {
                        let lower = 0.5 / step;
                        let frequency = lower + (0.5 - lower) * f64::from(frequency_index) / 32.0;
                        let tone = interpolate(&kernel, fraction, |distance| {
                            let phase = std::f64::consts::TAU * frequency * distance;
                            StereoFrame::new(phase.cos() as f32, phase.sin() as f32)
                        });
                        stop_amplitude =
                            stop_amplitude.max(f64::from(tone.left).hypot(f64::from(tone.right)));
                    }
                }
            }
            let stop_db = if step > 1.0 {
                20.0 * stop_amplitude.log10()
            } else {
                f64::NEG_INFINITY
            };
            println!("{step}\t{gain_error:.8}\t{phase_error:.8}\t{stop_db:.4}");
            assert!(gain_error <= 0.1, "step={step} gain={gain_error} dB");
            assert!(
                phase_error <= 0.001,
                "step={step} phase component error={phase_error}"
            );
            if step > 1.0 {
                assert!(stop_db <= -90.0, "step={step} stop={stop_db} dB");
            }
        }
    }
    #[test]
    fn phase_table_preserves_dc_and_passband() {
        for step in [0.501, 1.002, 2.004, 4.008, 96.192] {
            let kernel = SincKernel::new(step)
                .expect("fixture resampling step is finite and within the supported range");
            for fraction in [0.0, 0.125, 0.371, 0.999] {
                let dc = interpolate(&kernel, fraction, |_| StereoFrame::new(0.3, -0.7));
                // Below the last bit of 21-bit audio, although the longest filter sums 7,700 products.
                assert!((dc.left - 0.3).abs() < 4.8e-7 && (dc.right + 0.7).abs() < 4.8e-7);
                let passband_frequencies = [0.01, 0.1, 0.4, 5.0 / 12.0].map(|f| f / step.max(1.0));
                for frequency in passband_frequencies {
                    let omega = frequency * std::f64::consts::TAU;
                    let tone = interpolate(&kernel, fraction, |distance| {
                        let phase = omega * distance;
                        StereoFrame::new(phase.cos() as f32, phase.sin() as f32)
                    });
                    let amplitude = f64::from(tone.left).hypot(f64::from(tone.right));
                    assert!(
                        (20.0 * amplitude.log10()).abs() < 0.1,
                        "step={step} f={frequency} amplitude={amplitude}"
                    );
                    assert!((f64::from(tone.left) - (omega * fraction).cos()).abs() < 0.001);
                    assert!((f64::from(tone.right) - (omega * fraction).sin()).abs() < 0.001);
                }
            }
        }
    }

    #[test]
    fn downsampling_suppresses_out_of_band_tones() {
        for step in [1.002, 2.004, 4.008, 96.192] {
            let kernel = SincKernel::new(step)
                .expect("fixture resampling step is finite and within the supported range");
            let stopband_frequencies = [0.5, 0.55, 0.7]
                .map(|f| f / step)
                .into_iter()
                .filter(|f| *f < 0.5);
            for frequency in stopband_frequencies {
                for fraction in [0.125, 0.371, 0.999] {
                    let tone = interpolate(&kernel, fraction, |distance| {
                        let phase = std::f64::consts::TAU * frequency * distance;
                        StereoFrame::new(phase.cos() as f32, phase.sin() as f32)
                    });
                    let amplitude = f64::from(tone.left).hypot(f64::from(tone.right));
                    assert!(
                        amplitude < 10_f64.powf(-90.0 / 20.0),
                        "step={step} f={frequency} amplitude={amplitude}"
                    );
                }
            }
        }
    }

    #[test]
    fn stream_history_wraps_without_losing_phase_or_repeating_shortages() {
        let mut resampler = StreamingResampler::new(1.002, 256)
            .expect("fixture resampling step is supported and block capacity lies in 1..=65_536");
        let mut incoming = [StereoFrame::SILENCE; 127];
        let mut outgoing = [StereoFrame::new(9.0, 9.0); 113];
        let mut written = 0;
        let mut position = 0.0;
        let mut compared = 0;
        for _ in 0..100 {
            let indexed_input_frames = incoming.iter_mut().enumerate();
            for (index, frame) in indexed_input_frames {
                let phase = (written + index) as f64 * 0.02 * std::f64::consts::TAU;
                *frame = StereoFrame::new(phase.sin() as f32, phase.cos() as f32);
            }
            let count = resampler.push(&incoming);
            written += count;
            loop {
                outgoing.fill(StereoFrame::new(9.0, 9.0));
                let count = resampler.render(&mut outgoing, 1.001);
                let rendered_frames = outgoing.iter().take(count);
                for frame in rendered_frames {
                    if position > 2.0 * resampler.lookahead_frames() as f64 {
                        let phase = position * 0.02 * std::f64::consts::TAU;
                        assert!((f64::from(frame.left) - phase.sin()).abs() < 0.00001);
                        assert!((f64::from(frame.right) - phase.cos()).abs() < 0.00001);
                        compared += 1;
                    }
                    position += 1.001;
                }
                assert!(
                    outgoing
                        .iter()
                        .skip(count)
                        .all(|f| *f == StereoFrame::new(9.0, 9.0))
                );
                if count < outgoing.len() {
                    break;
                }
            }
        }
        assert!(compared > 10_000);
        assert_eq!(resampler.render(&mut outgoing, f64::NAN), 0);
        assert_eq!(resampler.render(&mut outgoing, 1.003), 0);
    }
}
