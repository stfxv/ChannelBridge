import Std.Tactic.BVDecide
import Lean.Elab.Tactic.Omega

set_option warningAsError true

namespace ChannelBridge.Audio

-- frame.rs: both PCM channels occupy one atomic word.
def pack (left right : BitVec 32) : BitVec 64 :=
  left.zeroExtend 64 ||| (right.zeroExtend 64 <<< 32)

def unpack (word : BitVec 64) : BitVec 32 × BitVec 32 :=
  (word.truncate 32, (word >>> 32).truncate 32)

theorem unpack_pack (left right : BitVec 32) :
    unpack (pack left right) = (left, right) := by
  change ((pack left right).truncate 32, (pack left right >>> 32).truncate 32) = _
  congr 1 <;> unfold pack <;> bv_decide

def finiteSample (bits : BitVec 32) : BitVec 32 :=
  if (bits >>> 23) &&& 255 == 255 then 0 else bits

theorem finite_sample_preserves_bits (bits : BitVec 32)
    (finite : (bits >>> 23) &&& 255 ≠ 255) : finiteSample bits = bits := by
  unfold finiteSample
  bv_decide

theorem finite_stereo_transfer_is_bit_exact (left right : BitVec 32)
    (leftFinite : (left >>> 23) &&& 255 ≠ 255)
    (rightFinite : (right >>> 23) &&& 255 ≠ 255) :
    unpack (pack (finiteSample left) (finiteSample right)) = (left, right) := by
  rw [unpack_pack, finite_sample_preserves_bits left leftFinite,
    finite_sample_preserves_bits right rightFinite]

-- capture_processor.rs: round a half-integer to nearest, ties to even.
-- The units here are the smallest binary32 subnormal, with sign.
def roundHalf (sum : Int) : Int :=
  sum / 2 + if sum % 4 = 3 then 1 else 0

theorem midpoint_identical_subnormals (sample : Int) :
    roundHalf (sample + sample) = sample := by
  unfold roundHalf
  split <;> omega

theorem separate_halves_lose_the_smallest_subnormal :
    roundHalf 1 + roundHalf 1 ≠ roundHalf (1 + 1) := by decide

-- capture_processor.rs and host_boundary.rs: validate the last included frame.
def maxExactFrame : Nat := 2 ^ 53 - 1

theorem accepted_capture_span (start frames : Nat) (nonempty : 0 < frames)
    (lastValid : start + (frames - 1) ≤ maxExactFrame) :
    (∀ offset, offset < frames → start + offset ≤ maxExactFrame) ∧
    start + frames ≤ maxExactFrame + 1 := by
  constructor <;> omega

theorem last_exact_frame_is_a_valid_single_frame :
    maxExactFrame + (1 - 1) ≤ maxExactFrame ∧ ¬maxExactFrame + 1 ≤ maxExactFrame := by
  omega

-- capture.rs and source_clock.rs: an empty buffer supplies no clock observation.
def observeCaptureClock (frames generation : Nat) (speed : Option Int)
    (previous : Option (Nat × Option Int)) : Option (Nat × Option Int) :=
  if frames = 0 || previous.any (fun (prior, _) => generation < prior) then previous
  else some (generation, speed)

theorem empty_capture_leaves_clock_unchanged (previous : Option (Nat × Option Int))
    (generation : Nat) (speed : Option Int) :
    observeCaptureClock 0 generation speed previous = previous := by
  rfl

theorem stale_capture_cannot_overwrite_clock (generation prior : Nat)
    (speed priorSpeed : Option Int) (stale : generation < prior) :
    observeCaptureClock 1 generation speed (some (prior, priorSpeed)) =
      some (prior, priorSpeed) := by
  simp [observeCaptureClock, stale]

-- buffers.rs: interleaved payload index after validating frame and lane.
theorem input_sample_in_bounds (frame offset frames channels : Nat)
    (frameValid : frame < frames) (offsetValid : offset < channels)
    (frameLimit : frames ≤ 4096) (channelLimit : channels ≤ 512) :
    frame * channels + offset < frames * channels ∧ frames * channels ≤ 4096 * 512 := by
  constructor
  · calc
      frame * channels + offset < (frame + 1) * channels := by
        rw [Nat.add_mul, Nat.one_mul]
        omega
      _ ≤ frames * channels := Nat.mul_le_mul_right channels (by omega)
  · exact Nat.mul_le_mul frameLimit channelLimit

