#!/bin/bash
# The documents must not name code that is gone, and must not repeat a number that the code owns.
set -euo pipefail
cd "$(dirname "$0")/.."
failed=0
report() {
    printf '%s\n' "$1" >&2
    failed=1
}
quoted() { grep -oE "\`$1\`" "$2" | tr -d '`' | sort -u || true; }
for document in AGENTS.md ARCHITECTURE.md RUST_AUDIO_TEST.md; do
    for name in $(quoted '[A-Za-z_-]+/[A-Za-z0-9_./-]+' "$document"); do
        [[ -e "$name" ]] || report "$document names a missing file: $name"
    done
    for name in $(quoted '[A-Z][A-Z0-9]*(_[A-Z0-9]+)*' "$document"); do
        grep -rqE "const $name\b" crates || report "$document names a missing constant: $name"
    done
    for name in $(quoted '[a-z0-9]+(_[a-z0-9]+)+' "$document"); do
        grep -rqw "$name" crates || compgen -G "crates/*/examples/$name.rs" > /dev/null ||
            report "$document names missing code: $name"
    done
done
# A renamed or deleted test must not leave a rule without its check.
for name in $(quoted '[a-z0-9]+(_[a-z0-9]+){2,}' AGENTS.md); do
    grep -rqE "fn $name\(" crates || report "AGENTS.md names a missing test: $name"
done
for document in ARCHITECTURE.md RUST_AUDIO_TEST.md; do
    numbers="$(grep -nE '[0-9] ?(ppm|ms|[Ff]rames?|フレーム|ミリ秒)|[=±][0-9]' "$document" || true)"
    [[ -z "$numbers" ]] || report "$document repeats a number. Name its constant instead:
$numbers"
done
exit "$failed"
