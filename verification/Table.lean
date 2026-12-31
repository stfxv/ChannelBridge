import Control

/-!
Prints the complete lifecycle transition table of `Control.lean` as tab-separated values:
state before, event, state after. A state is seven bits in this order: permission, suspended,
quitting, teardownFailed, pending, session, wantedSend. Only states that satisfy the session
and negotiation invariants appear. `lifecycle.tsv` is this program's output, and the Rust
controller tests replay it.
-/

open ChannelBridge.Control

def bit (value : Bool) : String := if value then "1" else "0"

def row (state : Lifecycle) : String :=
  String.join [bit state.permission, bit state.suspended, bit state.quitting,
    bit state.teardownFailed, bit state.pending, bit state.session, bit state.wantedSend]

def events : List (String × ControlEvent) :=
  [("negotiate", .negotiate), ("open", .openSession), ("device", .deviceChanged),
   ("sleep", .sleep), ("retry", .retry), ("teardown", .teardownFailure), ("quit", .quit),
   ("permission0", .permission false), ("permission1", .permission true),
   ("wake0", .wake false), ("wake1", .wake true),
   ("reconnect0", .reconnect false), ("reconnect1", .reconnect true),
   ("start", .manual .start), ("stop", .manual .stop)]

def reachableShape (state : Lifecycle) : Bool :=
  (!state.pending || (state.eligible && !state.session)) &&
  (!state.session || (state.eligible && !state.pending))

def main : IO Unit := do
  let bits := [false, true]
  for permission in bits do for suspended in bits do for quitting in bits do
    for teardownFailed in bits do for pending in bits do for session in bits do
      for wantedSend in bits do
        let state : Lifecycle :=
          ⟨permission, suspended, quitting, teardownFailed, pending, session, wantedSend⟩
        if reachableShape state then
          for (name, event) in events do
            IO.println s!"{row state}\t{name}\t{row (state.step event)}"