-- fifo.rs, timeline_ring.rs and resample.rs: indices of power-of-two buffers.
theorem mask_is_modulo (position exponent : Nat) :
    position &&& (2 ^ exponent - 1) = position % (2 ^ exponent) :=
  Nat.and_two_pow_sub_one_eq_mod position exponent

theorem wrapped_position_keeps_its_slot (position exponent : Nat) (width : exponent ≤ 64) :
    (position % 2 ^ 64) &&& (2 ^ exponent - 1) = position % (2 ^ exponent) := by
  rw [mask_is_modulo]
  exact Nat.mod_mod_of_dvd position (Nat.pow_dvd_pow 2 width)

theorem wrapping_subtraction_recovers_occupancy (read written : Nat)
    (ordered : read ≤ written) (bounded : written - read < 2 ^ 64) :
    (BitVec.ofNat 64 written - BitVec.ofNat 64 read).toNat = written - read := by
  have sum := congrArg (BitVec.ofNat 64) (Nat.sub_add_cancel ordered)
  rw [BitVec.ofNat_add] at sum
  rw [← sum, BitVec.add_sub_cancel, BitVec.toNat_ofNat, Nat.mod_eq_of_lt bounded]

theorem distinct_live_positions_do_not_alias (start left right capacity : Nat)
    (leftBeforeRight : left < right) (rightInWindow : right < capacity) :
    (start + left) % capacity ≠ (start + right) % capacity := by
  intro equalIndex
  have distance : 0 < right - left := by omega
  have withinRing : right - left < capacity := by omega
  have sameFrame : start + right = start + left + (right - left) := by omega
  rw [sameFrame, Nat.add_mod (start + left) (right - left), Nat.mod_eq_of_lt withinRing]
    at equalIndex
  let index := (start + left) % capacity
  let delta := right - left
  change index = (index + delta) % capacity at equalIndex
  change 0 < delta at distance
  change delta < capacity at withinRing
  have indexBound : index < capacity := Nat.mod_lt _ (by omega)
  by_cases fits : index + delta < capacity
  · rw [Nat.mod_eq_of_lt fits] at equalIndex
    omega
  · have wrapped : index + delta = (index + delta - capacity) + capacity := by omega
    have fitsAfterWrap : index + delta - capacity < capacity := by omega
    rw [wrapped, Nat.add_mod_right, Nat.mod_eq_of_lt fitsAfterWrap] at equalIndex
    omega

-- fifo.rs: accepted writes leave the previously queued prefix in the ring.
theorem push_stays_within_capacity (capacity queued offered : Nat) (bounded : queued ≤ capacity) :
    queued + min offered (capacity - queued) ≤ capacity := by
  have := Nat.min_le_right offered (capacity - queued)
  omega

structure QueueFrame where
  generation : Nat
  pcm : BitVec 64

def consume (generation : Nat) (room : Nat) (queue : List QueueFrame) :
    List QueueFrame × List QueueFrame :=
  match queue with
  | [] => ([], [])
  | frame :: tail =>
    if frame.generation < generation then consume generation room tail
    else if frame.generation ≠ generation ∨ room = 0 then ([], frame :: tail)
    else
      let (received, remaining) := consume generation (room - 1) tail
      (frame :: received, remaining)

