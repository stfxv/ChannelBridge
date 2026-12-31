import Std.Tactic.BVDecide
import Lean.Elab.Tactic.Omega

set_option warningAsError true

namespace ChannelBridge.Control

-- routing.rs: field widths and positions match the atomic routing word, which
-- leaves bit 20 unused.
def encodeRouting (left right : BitVec 9) (mode : BitVec 2) (overview sending : BitVec 1)
    (generation : BitVec 41) : BitVec 64 :=
  left.zeroExtend 64 ||| (right.zeroExtend 64 <<< 9) ||| (mode.zeroExtend 64 <<< 18) |||
    (overview.zeroExtend 64 <<< 21) ||| (sending.zeroExtend 64 <<< 22) |||
    (generation.zeroExtend 64 <<< 23)

theorem routing_fields_round_trip (left right : BitVec 9) (mode : BitVec 2)
    (overview sending : BitVec 1) (generation : BitVec 41) :
    let word := encodeRouting left right mode overview sending generation
    word.truncate 9 = left ∧ (word >>> 9).truncate 9 = right ∧
    (word >>> 18).truncate 2 = mode ∧
    (word >>> 21).truncate 1 = overview ∧ (word >>> 22).truncate 1 = sending ∧
    (word >>> 23).truncate 41 = generation := by
  dsimp [encodeRouting]
  bv_decide

def advanceGeneration (generation : Nat) : Option Nat :=
  if generation + 1 ≤ 2 ^ 41 - 1 then some (generation + 1) else none

theorem advance_never_reuses_generation (current next : Nat)
    (advanced : advanceGeneration current = some next) :
    current < next ∧ next ≤ 2 ^ 41 - 1 := by
  unfold advanceGeneration at advanced
  split at advanced
  · have equal := Option.some.inj advanced
    omega
  · contradiction

-- callback_gate.rs: acquisition and the transition to permanent failure both
-- update the same atomic. The owner alone publishes completion.
inductive CallbackState
  | idle | running | failed
  deriving DecidableEq

def tryEnter : CallbackState → Option CallbackState
  | .idle => some .running
  | _ => none

def finish (state : CallbackState) (panicked : Bool) : CallbackState :=
  match state with
  | .running => if panicked then .failed else .idle
  | _ => state

inductive CallbackEvent
  | enter
  | finish (panicked : Bool)

def callbackStep (state : CallbackState) : CallbackEvent → CallbackState
  | .enter => (tryEnter state).getD state
  | .finish panicked => finish state panicked

theorem concurrent_entry_is_rejected (prior next : CallbackState)
    (entered : tryEnter prior = some next) : tryEnter next = none := by
  cases prior <;> cases next <;> simp_all [tryEnter]

theorem failed_callback_stays_failed (events : List CallbackEvent) :
    events.foldl callbackStep (finish .running true) = .failed := by
  induction events with
  | nil => rfl
  | cons event events ih => cases event <;> exact ih

-- The old adapter read failed before acquiring busy. That prior read can
-- authorize entry after the first owner records the panic and releases busy.
structure LegacyGate where
  busy : Bool
  failed : Bool

def legacyMayEnter (checked : LegacyGate) (acquired : LegacyGate) : Bool :=
  !checked.failed && !acquired.busy

theorem legacy_callback_race :
    legacyMayEnter ⟨true, false⟩ ⟨false, true⟩ = true ∧ tryEnter .failed = none := by decide

-- io.rs: the registration counts invocations until HAL deregistration and
-- discards the context only after closing admission and observing quiescence.
structure Admission where
  closed : Bool
  active : Nat

def admit (state : Admission) : Option Admission :=
  if state.closed then none else some { state with active := state.active + 1 }

def canFree (state : Admission) (destroyed : Bool) : Bool :=
  state.closed && destroyed && (state.active == 0)

theorem closed_registration_rejects_late_callbacks (state : Admission) :
    admit { state with closed := true } = none := by rfl

theorem free_registration_requires_quiescent_deregistration (state : Admission)
    (destroyed : Bool) (freed : canFree state destroyed = true) :
    state.closed = true ∧ destroyed = true ∧ state.active = 0 := by
  simpa [canFree, and_assoc] using freed

-- worker.rs: Start replaces the latest manual intent without clearing Stop.
inductive ManualIntent
  | start | stop
  deriving DecidableEq

structure Mailbox where
  manual : Option ManualIntent
  stopFence : Bool

