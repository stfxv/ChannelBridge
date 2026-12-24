# How ChannelBridge gets to about 1 % of one core

## Design

The virtual microphone is our own device, so its clock can follow the input, and the output callback copies samples
instead of resampling them. The control thread sleeps between turns and reads only the six properties that change
when one of the session's own devices does. The main thread draws only after a change, and nothing collects levels
while no window is on the screen.

`ARCHITECTURE.md` describes each part. The protocol gained one writable driver property, `cbck`, the wanted speed.

| Part | Before | Now |
| --- | --- | --- |
| Output callback | 193-tap interpolation of each frame | Copy, fade and gain. A shorter resampler with one row per phase stays for other drivers |
| Capture callback | Reads each channel through a lookup, tags each frame | Reads with a stride, tags each packet |
| Control thread | Wakes 50 times a second, lists every device 10 times | Wakes 10 times, reads 6 properties, lists after a difference |
| Permission | About 28 requests a second | After a notification, when the input falls silent, and every 2 s |
| Main thread | Writes every control 20 times a second | Wakes on a change and once a second, writes what differs |
| Driver | 32 bytes and several atomic operations per frame | 16 bytes per frame, one check per call |

## Expected total

`bash scripts/cpu-budget.sh 5 5`, medians:

| Part | Performance core, % | Efficiency core, % |
| --- | --- | --- |
| capture callback | 0.174 | 0.191 |
| output callback | 0.166 | 0.162 |
| control thread | 0.110 | 0.168 |
| main thread, window closed | 0.020 | 0.030 |
| main thread, window open | 1.208 | 2.071 |
| driver | 0.508 | 0.513 |
| output callback, driver without a steerable clock | 0.303 | 0.561 |

With the window closed, the first four parts and the driver add up to **0.98 % on performance cores and 1.06 % on
efficiency cores**. That is at the target, not safely below it, and it is an estimate: half of it was not measured. The old build used about 14 % live with
its window open: 6.7 + 0.16 + 3.8 + 1.5 in the app and 1.7 in the driver.

What is measured and what is not:

- **Measured here:** both callbacks with their wake-ups, the plug-in calls, the control thread without its HAL calls,
  the main thread, one permission request (0.23 to 0.29 ms, 0.4 to 0.5 ms on an efficiency core).
- **HAL calls of the app, 14 us each.** The old control thread used 1.5 %. Ten permission requests explain 0.25 %.
  The rest went to about 1000 property calls a second. That count depends on the number of devices, which I did not
  list, and assumes about eight. Now there are 58 calls a second.
- **Work of the system in the app's audio threads, 0.10 % each.** The live capture thread used 0.16 % in total, and
  its callback alone needs 0.09 % here.
- **The driver's process is the weakest number.** 8.5 s in 17 minutes with 0.25 % when idle leaves 1.67 % while audio
  runs, which is 1.42 % more than idle. That covers the audio work and 220 more property calls a second. The facts do
  not say how it divides. I assume 0.35 % for the audio work, enough for six wake-ups per cycle at 0.04 % and the
  plug-in calls, and so 50 us per call. If a call costs 20 us instead, the total is about 1.7 %. If it costs 65 us,
  the total is about 0.6 %.
- **Window open:** the screen was locked, so macOS drew nothing. The old code costs 2.0 % in the same setup and 3.8 %
  live. Expect about 2 % for the main thread, and about 3 % in total, while the window is visible.

## For the owner

Merits:

- At equal rates the listener gets the input's samples bit for bit. Before, each sample went through a filter.
- After a late callback, less audio is lost than before (`late_callbacks_silence_no_more_than_with_the_resampler`).
- With an old driver the output callback still costs a fraction of today's.

Demerits:

- **The permission check is slower in one case.** If macOS loses its notification, and the withdrawn permission does
  not silence the input, the app notices after at most 2 s instead of 0.1 s. This deviates from the rule that fault
  detection may not get slower. `PermissionWatch::LONGEST_AGE = 0` restores the old speed for 0.25 to 0.5 %.
- Receivers see a microphone whose clock differs from the nominal rate by as much as the input's does, up to
  2000 ppm. They follow any other microphone's clock in the same way.
- There are two ways to absorb the clock difference, and both need tests.
- While the control thread is blocked, the clock keeps its last speed. An error of 20 ppm uses up about one frame of
  the reserve per second at 48 kHz.
- While no window shows, the diagnostics hold no counters. The export button is in the window, so exports have them.
- `com.apple.tcc.access.changed` is not documented by Apple. If the name disappears, the 2 s remain.

## Installation, and mixed versions

The full saving needs both the new app and the new driver. A driver becomes active after a restart of the Mac.

| App | Driver | Result |
| --- | --- | --- |
| New | New | Steered clock, no resampling |
| New | 0.6.2 | `cbck` is missing, so the app resamples. The output callback costs about 0.3 to 0.55 % |
| 0.6.2 | New | The app never writes `cbck`. The clock stays nominal, as today |

The diagnostic protocol (`cbst`, version 1) and the identity (`cbid`) are unchanged. If a driver has `cbck` but its
clock clearly differs from the wanted speed for three seconds, the app resamples from there on, without a gap.

The package version is still 0.6.2. It should change with the next release, so that the two drivers can be told apart.

## Alternatives

| Idea | Why not |
| --- | --- |
| Keep resampling, with a shorter filter and one row per phase | Built as the fallback. The total stays at 1.1 to 1.5 %, and the filter gets worse if it gets much cheaper |
| Steer the clock (chosen) | The only design whose estimate is at the target |
| Resample inside the driver | Moves the cost to the other process, which counts as well |
| Aggregate device with Apple's drift correction | Changes the user's audio setup, resamples as well, and cannot be tested without devices |
| Shared memory from app to driver, without an output stream | Saves one audio thread. But the driver's process is sandboxed, and what it may share cannot be tested without an installation |
| Larger output buffer | Fewer wake-ups, but more latency |
| HAL notifications instead of reads each turn | A lost notification would hide a fault |

## Not verified

- **No real device was opened.** The HAL's own smoothing of a clock that changes speed is untested. The tests model a
  HAL that uses the last two zero timestamps. 1500 cases of 60 s lose no frame: 8 to 768 kHz, up to 1000 ppm.
- The write of `cbck` by a real app through `coreaudiod`. `cbst` takes the same way for reads.
- Every cost of the system in the list above, and so the total.
- `scripts/test.sh` passed with `work/test/rust` linked to a directory outside `~/Documents`. Without the link,
  `dsymutil` hung on this Mac when it opened a directory there, also in other worktrees. The script is unchanged.
- `--smoke`, because the rules forbid it. Unplug, replug, and sleep of the Mac with real devices.
- Drawing, and the notice that a window is covered, on an unlocked screen.
- The machine ran other jobs during all measurements, with a load of 5 to 100. Under such load some callbacks start
  50 to 200 ms late on the efficiency cores. Both the old and the new path then drop out.

First checks on a real Mac: `ps -M` for the app and the driver's process over one minute with the window closed, then
one hour of a steady tone with `output_missing_frames` at 0 and `correction_ppm` steady.