theorem pop_preserves_future_frames (queue : List QueueFrame) (generation room : Nat) :
    let (received, remaining) := consume generation room queue
    received.length ≤ room ∧
    (∀ frame ∈ received, frame.generation = generation) ∧
    queue.filter (fun f => generation < f.generation) =
      remaining.filter (fun f => generation < f.generation) := by
  induction queue generalizing room with
  | nil => simp [consume]
  | cons frame tail ih =>
    by_cases older : frame.generation < generation
    · have notFuture : ¬generation < frame.generation := by omega
      simpa [consume, older, notFuture] using ih room
    · by_cases matching : frame.generation = generation
      · by_cases full : room = 0
        · simp [consume, matching, full]
        · have shorter := ih (room - 1)
          cases next : consume generation (room - 1) tail with
          | mk received remaining =>
            rw [next] at shorter
            obtain ⟨lengthOk, generationOk, futureOk⟩ := shorter
            have accepts : ¬(frame.generation ≠ generation ∨ room = 0) := by
              simp [matching, full]
            rw [consume, ite_eq_right older, ite_eq_right accepts, next]
            refine ⟨?_, ?_, ?_⟩
            · simp only [List.length_cons]
              omega
            · intro sample member
              rcases List.mem_cons.mp member with equal | rest
              · exact equal ▸ matching
              · exact generationOk sample rest
            · have notFuture : ¬generation < frame.generation := by omega
              simp [notFuture, futureOk]
      · simp [consume, older, matching]

-- Producer and consumer own their staged positions. The observed positions
-- model an acquired publication or reclamation, which may be stale.
structure QueueCursors where
  released : Nat
  copied : Nat
  published : Nat
  written : Nat

def QueueCursors.valid (c : QueueCursors) (capacity : Nat) : Prop :=
  c.released ≤ c.copied ∧ c.copied ≤ c.published ∧ c.published ≤ c.written ∧
  c.written ≤ c.released + capacity

inductive QueueStep (capacity : Nat) : QueueCursors → QueueCursors → Prop
  | write (c : QueueCursors) (observedRead : Nat)
      (observed : observedRead ≤ c.released) (space : c.written < observedRead + capacity) :
      QueueStep capacity c { c with written := c.written + 1 }
  | publish (c : QueueCursors) : QueueStep capacity c { c with published := c.written }
  | copy (c : QueueCursors) (observedWrite : Nat)
      (observed : observedWrite ≤ c.published) (available : c.copied < observedWrite) :
      QueueStep capacity c { c with copied := c.copied + 1 }
  | release (c : QueueCursors) : QueueStep capacity c { c with released := c.copied }

theorem queue_step_preserves_ownership {capacity : Nat} {before after : QueueCursors}
    (valid : before.valid capacity) (step : QueueStep capacity before after) :
    after.valid capacity := by
  obtain ⟨released, copied, published, written⟩ := valid
  cases step <;> simp [QueueCursors.valid] <;> omega

-- timeline_ring.rs: the tag of a slot holds the generation above the bits for the lap. `laps` is the
-- number of laps that these bits can count.
def slotTag (laps capacity generation frame : Nat) : Nat := generation * laps + frame / capacity

theorem tag_and_slot_name_one_frame (laps capacity generation other frame later : Nat)
    (lapFits : frame / capacity < laps) (laterLapFits : later / capacity < laps)
    (sameSlot : frame % capacity = later % capacity)
    (sameTag : slotTag laps capacity generation frame = slotTag laps capacity other later) :
    generation = other ∧ frame = later := by
  unfold slotTag at sameTag
  have positive : 0 < laps := Nat.zero_lt_of_lt lapFits
  have sameGeneration := congrArg (· / laps) sameTag
  have sameLap := congrArg (· % laps) sameTag
  simp only [Nat.mul_comm _ laps, Nat.mul_add_div positive, Nat.mul_add_mod,
    Nat.div_eq_of_lt lapFits, Nat.div_eq_of_lt laterLapFits, Nat.mod_eq_of_lt lapFits,
    Nat.mod_eq_of_lt laterLapFits, Nat.add_zero] at sameGeneration sameLap
  refine ⟨sameGeneration, ?_⟩
  rw [← Nat.div_add_mod frame capacity, ← Nat.div_add_mod later capacity, sameLap, sameSlot]

-- A writer clears the tag while the samples change.
theorem cleared_tag_matches_no_frame (laps capacity generation frame : Nat) (valid : 0 < generation)
    (someLap : 0 < laps) : slotTag laps capacity generation frame ≠ 0 :=
  Nat.ne_of_gt (Nat.add_pos_left (Nat.mul_pos valid someLap) _)