def signal (mailbox : Mailbox) : ManualIntent → Mailbox
  | .start => { mailbox with manual := some .start }
  | .stop => ⟨some .stop, true⟩

def take (mailbox : Mailbox) : Mailbox × Option ManualIntent :=
  ({ mailbox with manual := none }, mailbox.manual)

def clearFence (mailbox : Mailbox) (retired : Bool) : Mailbox :=
  if retired && mailbox.manual.isNone then { mailbox with stopFence := false } else mailbox

theorem stop_fence_survives_a_coalesced_start (mailbox : Mailbox) :
    let (after, intent) := take (signal (signal mailbox .stop) .start)
    after.stopFence = true ∧ intent = some .start := by
  simp [take, signal]

theorem newer_manual_intent_preserves_stop_fence (mailbox : Mailbox)
    (retired : Bool) (intent : ManualIntent) :
    clearFence (signal mailbox intent) retired = signal mailbox intent := by
  cases intent <;> simp [clearFence, signal]

theorem unretired_audio_preserves_stop_fence (mailbox : Mailbox) :
    clearFence mailbox false = mailbox := by
  rfl

-- output.rs: the final observation rejects stopped and retired output.
def publishOutput (blocked : Bool) (rendered current : Nat) : Bool :=
  !blocked && (rendered == current)

theorem stopped_or_obsolete_output_is_silent (blocked : Bool) (rendered current : Nat)
    (rejected : blocked = true ∨ rendered ≠ current) :
    publishOutput blocked rendered current = false := by
  rcases rejected with stopped | obsolete <;> simp [publishOutput, *]

-- worker.rs and output.rs: Worker::set_muted changes only the running mute. The
-- output callback and Worker::snapshot both read it. Each worker turn ends with
-- save_mute, which saves the running mute if the saved one differs. A failure
-- waits for the next change. The shutdown forgets the failure and tries again.
structure MuteState where
  running : Bool
  saved : Bool
  failed : Bool

inductive MuteEvent
  | mute (muted : Bool)
  | configure (muted succeeded : Bool)
  | turn (succeeded : Bool)

def MuteState.launch (saved : Bool) : MuteState := ⟨saved, saved, false⟩

def MuteState.save (state : MuteState) (succeeded : Bool) : MuteState :=
  if state.saved = state.running then { state with failed := false }
  else if state.failed then state
  else if succeeded then { state with saved := state.running }
  else { state with failed := true }

def MuteState.step (state : MuteState) : MuteEvent → MuteState
  | .mute muted => { state with running := muted }
  | .configure muted succeeded => if succeeded then { state with saved := muted } else state
  | .turn succeeded => state.save succeeded

def MuteState.shutdown (state : MuteState) (succeeded : Bool) : MuteState :=
  { state with failed := false }.save succeeded

def MuteState.silent (state : MuteState) : Bool := state.running

def MuteState.shownMuted (state : MuteState) : Bool := state.running

theorem shown_mute_equals_the_output (saved : Bool) (events : List MuteEvent) :
    let after := events.foldl MuteState.step (.launch saved)
    after.shownMuted = after.silent := by rfl

theorem unmute_is_audible_at_once (state : MuteState) :
    (state.step (.mute false)).silent = false := by rfl

theorem mute_holds_until_the_user_unmutes (state : MuteState) (events : List MuteEvent)
    (kept : .mute false ∉ events) :
    (events.foldl MuteState.step (state.step (.mute true))).silent = true := by
  have start : (state.step (.mute true)).silent = true := rfl
  generalize state.step (.mute true) = state at start
  induction events generalizing state with
  | nil => exact start
  | cons event events ih =>
    refine ih (fun later => kept (.tail _ later)) (state.step event) ?_
    cases event <;> grind [MuteState.step, MuteState.save, MuteState.silent]

theorem turn_saves_the_mute_or_reports_a_failure (state : MuteState) (succeeded : Bool) :
    let after := state.step (.turn succeeded)
    after.saved = after.running ∨ after.failed = true := by
  grind [MuteState.step, MuteState.save]

theorem shutdown_saves_the_mute_or_reports_a_failure (state : MuteState) (succeeded : Bool) :
    let after := state.shutdown succeeded
    if succeeded then after.saved = state.running
    else after.saved = state.running ∨ after.failed = true := by
  grind [MuteState.shutdown, MuteState.save]

-- controller.rs: projection at command and tick boundaries. Cold startup
-- has no pending negotiation, no session, and no send intent.
structure Lifecycle where
  permission : Bool
  suspended : Bool
  quitting : Bool
  teardownFailed : Bool
  pending : Bool
  session : Bool
  wantedSend : Bool

