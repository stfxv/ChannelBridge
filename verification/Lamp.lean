import Lean.Elab.Tactic.Omega

set_option warningAsError true

namespace ChannelBridge.Lamp

-- lamp.rs: the states in ascending order, and the limits between them. Levels are peak amplitudes
-- in any unit, and zero is silence. The limits in dBFS become such amplitudes, because the decibel
-- grows with the amplitude.
inductive Lamp
  | noData | quiet | voice | clipped
  deriving DecidableEq

def Lamp.rank : Lamp → Nat
  | .noData => 0
  | .quiet => 1
  | .voice => 2
  | .clipped => 3

structure Limits where
  voice : Nat
  clipped : Nat
  ordered : 0 < voice ∧ voice < clipped

def lampOf (limits : Limits) (fresh : Bool) (held : Nat) : Lamp :=
  if !fresh then .noData
  else if limits.clipped ≤ held then .clipped
  else if limits.voice ≤ held then .voice
  else .quiet

-- meters.rs: `peak n` is the highest sample of the n-th interval of 50 ms. A look in interval `now`
-- takes the highest peak of this one and the `window` intervals before it. The last interval may
-- still run, and then `peak now` is its highest sample so far.
def held (peak : Nat → Nat) (now : Nat) : Nat → Nat
  | 0 => peak now
  | age + 1 => max (held peak now age) (if age + 1 ≤ now then peak (now - (age + 1)) else 0)

-- Three seconds of 50 ms.
def window : Nat := 60

def shown (limits : Limits) (peak : Nat → Nat) (fresh : Bool) (now : Nat) : Lamp :=
  lampOf limits fresh (held peak now window)

theorem held_reaches_a_limit_iff_a_recent_peak_did (peak : Nat → Nat) (now span limit : Nat)
    (positive : 0 < limit) :
    limit ≤ held peak now span ↔ ∃ age, age ≤ span ∧ age ≤ now ∧ limit ≤ peak (now - age) := by
  induction span with
  | zero =>
    constructor
    · exact fun reached => ⟨0, by omega, by omega, reached⟩
    · intro ⟨age, young, _, reached⟩
      have : age = 0 := by omega
      simpa [this, held] using reached
  | succ span ih =>
    have split_max : limit ≤ held peak now (span + 1) ↔
        limit ≤ held peak now span ∨ (span + 1 ≤ now ∧ limit ≤ peak (now - (span + 1))) := by
      simp only [held]
      split <;> omega
    rw [split_max, ih]
    constructor
    · rintro (⟨age, young, past, reached⟩ | ⟨past, reached⟩)
      · exact ⟨age, by omega, past, reached⟩
      · exact ⟨span + 1, by omega, past, reached⟩
    · intro ⟨age, young, past, reached⟩
      by_cases last : age = span + 1
      · exact .inr (last ▸ ⟨past, reached⟩)
      · exact .inl ⟨age, by omega, past, reached⟩

/-- The dashed lamp stands for missing data and for nothing else. No old level hides it. -/
theorem no_data_shows_exactly_while_no_data_comes (limits : Limits) (fresh : Bool) (held : Nat) :
    lampOf limits fresh held = .noData ↔ fresh = false := by
  grind [lampOf]

/-- A louder input never shows a lower state. -/
theorem louder_never_shows_less (limits : Limits) (fresh : Bool) (low high : Nat)
    (louder : low ≤ high) :
    (lampOf limits fresh low).rank ≤ (lampOf limits fresh high).rank := by
  have := limits.ordered
  grind [lampOf, Lamp.rank]

theorem clipped_iff (limits : Limits) (held : Nat) :
    lampOf limits true held = .clipped ↔ limits.clipped ≤ held := by
  grind [lampOf]

theorem quiet_iff (limits : Limits) (held : Nat) :
    lampOf limits true held = .quiet ↔ ¬ limits.voice ≤ held := by
  have := limits.ordered
  grind [lampOf]