-- A reader looks at the tag before and after it copies the samples. Its acquire loads make the
-- samples not older than the first tag, and the second tag not older than the clearing that came
-- before the samples. Later writes to a slot have later frames or generations.
theorem unchanged_tag_pins_the_samples (tag : Nat → Nat) (before sample after : Nat)
    (ordered : ∀ early late, early ≤ late → tag early ≤ tag late)
    (first : before ≤ sample) (last : sample ≤ after)
    (unchanged : tag before = tag after) : tag sample = tag before :=
  Nat.le_antisymm (unchanged ▸ ordered sample after last) (ordered before sample first)

-- meters.rs: in the Acquire/Release model, a field sees at least the committed version
-- from the first read. Its release also exposes its writer's preceding odd
-- sequence to the second read. An unchanged even sequence pins that field.
theorem stable_sequence_pins_each_field (before after fieldVersion : Nat)
    (unchanged : before = after) (evenSequence : before % 2 = 0)
    (evenVersion : fieldVersion % 2 = 0) (seesPublished : before ≤ fieldVersion)
    (seesBeginWrite : fieldVersion - 1 ≤ after) : fieldVersion = before := by omega

-- resample.rs: every tap is in the live history interval, including the last tap.
theorem resampler_tap_in_history (oldest cursor radius written capacity tap : Nat)
    (first : oldest + radius = cursor) (last : cursor + radius < written)
    (historyBound : written ≤ oldest + capacity) (tapBound : tap ≤ 2 * radius) :
    oldest + tap < written ∧ oldest + tap < oldest + capacity := by omega

theorem resampler_advance_preserves_history (cursor radius written advance : Nat)
    (last : cursor + radius < written) (stepBound : advance ≤ radius) :
    cursor + advance < written ∧ (cursor + advance) - radius ≤ written := by omega

theorem phase_advance_stays_in_window (fraction step units radius : Nat)
    (positive : 0 < units) (fractionBound : fraction < units) (stepBound : step ≤ radius * units) :
    (fraction + step) / units ≤ radius ∧ (fraction + step) % units < units := by
  have nextRadius : fraction + step < (radius + 1) * units := by
    rw [Nat.add_mul, Nat.one_mul]
    omega
  exact ⟨Nat.lt_succ_iff.mp ((Nat.div_lt_iff_lt_mul positive).2 nextRadius),
    Nat.mod_lt _ positive⟩

-- output_processor.rs: prepared history accommodates the startup threshold and the full capture
-- packet that can overshoot it. `least` is `RESERVE_FRAMES`.
theorem startup_reserve_fits_history (fifo requested publication consumption maximum radius least
    history : Nat) (requestedBound : requested ≤ fifo)
    (consumptionBound : consumption ≤ maximum)
    (allocation : 2 * radius + (2 * fifo + maximum + least) + 2 ≤ history) :
    max requested (min publication fifo + consumption + max least (radius + 1)) + fifo ≤
      history - radius := by
  omega

-- device_clock.rs: integer host/sample conversion with no cumulative polling error.
def latestFrame (elapsed frequency rate period : Nat) : Nat :=
  (elapsed * rate / frequency / period) * period

theorem latest_complete_period (elapsed frequency rate period : Nat)
    (periodPositive : 0 < period) (ratePositive : 0 < rate) :
    let frame := latestFrame elapsed frequency rate period
    frame % period = 0 ∧ frame ≤ elapsed * rate / frequency ∧
    elapsed * rate / frequency < frame + period ∧ frame * frequency / rate ≤ elapsed := by
  intro frame
  let frames := elapsed * rate / frequency
  change frame % period = 0 ∧ frame ≤ frames ∧ frames < frame + period ∧
    frame * frequency / rate ≤ elapsed
  have aligned : frame % period = 0 := Nat.mul_mod_left _ _
  have reached : frame ≤ frames := Nat.div_mul_le_self frames period
  have remainder := Nat.mod_lt frames periodPositive
  have division := Nat.mod_add_div frames period
  rw [Nat.mul_comm period (frames / period)] at division
  change frames % period + frame = frames at division
  have ticks := Nat.div_mul_le_self (elapsed * rate) frequency
  have hostBound := Nat.le_trans (Nat.mul_le_mul_right frequency reached) ticks
  have nextTick : elapsed * rate < (elapsed + 1) * rate :=
    Nat.mul_lt_mul_of_pos_right (Nat.lt_succ_self elapsed) ratePositive
  have limit := Nat.lt_of_le_of_lt hostBound nextTick
  exact ⟨aligned, reached, by omega,
    Nat.lt_succ_iff.mp ((Nat.div_lt_iff_lt_mul ratePositive).2 limit)⟩

