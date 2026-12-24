#!/bin/bash
# The complete local gate. Only this script needs Lean; scripts/test-rust.sh does not.
set -euo pipefail
cd "$(dirname "$0")/.."
source scripts/rust-env.sh
# A renamed or deleted test must not leave a rule in AGENTS.md without its check.
enforcers="$(grep -oE '`([a-z0-9]+(_[a-z0-9]+){2,}|[A-Za-z_-]+/[A-Za-z0-9_./-]+)`' AGENTS.md | tr -d '`')"
for name in $enforcers; do
    if [[ ! -e "$name" ]] && ! grep -rqE "fn $name\(" crates; then
        printf 'AGENTS.md names a missing test or file: %s\n' "$name" >&2
        exit 1
    fi
done
rustc --version
lean_release="$(sed 's/.*://' verification/lean-toolchain)"
active_lean="$(cd verification && lean --version 2>&1)" || true
if [[ "$active_lean" != "Lean (version ${lean_release#v},"* ]]; then
    printf 'The proofs need Lean %s. Active lean: %s\n' "$lean_release" "$active_lean" >&2
    printf 'Install elan (https://github.com/leanprover/elan), then run: elan toolchain install %s\n' \
        "$(cat verification/lean-toolchain)" >&2
    exit 1
fi
printf '%s\n' "$active_lean"
mkdir -p work/test/lean
lean_output="$PWD/work/test/lean"
(
    cd verification
    lean -DwarningAsError=true Audio.lean
    lean -DwarningAsError=true Clock.lean
    lean -DwarningAsError=true -o "$lean_output/Control.olean" Control.lean
    export LEAN_PATH="$lean_output"
    lean -DwarningAsError=true Table.lean
    lean --run Table.lean > "$lean_output/lifecycle.tsv"
)
diff -u verification/lifecycle.tsv work/test/lean/lifecycle.tsv
printf 'Lean proofs hold and lifecycle.tsv matches Table.lean\n'
bash scripts/test-rust.sh
cargo test --workspace --locked --features production
cargo clippy --workspace --all-targets --locked --features production -- -D warnings
cargo run --locked --quiet -p channelbridge-app --features production -- --sleep-wake-smoke