/-- Every clip shows for the next three seconds, also one between two looks. The clipped lamp never
shows without one. -/
theorem clipped_shows_exactly_for_a_recent_clip (limits : Limits) (peak : Nat → Nat) (now : Nat) :
    shown limits peak true now = .clipped ↔
      ∃ age, age ≤ window ∧ age ≤ now ∧ limits.clipped ≤ peak (now - age) := by
  have := limits.ordered
  exact (clipped_iff limits _).trans
    (held_reaches_a_limit_iff_a_recent_peak_did peak now window _ (by omega))

/-- The empty lamp means that no voice came for three seconds, and it always shows then. -/
theorem quiet_shows_exactly_without_a_recent_voice (limits : Limits) (peak : Nat → Nat)
    (now : Nat) :
    shown limits peak true now = .quiet ↔
      ¬ ∃ age, age ≤ window ∧ age ≤ now ∧ limits.voice ≤ peak (now - age) := by
  have := limits.ordered
  exact (quiet_iff limits _).trans
    (not_congr (held_reaches_a_limit_iff_a_recent_peak_did peak now window _ (by omega)))

/-- A limit that the held peak has just reached stays reached for three seconds, whatever the level
does. So a lamp whose data keeps coming does not flicker, and passes each limit upward at most once
in this time. -/
theorem a_reached_limit_holds_for_three_seconds (peak : Nat → Nat) (now limit later : Nat)
    (positive : 0 < limit) (before : held peak now window < limit)
    (reached : limit ≤ held peak (now + 1) window) (soon : later ≤ window) :
    limit ≤ held peak (now + 1 + later) window := by
  obtain ⟨age, young, past, loud⟩ :=
    (held_reaches_a_limit_iff_a_recent_peak_did peak (now + 1) window limit positive).mp reached
  have newest : age = 0 := by
    cases age with
    | zero => rfl
    | succ age =>
      have old := (held_reaches_a_limit_iff_a_recent_peak_did peak now window limit positive).mpr
        ⟨age, by omega, by omega, by simpa [Nat.add_sub_add_right] using loud⟩
      omega
  subst newest
  refine (held_reaches_a_limit_iff_a_recent_peak_did peak _ window limit positive).mpr
    ⟨later, soon, by omega, ?_⟩
  simpa using loud

-- worker.rs and refresh.rs: the control thread stores every new snapshot, but asks for a refresh
-- only if what the app shows of it differs. The main thread draws the latest snapshot some time
-- later, and several requests can lead to one drawing.
structure Display (Snapshot : Type) where
  latest : Snapshot
  drawn : Snapshot
  requested : Bool

inductive DisplayEvent (Snapshot : Type)
  | look (next : Snapshot)
  | refresh

def Display.step [DecidableEq View] (shown : Snapshot → View) (display : Display Snapshot) :
    DisplayEvent Snapshot → Display Snapshot
  | .look next =>
    ⟨next, display.drawn, display.requested || shown display.latest != shown next⟩
  | .refresh => ⟨display.latest, display.latest, false⟩

/-- A look without a request leaves no old lamp on the screen. -/
theorem without_a_request_the_screen_is_current [DecidableEq View] (shown : Snapshot → View)
    (start : Snapshot) (events : List (DisplayEvent Snapshot)) :
    let display := events.foldl (Display.step shown) ⟨start, start, false⟩
    display.requested = false → shown display.drawn = shown display.latest := by
  suffices kept : ∀ display : Display Snapshot,
      (display.requested = false → shown display.drawn = shown display.latest) →
      let last := events.foldl (Display.step shown) display
      last.requested = false → shown last.drawn = shown last.latest from
    kept ⟨start, start, false⟩ (fun _ => rfl)
  induction events with
  | nil => exact fun _ current => current
  | cons event events ih =>
    intro display current
    apply ih
    cases event with
    | refresh => exact fun _ => rfl
    | look next =>
      simp only [Display.step, Bool.or_eq_false_iff, bne_eq_false_iff_eq]
      intro ⟨quiet, same⟩
      rw [current quiet, same]

end ChannelBridge.Lamp