theorem latest_period_is_monotone (first later frequency rate period : Nat)
    (elapsed : first ≤ later) :
    latestFrame first frequency rate period ≤ latestFrame later frequency rate period := by
  unfold latestFrame
  exact Nat.mul_le_mul_right period
    (Nat.div_le_div_right (Nat.div_le_div_right (Nat.mul_le_mul_right rate elapsed)))

theorem clock_products_fit_u128 (left right : Nat)
    (leftFits : left < 2 ^ 64) (rightFits : right < 2 ^ 64) :
    left * right < 2 ^ 128 := by
  calc
    left * right < (2 ^ 64) * (2 ^ 64) := Nat.mul_lt_mul_of_lt_of_lt leftFits rightFits
    _ = 2 ^ 128 := by rw [← Nat.pow_add]

-- drift.rs: exact arithmetic in scaled ppm units. The two clamps bound the
-- correction and its per-block change independently of the feedback request.
def clamp (value lower upper : Int) : Int :=
  if value < lower then lower else if upper < value then upper else value

theorem clamp_bounds (value lower upper : Int) (ordered : lower ≤ upper) :
    lower ≤ clamp value lower upper ∧ clamp value lower upper ≤ upper := by
  unfold clamp
  split
  · omega
  · split <;> omega

theorem drift_correction_preserves_limit_and_slew (current request maximumChange : Int)
    (currentBound : -2000 ≤ current ∧ current ≤ 2000) (nonnegative : 0 ≤ maximumChange) :
    let target := clamp request (-2000) 2000;
    let delta := clamp (target - current) (-maximumChange) maximumChange;
    (-2000 : Int) ≤ current + delta ∧ current + delta ≤ 2000 ∧
    (-maximumChange) ≤ delta ∧ delta ≤ maximumChange := by
  intro target delta
  have targetBound : -2000 ≤ target ∧ target ≤ 2000 :=
    clamp_bounds request (-2000) 2000 (by decide)
  have deltaBound : -maximumChange ≤ delta ∧ delta ≤ maximumChange :=
    clamp_bounds (target - current) (-maximumChange) maximumChange (by omega)
  have correctionBound : -2000 ≤ current + delta ∧ current + delta ≤ 2000 := by
    change -2000 ≤ current + clamp (target - current) (-maximumChange) maximumChange ∧
      current + clamp (target - current) (-maximumChange) maximumChange ≤ 2000
    unfold clamp
    split
    · omega
    · split <;> omega
  exact ⟨correctionBound.1, correctionBound.2, deltaBound⟩

-- output.rs: gain units are exact multiples of 1/64 even in binary32.
def rampGain (gain : Nat) (muted : Bool) : Nat :=
  if muted then gain - 1 else min 64 (gain + 1)

theorem ramp_gain_stays_in_range (gain : Nat) (muted : Bool) (bounded : gain ≤ 64) :
    rampGain gain muted ≤ 64 := by
  cases muted
  · exact Nat.min_le_left _ _
  · exact Nat.le_trans (Nat.sub_le _ _) bounded

theorem mute_ramp_reaches_silence (gain : Nat) (bounded : gain ≤ 64) :
    (List.replicate 64 true).foldl rampGain gain = 0 := by
  have countdown (frames initial : Nat) :
      (List.replicate frames true).foldl rampGain initial = initial - frames := by
    induction frames generalizing initial with
    | zero => simp
    | succ frames ih =>
      simp [List.replicate_succ, rampGain, ih, Nat.sub_sub, Nat.add_comm]
  rw [countdown]
  omega

end ChannelBridge.Audio
