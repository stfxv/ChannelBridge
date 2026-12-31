import Lean.Elab.Tactic.Omega

set_option warningAsError true

/-!
`crates/audio/src/device_clock.rs`: the steerable clock of the virtual device.

A period lasts `span / speed` ticks. In Rust, `span` is `period_frames * ticks_per_second * 1e9` and
`speed` is `sample_rate * (1e9 + offset_ppb)`. Both divisions round down, as in Rust.
-/
namespace ChannelBridge.Clock

structure Segment where
  frame : Nat
  ticks : Nat
  speed : Nat

/-- The start of the period with this number, counted from the start of the segment. -/
def Segment.boundary (s : Segment) (span periods : Nat) : Nat :=
  s.ticks + periods * span / s.speed

/-- How many whole periods have passed. -/
def Segment.periods (s : Segment) (span now : Nat) : Nat :=
  (now - s.ticks) * s.speed / span

structure Clock where
  current : Segment
  next : Segment

def Clock.at (c : Clock) (now : Nat) : Segment :=
  if c.next.ticks ≤ now then c.next else c.current

/-- The frame of the zero timestamp that the HAL gets at a time, in periods of `length` frames. -/
def Clock.frame (c : Clock) (span length now : Nat) : Nat :=
  let s := c.at now
  s.frame + s.periods span now * length

def Clock.steer (c : Clock) (span length now speed : Nat) : Clock :=
  let s := c.at now
  let n := s.periods span now + 1
  { current := s, next := { frame := s.frame + n * length, ticks := s.boundary span n, speed } }

/-- A new speed never starts in the past. -/
theorem steer_starts_later (c : Clock) (span length now speed : Nat) (spanPositive : 0 < span)
    (speedPositive : 0 < (c.at now).speed) :
    now ≤ (c.steer span length now speed).next.ticks := by
  show now ≤ (c.at now).ticks + ((now - (c.at now).ticks) * (c.at now).speed / span + 1) * span /
    (c.at now).speed
  have passed := Nat.lt_div_mul_add (a := (now - (c.at now).ticks) * (c.at now).speed) spanPositive
  have fits : now - (c.at now).ticks ≤
      ((now - (c.at now).ticks) * (c.at now).speed / span + 1) * span / (c.at now).speed := by
    rw [Nat.le_div_iff_mul_le speedPositive, Nat.add_mul, Nat.one_mul]
    omega
  omega

/-- Until the new speed starts, the HAL gets the timestamps that it would have got anyway. So one
that it has already seen does not change. -/
theorem steer_keeps_timestamps (c : Clock) (span length now later speed : Nat)
    (before : later < (c.steer span length now speed).next.ticks)
    (same : c.at later = c.at now) :
    (c.steer span length now speed).frame span length later = c.frame span length later := by
  have current : (c.steer span length now speed).at later = c.at now := by
    simp only [Clock.at] at before ⊢
    rw [ite_eq_right (by omega)]
    rfl
  simp only [Clock.frame, current, same]

/-- Both segments give their common boundary the same frame, so no frame is lost or repeated. -/
theorem segments_meet (c : Clock) (span length now speed : Nat) :
    let steered := c.steer span length now speed
    ∃ periods,
      steered.next.ticks = steered.current.boundary span periods ∧
      steered.next.frame = steered.current.frame + periods * length :=
  ⟨(c.at now).periods span now + 1, rfl, rfl⟩

theorem periods_are_monotone (s : Segment) (span : Nat) {first later : Nat}
    (ordered : first ≤ later) : s.periods span first ≤ s.periods span later :=
  Nat.div_le_div_right (Nat.mul_le_mul_right _ (by omega))

/-- After a change of speed, the frame of the timestamp still never goes back. -/
theorem steered_frames_never_go_back (c : Clock) (span length now later speed : Nat)
    (ordered : now ≤ later) :
    c.frame span length now ≤ (c.steer span length now speed).frame span length later := by
  by_cases started : (c.steer span length now speed).next.ticks ≤ later
  · have next : (c.steer span length now speed).at later =
        (c.steer span length now speed).next := ite_eq_left started
    simp only [Clock.frame, next]
    show (c.at now).frame + (c.at now).periods span now * length ≤
      (c.at now).frame + ((c.at now).periods span now + 1) * length + _
    rw [Nat.add_mul]
    omega
  · have current : (c.steer span length now speed).at later = c.at now := ite_eq_right started
    simp only [Clock.frame, current]
    exact Nat.add_le_add_left
      (Nat.mul_le_mul_right _ (periods_are_monotone _ span ordered)) _

/-- A boundary comes at most one tick before its exact time, however long the segment lasts. So
rounding never adds up to a drift. -/
theorem rounding_does_not_add_up (s : Segment) (span periods : Nat) (speedPositive : 0 < s.speed) :
    (s.boundary span periods - s.ticks) * s.speed ≤ periods * span ∧
    periods * span < (s.boundary span periods - s.ticks + 1) * s.speed := by
  have passed : s.boundary span periods - s.ticks = periods * span / s.speed :=
    Nat.add_sub_cancel_left ..
  rw [passed]
  constructor
  · exact Nat.div_mul_le_self _ _
  · rw [Nat.add_mul, Nat.one_mul]
    exact Nat.lt_div_mul_add speedPositive

/-- `crates/audio/src/drift.rs`: what a clock that is too fast takes from the queue, while its speed
falls by `slew` in each step until it is right. -/
def overrun (slew : Nat) : Nat → Nat
  | 0 => 0
  | steps + 1 => (steps + 1) * slew + overrun slew steps

/-- With `ahead = steps * slew`, this is `ahead * ahead / (2 * slew)` and half a step more. -/
theorem overrun_is_half_the_square (slew steps : Nat) :
    2 * slew * overrun slew steps = steps * slew * (steps * slew) + slew * (steps * slew) := by
  induction steps with
  | zero => simp [overrun]
  | succ steps previous =>
    rw [overrun, Nat.mul_add, previous]
    grind

/-!
`crates/audio/src/output_processor.rs`: the start of `pass_through`. `level` counts the frames that
are on their way, up to one packet for a start. `wanted` includes the overrun of the clock.
-/

/-- Frames skipped at the first start, so that the queue begins at its wanted level. -/
def skipped (queued block level wanted : Nat) : Nat :=
  min (level - block - wanted) (queued - block)

/-- The first block is complete, and the level after it is the wanted one, unless the queue holds
too few frames to skip. -/
theorem start_is_complete_and_exact (queued block level wanted : Nat) (complete : block ≤ queued)
    (enough : block + wanted ≤ level) :
    block ≤ queued - skipped queued block level wanted ∧
    wanted ≤ level - skipped queued block level wanted - block ∧
    (level - block - wanted ≤ queued - block →
      level - skipped queued block level wanted - block = wanted) := by
  unfold skipped
  omega

end ChannelBridge.Clock
