# ChannelBridge formal verification

One command, run from the repository root, checks the proofs, the transition
table, and the Rust code.

```sh
bash scripts/test.sh
```

It needs Lean 4.36.0. Elan selects that version from the `lean-toolchain` file.
The command fails when Lean is missing or has another version, when a proof
fails or produces any warning (`sorry` is one), and when `lifecycle.tsv` differs
from what `Table.lean` prints. After an intended change to the lifecycle model,
copy the generated `work/test/lean/lifecycle.tsv` over
`verification/lifecycle.tsv`. Without Lean, `bash scripts/test-rust.sh` still
runs the Rust checks of the test profile.

## What the proofs check

The proofs check the Lean models. They do not read the Rust code, so a change in
Rust can break a proven property while every proof still passes. The only
mechanical link is `lifecycle.tsv`, the complete transition table of the
lifecycle model: a Rust test that replays it compares the controller with the
model. Everything else in the table below relies on a person comparing the model
with the Rust operation it names.

## Coverage

| Lean file | Rust operations modeled | Properties |
| --- | --- | --- |
| `Audio.lean` | `capture_processor.rs`, `frame.rs`, `buffers.rs`, and `source_clock.rs` | Finite PCM payloads survive packing unchanged. Identical subnormal samples retain their value under midpoint rounding. Accepted input spans and interleaved lane indices stay in bounds. Empty input preserves the previous clock observation. |
| `Audio.lean` | `fifo.rs`, `timeline_ring.rs`, and `meters.rs` | Wrapped cursors preserve occupancy and ring indices. FIFO writes respect capacity and reads preserve future generations. An unchanged even publication sequence pins each field of a meter, and an unchanged tag pins the samples of a timeline slot, both under the stated Acquire/Release assumptions. A slot and its tag name one generation and one frame. |
| `Audio.lean` | `resample.rs`, `output_processor.rs`, `device_clock.rs`, `drift.rs`, and `output.rs` | Filter taps stay inside live history. The startup reserve and one capture packet fit prepared history. Virtual timestamps select the latest complete period. Exact-arithmetic models bound phase advance and drift slew. The mute ramp reaches zero within 64 frames. |
| `Clock.lean` | `device_clock.rs` and `output_processor.rs` | A new speed never starts in the past. Until it starts, the HAL gets the timestamps that it would have got anyway. Both speeds give their common boundary the same frame, and frames never go back. Rounding never adds up. The first block of a steered start is complete and leaves the wanted level, which includes what a clock that is still too fast will take. |
| `Control.lean` | `routing.rs`, `callback_gate.rs`, `io.rs`, `worker.rs`, and `controller.rs` | Routing fields round-trip and generations advance without reuse. Failed callbacks stay closed. Releasing a registration requires closed admission, successful deregistration, and zero active callbacks. The Stop fence survives a coalesced Start until the old route is retired. Sleep, Wake, permission changes, and Quit preserve session eligibility. Manual Stop wins over automatic recovery within one worker turn. The shown mute always equals the output's mute, and a mute holds through failed saves and other configurations until the user unmutes. A worker turn and the shutdown each save the running mute or report a failure, and the shutdown retries a failed save. |
| `Lamp.lean` | `lamp.rs`, `meters.rs`, and `worker.rs` | The lamp for missing data shows exactly while no data comes. A clip shows for three seconds even if it falls between two looks, and the clipped lamp never shows without one. The empty lamp shows exactly while no voice came for three seconds. A louder input never shows a lower state. A limit that a lamp has just reached stays reached for three seconds. While no refresh is due, the windows show the newest snapshot, although most snapshots ask for none. |
| `Control.lean` | `session_monitor.rs` | A changed or unreadable property leads to the full comparison in the same turn. Only values that a full comparison found intact are taken for granted later. |
| `Control.lean` | `driver/src/plugin/state.rs` and `output.rs` | Stale HAL rate replies preserve the active request. A matching request changes the rate exactly once, whatever the driver counted before. The driver counts itself as running exactly while a client runs, whether the host announces every client or only the first start and the last stop. The output adapter silences a block when its final check sees a Stop fence or a different generation. |

The models describe the named operations and their invariants at the atomic
or command boundaries shown in code. Natural-number counter proofs assume
ownership of the SPSC endpoints. The sequence and tag proofs assume Rust's
Acquire/Release synchronization. Loom checks the timeline and meter
publication operations in Rust. The proofs use exact arithmetic for the phase,
correction, and subnormal midpoint models. The Rust regression, response grid,
and packet schedule tests exercise the actual floating-point operations.

The bit-exact checks cover finite PCM selection and transport through the
capture FIFO and driver timeline. Mixing, resampling, and gain changes have
their own audio expectations. Physical devices, host callback lifetimes, and
end-to-end hardware timing require the tests described in `RUST_HAL_TEST.md`.

## Regression evidence

The review started from `6774ddf307498fe6e39480f4798ba31741242dfb`. The
proofs describe the fixes in the same working tree. The old callback can
observe a healthy flag, wait while the first callback fails, and then acquire
the separate busy flag. `legacy_callback_race` records that ordering. The old
mix formula loses two identical smallest subnormals by rounding each half
before adding. `separate_halves_lose_the_smallest_subnormal` records that
counterexample.

The capture regression tests also exercise the last exact frame and an empty
buffer following an invalid timestamp. The PCM transfer tests compare integer
bit patterns, including signed zeros, subnormals, and the largest finite
values. Recheck the model against the Rust implementation when a covered
operation changes.
