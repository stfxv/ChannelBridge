# Rules for changes to ChannelBridge

The middle column shows where a rule comes from, and the right column what enforces it. `bash scripts/test.sh`
runs all of it except the app build. It also fails if a document names a test, a constant or a file that does not exist.

When a review finds a mistake, fix it, then make it fail to compile, fail Clippy, or fail a test. Add a row if it can
still happen. Drop a row when it no longer can.

| Rule | Commits | Enforced by |
| --- | --- | --- |
| Stop and Mute act on the output at once. `OutputGate` owns the running mute, and nothing keeps a second copy | 9135d1b | `blocked_save_silences_output_and_coalesced_restart_discards_old_audio`, `shown_mute_matches_the_output_whatever_the_control_thread_does`, `verification/Control.lean` |
| One result must not hide another error. A failed edit, a failed mute save and a failed teardown are reported separately | 1f05eba | `saved_mute_keeps_the_error_of_an_earlier_edit`, `shutdown_closes_before_remaining_saves_and_preserves_independent_errors` |
| Look a device up with `devices::find`. A failed read is not an absent device, and two devices with one UID are an error | 945c1ec, c511b60, 23b851c | `only_a_proven_device_change_ends_a_session`, `live_route_requires_unambiguous_source_and_target_uids` |
| Keep callback storage while its removal is unconfirmed, and open no new session then | 69f92e6, 909d5e4, 072ec7a | `lifecycle_releases_only_after_deregistration_and_retains_on_errors`, `clean_start_failure_retries_but_retained_context_never_starts_replacement` |
| Send intent survives recovery, and a manual Stop wins over it | 7374d22, 9135d1b | `same_turn_manual_stop_wins_over_health_recovery_and_later_wake_can_resume`, `every_lifecycle_row_matches_the_lean_model` |
| A change to the drift gains or the queue reserve must not cost a listener any frame | e960657, f261f65 | `slightly_slow_source_clock_never_interrupts_playback`, `packet_growth_keeps_its_reserve_for_thirty_seconds`, `history_fill_charges_late_retired_frames_to_its_work_allowance` |
| The virtual clock follows the source, and samples pass unchanged. A speed change must not alter a timestamp that the HAL has seen | 0897694, 2655147 | `a_recording_has_the_bits_of_the_source`, `steered_clock_passes_every_sample_once`, `verification/Clock.lean`, `scripts/test_rust_driver.c` |
| A limit or tuning value of the audio code has one name, and its comment says where the value comes from. The limits stood as bare numbers in up to four places | 47db16b, ce63771 | `scripts/check-rust-style.sh` reports `unnamed-number` and `undocumented-number` |
| A test of the clock correction runs up to the limit that the code accepts, and takes the limit from the code. Tests up to half of it missed a gap near the limit | ce63771, 0897694 | `LOSSLESS_PPM` and `EDGE_PPM` in `crates/audio/tests/steered_clock_matrix.rs` |
| The window warns of a source that the correction cannot follow. It only said "送出中" while such a source lost audio | 47db16b, 0897694 | `the_window_warns_only_of_a_source_that_the_correction_cannot_follow`, `a_source_beyond_the_correction_shows_before_a_failed_inventory` |
| After a shortage, keep what a late burst brought. Skipping it makes every further delay audible | 5804e9f | `late_callbacks_silence_no_more_than_with_the_resampler` |
| A new stream starts with a full reserve, whatever speed the virtual clock still has and whatever an old packet left in the queue | e032861 | `a_restart_leaves_a_full_reserve` |
| A control turn may read less only if any difference still leads to the full comparison in the same turn | 19a6ca9 | `verification/Control.lean`, `crates/macos/src/session_monitor.rs` |
| Skip an inventory only if the last one is of the present session and the device list is the same. A device can change and keep its ID | 7f600e9 | `only_an_inventory_of_the_present_session_saves_the_next_one` |
| Every request wakes the control thread. A test of this must fail if one wake-up is missing, so it measures half of the requests and not the fastest | fc388dd | `requests_do_not_wait_for_the_next_turn` |
| Write to a control only what differs, with the functions of `crates/app/src/controls.rs`. AppKit lays out after each write | 19a6ca9 | `scripts/cpu-budget.sh` shows the cost, but nothing fails |
| Show nothing in a window that differs at nearly every look, such as a level in numbers. Drawing two such texts took most of the main thread's time | 19a6ca9, de51ed1 | `a_worker_that_nobody_watches_still_looks_after_the_session_and_reports_only_changes` fails if a new number wakes the main thread. `Snapshot::shown` names every field, so a new one does not compile until someone decides about it |
| A measurement fails if it did not measure what it names. The budget of an open window came out at a quarter of the real cost, because the system had drawn nothing | 19a6ca9 | `scripts/cpu-budget.sh` stops if the window was not on the screen |
| Show an error with `{}`, never with `{:?}` | 7374d22, 909d5e4, 1f05eba | `clippy::use_debug` for print and write macros, no `Debug` on `SelectionError`. `format!` with another error type is not caught |
| A control sends the action that it shows | 8b23fa1, b588c50 | `crates/app/src/native/smoke.rs` |
| A saved channel that the device lacks stays selected as "Ch 9（未接続）" and never becomes another channel | 545c499 | `crates/app/src/routing_controls.rs`, called by the smoke test |
| Match driver rate changes by request ID, and allow a retry after a rejection | 493ae6e, 8e4d08d | `scripts/test_rust_driver.c` |
| The driver counts starts and stops, and never asks which client they name. It kept a list of started clients, and after two apps had overlapped it refused every rate change until the audio service restarted | f03ec92 | `scripts/test_rust_driver.c`, `verification/Control.lean` |
| The zero timestamp period is at least 10,923 frames | 7ac980c | `zero_timestamp_period_boundaries` |
| Publish settings and reports atomically, without reusing a temporary name | 9185aa2 | `save_preserves_occupied_work_names_and_publishes_hidden_destinations` |
| A document names the constant and does not repeat its number. The manuals still gave the filter and the reserve that 2655147 had replaced | 293472d, 2655147 | `scripts/check-docs.sh`, for `ARCHITECTURE.md` and `RUST_AUDIO_TEST.md` |
| Scripts source `scripts/rust-env.sh`, because a Homebrew cargo ignores the pinned version | 8382a2f | `scripts/rust-env.sh` stops on another version. `scripts/build-rust-app.sh` stops if rustc could not strip the app |

## Judgment calls that no check covers

- Test a tuning value over the full range of rates, packet sizes, clock errors and start phases, and count losses from
  the first second. Two proposals for the drift gains passed a narrower test and lost audio.
- Give each worktree its own Cargo target directory. With a shared one, Cargo can reuse a crate that another branch
  built, and a check then passes on the wrong code.
- Before you call code dead, search `crates/macos/examples` and `RUST_HAL_TEST.md`. The hardware tests use
  `loopback.rs` and `monitor.rs`.
- Before you call a behavior a defect, read the comments and tests next to it, and this table.