def Lifecycle.eligible (state : Lifecycle) : Bool :=
  state.permission && !state.suspended && !state.quitting && !state.teardownFailed

def Lifecycle.valid (state : Lifecycle) : Prop :=
  (state.pending = true → state.eligible = true ∧ state.session = false) ∧
  (state.session = true → state.eligible = true ∧ state.pending = false)

def Lifecycle.disconnect (state : Lifecycle) : Lifecycle :=
  { state with pending := false, session := false }

inductive ControlEvent
  | negotiate | openSession | deviceChanged | sleep | retry | teardownFailure | quit
  | permission (allowed : Bool)
  | wake (autoSend : Bool)
  | reconnect (autoSend : Bool)
  | manual (intent : ManualIntent)

def Lifecycle.transition (state : Lifecycle) : ControlEvent → Lifecycle
  | .negotiate =>
    if state.eligible && !state.session then { state with pending := true } else state
  | .openSession =>
    if state.eligible && state.pending then { state with pending := false, session := true }
    else state
  | .deviceChanged | .retry => state.disconnect
  | .sleep => { state.disconnect with suspended := true }
  | .teardownFailure => { state.disconnect with teardownFailed := true }
  | .quit => { state.disconnect with quitting := true, wantedSend := false }
  | .permission false => { state.disconnect with permission := false }
  | .permission true => { state with permission := true }
  | .wake autoSend =>
    { state.disconnect with suspended := false, wantedSend := state.wantedSend || autoSend }
  | .reconnect autoSend => { state with wantedSend := state.wantedSend || autoSend }
  | .manual intent => { state with wantedSend := decide (intent = .start) }

def Lifecycle.step (state : Lifecycle) (event : ControlEvent) : Lifecycle :=
  if state.quitting then state else state.transition event

theorem lifecycle_step_keeps_audio_eligible (state : Lifecycle) (event : ControlEvent)
    (valid : state.valid) : (state.step event).valid := by
  unfold Lifecycle.step
  split
  · exact valid
  cases event with
  | permission allowed =>
    cases allowed <;> simp [Lifecycle.transition, Lifecycle.disconnect, Lifecycle.valid,
      Lifecycle.eligible] at * <;> grind
  | negotiate | openSession =>
    simp only [Lifecycle.transition]
    split <;> simp_all [Lifecycle.valid, Lifecycle.eligible] <;> grind
  | _ => simp_all [Lifecycle.transition, Lifecycle.disconnect, Lifecycle.valid, Lifecycle.eligible]

theorem lifecycle_is_safe_for_event_sequences (state : Lifecycle) (events : List ControlEvent)
    (valid : state.valid) : (events.foldl Lifecycle.step state).valid := by
  induction events generalizing state with
  | nil => exact valid
  | cons event events ih =>
    exact ih (state.step event) (lifecycle_step_keeps_audio_eligible state event valid)

theorem wake_retires_old_session (state : Lifecycle) (autoSend : Bool)
    (running : state.quitting = false) :
    (state.step (.wake autoSend)).session = false ∧
    (state.step (.wake autoSend)).pending = false := by
  simp [Lifecycle.step, Lifecycle.transition, Lifecycle.disconnect, running]

theorem same_turn_manual_stop_wins (state : Lifecycle) (wakeAuto reconnectAuto : Bool)
    (running : state.quitting = false) :
    (((state.step (.wake wakeAuto)).step (.reconnect reconnectAuto)).step
      (.manual .stop)).wantedSend = false := by
  simp [Lifecycle.step, Lifecycle.transition, Lifecycle.disconnect, running]

theorem quit_seals_the_lifecycle (state : Lifecycle) (event : ControlEvent) :
    (state.step .quit).step event = state.step .quit := by
  cases h : state.quitting <;>
    simp [Lifecycle.step, Lifecycle.transition, Lifecycle.disconnect, h]

-- plugin/state.rs: stale HAL replies must leave the active request alone.
structure Request where
  action : Nat
  rate : Nat

-- `starts` counts the StartIO calls less the StopIO calls.
structure RateState where
  rate : Nat
  generation : Nat
  starts : Nat
  pending : Option Request

def settleRate (state : RateState) (action : Nat) (perform : Bool) : RateState :=
  match state.pending with
  | some request =>
    if request.action = action then
      if perform then ⟨request.rate, state.generation + 1, 0, none⟩
      else { state with pending := none }
    else state
  | none => state

