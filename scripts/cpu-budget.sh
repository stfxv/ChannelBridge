#!/bin/bash
# Measures what the app and the driver cost while 48 kHz stereo is sent. Opens no audio device and
# asks for no permission. With the part "main thread, window open", a nearly transparent window
# shows on the screen for some seconds. It fails if other windows cover this one or the screen is
# locked, because the system then draws nothing.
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
# A command that fails has its standard error in the log. The trap inherits that redirection.
exec 3>&2
finish() {
    local status=$?
    if [[ $status != 0 ]]; then
        cat "$results/log" >&3 || true
    fi
    rm -rf "$results"
}
trap finish EXIT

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
        for part in capture output resampled-output driver control-closed control-open permission; do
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
fast_ms="$(median permission.performance)"
slow_ms="$(median permission.efficiency)"
ratio="$(sum "$slow_ms / $fast_ms")"
# Sets `reads`, `driver_reads`, `requests` and `questions`, all per second, for a closed or open window.
counts() {
    reads="$(median "control-$1.performance" 2)"
    driver_reads="$(median "control-$1.performance" 3)"
    requests="$(median "control-$1.performance" 4)"
    questions="$(median "control-$1.performance" 5)"
}
control() {
    local reads driver_reads requests questions turns calls fast slow
    counts "$1"
    turns="$(sum "$(median "control-$1.efficiency" 2) / $reads")"
    calls="$(sum "($reads + $requests) * $app_us_per_hal_call / 1e4")"
    fast="$(sum "$(median "control-$1.performance") + $calls + $questions * $fast_ms / 10")"
    slow="$(sum "$(median "control-$1.efficiency") / $turns + $calls * $ratio + $questions * $slow_ms / 10")"
    line "control thread, window $1" "$fast" "$slow"
}
driver() {
    local reads driver_reads requests questions
    counts "$1"
    callback "driver, window $1" driver \
        "$(sum "($driver_reads + $requests) * $driver_us_per_hal_call / 1e4 + $driver_host_percent")"
}
# A window's refreshes are stretched as well.
window() {
    local fast slow
    fast="$(median "window-$1.performance")"
    slow="$(sum "$(median "window-$1.efficiency") * $(median "window-$1.performance" 2) / $(median "window-$1.efficiency" 2)")"
    line "main thread, window $1" "$fast" "$slow"
}

callback "capture callback" capture "$app_io_percent"
callback "output callback" output "$app_io_percent"
for state in closed open; do
    control "$state"
    window "$state"
    driver "$state"
done
callback "output callback, driver without a steerable clock" resampled-output "$app_io_percent"

{
    printf '\nMeasured here: the callbacks, the control thread and the main thread. Added to them:\n'
    printf 'audio threads of the app: %s %% each for the work of the system around the callback\n' "$app_io_percent"
    for state in closed open; do
        counts "$state"
        printf 'window %s: %s property reads and %s clock requests per second. Each costs %s us in the control thread\n' \
            "$state" "$reads" "$requests" "$app_us_per_hal_call"
        printf 'window %s: %s of the reads and the clock requests cost the driver %s us each\n' \
            "$state" "$driver_reads" "$driver_us_per_hal_call"
        printf 'window %s: %s permission requests per second, measured here with %s ms and %s ms\n' \
            "$state" "$questions" "$fast_ms" "$slow_ms"
    done
    printf 'driver: %s %% for the work of the system\n' "$driver_host_percent"
} >&2
