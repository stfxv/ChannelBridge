#!/bin/bash
# Measures what the app and the driver cost while 48 kHz stereo is sent. Opens no audio device and
# asks for no permission. With the part "main thread, window open", a nearly transparent window
# shows on the screen for some seconds.
#
# Usage: bash scripts/cpu-budget.sh [seconds per run] [runs]
#
# Prints one line per part: name, share of a performance core, share of an efficiency core, both in
# percent, separated by tabs. Each number is the median of the runs. How a number came about is
# printed to standard error.
set -euo pipefail
source "$(dirname "$0")/rust-env.sh"
cd "$CHANNELBRIDGE_ROOT"
seconds="${1:-5}"
runs="${2:-3}"

# Costs of calls that this script must not make. They are estimates from live measurements of commit
# 65bb8f8 on an M2 Max with macOS 27.3.1. Its control thread used 1.5 % for about 1000 property
# calls and 10 permission requests a second. Its capture thread used 0.16 %, of which the callback
# needs 0.09 %. The driver's process used 1.4 % more than idle, for the audio work and about 220
# more property calls a second, and nobody has measured how that divides.
app_us_per_hal_call=14      # The app's side of one property read or write, on a performance core.
driver_us_per_hal_call=50   # The driver's side of it. An estimate, between 20 and 65.
driver_host_percent=0.35    # The system's own work in the driver's process while audio runs.
app_io_percent=0.10         # The system's own work in each of the app's two audio threads.

cargo build --locked --quiet --release -p channelbridge-app
cargo build --locked --quiet --release -p channelbridge-macos --example cpu_budget
target="${CARGO_TARGET_DIR:-target}/release"
results="$(mktemp -d)"
trap 'rm -rf "$results"' EXIT

on_core() {
    if [[ "$1" == efficiency ]]; then
        # Background work runs on the efficiency cores only.
        taskpolicy -c background "${@:2}"
    else
        "${@:2}"
    fi
}
# Appends what a part prints to a file for this part and core.
measure() {
    on_core "$1" "$target/examples/cpu_budget" "$2" "$seconds" >> "$results/$2.$1" 2>> "$results/log"
}
measure_window() {
    on_core "$1" "$target/channelbridge-app" --cpu-budget "$2" "$seconds" >> "$results/window-$2.$1" 2>> "$results/log"
}
# The median of one column.
median() {
    cut -f "${2:-1}" "$results/$1" | sort -g | awk '{ value[NR] = $1 } END { print value[int((NR + 1) / 2)] }'
}
# Parts of one round follow each other, so that other work on the machine disturbs all alike.
for ((run = 0; run < runs; run++)); do
    for core in performance efficiency; do
        for part in capture output resampled-output driver control permission; do
            measure "$core" "$part"
        done
        measure_window "$core" closed
        measure_window "$core" open
    done
done

line() {
    printf '%s\t%.3f\t%.3f\n' "$1" "$2" "$3"
}
sum() {
    awk "BEGIN { print $1 }"
}
callback() {
    line "$1" "$(sum "$(median "$2.performance") + $3")" "$(sum "$(median "$2.efficiency") + $3")"
}

# The counts are those on a performance core, because the system stretches the timers of background
# work. The other core needs the same calls, and answers them more slowly by the measured ratio.
reads="$(median control.performance 2)"
driver_reads="$(median control.performance 3)"
requests="$(median control.performance 4)"
questions="$(median control.performance 5)"
fast_ms="$(median permission.performance)"
slow_ms="$(median permission.efficiency)"
ratio="$(sum "$slow_ms / $fast_ms")"
turns="$(sum "$(median control.efficiency 2) / $reads")"
control_calls="$(sum "($reads + $requests) * $app_us_per_hal_call / 1e4")"
control_fast="$(sum "$(median control.performance) + $control_calls + $questions * $fast_ms / 10")"
control_slow="$(sum "$(median control.efficiency) / $turns + $control_calls * $ratio + $questions * $slow_ms / 10")"
driver_calls="$(sum "($driver_reads + $requests) * $driver_us_per_hal_call / 1e4 + $driver_host_percent")"
# A window's refreshes are stretched as well.
window() {
    local fast slow
    fast="$(median "window-$1.performance")"
    slow="$(sum "$(median "window-$1.efficiency") * $(median "window-$1.performance" 2) / $(median "window-$1.efficiency" 2)")"
    line "main thread, window $1" "$fast" "$slow"
}

callback "capture callback" capture "$app_io_percent"
callback "output callback" output "$app_io_percent"
line "control thread" "$control_fast" "$control_slow"
window closed
window open
callback "driver" driver "$driver_calls"
callback "output callback, driver without a steerable clock" resampled-output "$app_io_percent"

{
    printf '\nMeasured here: the callbacks, the control thread and the main thread. Added to them:\n'
    printf 'audio threads of the app: %s %% each for the work of the system around the callback\n' "$app_io_percent"
    printf 'control thread: %s property reads and %s clock requests per second, %s us each on a performance core\n' \
        "$reads" "$requests" "$app_us_per_hal_call"
    printf 'control thread: %s permission requests per second, measured here with %s ms and %s ms\n' \
        "$questions" "$fast_ms" "$slow_ms"
    printf 'driver: %s of these reads and the clock requests, %s us each, and %s %% for the work of the system\n' \
        "$driver_reads" "$driver_us_per_hal_call" "$driver_host_percent"
    sort "$results/log" | uniq | grep -E '^The window' || true
} >&2