theorem stale_rate_reply_preserves_request (state : RateState) (request : Request)
    (action : Nat) (perform : Bool) (pending : state.pending = some request)
    (stale : request.action ≠ action) : settleRate state action perform = state := by
  simp [settleRate, pending, stale]

-- Whatever the driver counted before, a change that the host performs goes through, and it leaves
-- a stopped device behind.
theorem matching_request_changes_rate_once (state : RateState) (request : Request)
    (pending : state.pending = some request) :
    let settled := settleRate state request.action true
    settled.rate = request.rate ∧ settled.generation = state.generation + 1 ∧
    settled.starts = 0 ∧ settleRate settled request.action true = settled := by
  simp [settleRate, pending]

-- The host runs `clients` clients. It announces each start and stop, or (`edges`) only the start
-- of the first client and the stop of the last one, as the log of macOS 27.3 shows.
structure Host where
  clients : Nat
  starts : Nat

def Host.step (edges : Bool) (host : Host) (start : Bool) : Host :=
  if start then
    ⟨host.clients + 1, if edges && host.clients != 0 then host.starts else host.starts + 1⟩
  else if host.clients = 0 then host
  else ⟨host.clients - 1, if edges && host.clients != 1 then host.starts else host.starts - 1⟩

def Host.counted (edges : Bool) (host : Host) : Prop :=
  host.starts = if edges then min host.clients 1 else host.clients

theorem host_step_stays_counted (edges : Bool) (host : Host) (start : Bool)
    (counted : host.counted edges) : (host.step edges start).counted edges := by
  obtain ⟨clients, starts⟩ := host
  cases edges <;> cases start <;> simp [Host.step, Host.counted] at counted ⊢ <;>
    (repeat' split) <;> simp_all <;> omega

theorem device_runs_exactly_while_a_client_runs (edges : Bool) (calls : List Bool) :
    let host := calls.foldl (Host.step edges) ⟨0, 0⟩
    host.starts = 0 ↔ host.clients = 0 := by
  have counted : ∀ (calls : List Bool) (host : Host), host.counted edges →
      (calls.foldl (Host.step edges) host).counted edges := by
    intro calls
    induction calls with
    | nil => exact fun _ counted => counted
    | cons call _ step =>
      exact fun host counted => step _ (host_step_stays_counted edges host call counted)
  have last := counted calls ⟨0, 0⟩ (by cases edges <;> simp [Host.counted])
  revert last
  cases edges <;> simp [Host.counted] <;> omega

-- The driver used to look for the client that a stop names among those that had started. The host
-- announces client 1, which starts first, and client 2, which stops last. Client 1 then stays
-- forever, and it blocked every later rate change.
theorem a_list_of_started_clients_never_empties :
    ([1].erase 2 : List Nat) = [1] := by decide

-- session_monitor.rs: a turn reads a few properties, and compares all devices only if these differ
-- from the last ones that a full comparison accepted.
inductive Comparison
  | intact | changed | unreadable
  deriving DecidableEq

structure Look (Value : Type) where
  confirmed : Option Value
  compared : Bool
  ends : Bool

def look [DecidableEq Value] (confirmed read : Option Value) (full : Comparison) : Look Value :=
  if read.isSome && read == confirmed then ⟨confirmed, false, false⟩
  else ⟨if full = .intact then read else if read.isNone then none else confirmed, true,
    full = .changed⟩

/-- A changed or unreadable property leads to the full comparison in the same turn. -/
theorem a_difference_is_compared_at_once [DecidableEq Value] (confirmed read : Option Value)
    (full : Comparison) (different : read = none ∨ read ≠ confirmed) :
    (look confirmed read full).compared = true ∧
    (look confirmed read full).ends = decide (full = .changed) := by
  unfold look
  rcases different with rfl | different
  · simp
  · simp [different]

/-- Only values that a full comparison found intact are taken for granted later. -/
theorem only_intact_values_are_confirmed [DecidableEq Value] (confirmed read : Option Value)
    (full : Comparison) (value : Value)
    (kept : (look confirmed read full).confirmed = some value) :
    confirmed = some value ∨ (read = some value ∧ full = .intact) := by
  unfold look at kept
  split at kept
  · exact .inl kept
  · split at kept
    · exact .inr ⟨kept, by assumption⟩
    · split at kept
      · contradiction
      · exact .inl kept

end ChannelBridge.Control
