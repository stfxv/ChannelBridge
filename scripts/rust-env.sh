#!/bin/bash
# Select the toolchain pinned in rust-toolchain.toml, or an explicit
# RUSTUP_TOOLCHAIN, whatever cargo comes first in PATH. A Mac without cargo uses
# the isolated local bootstrap. The user's shell configuration and global
# Cargo/Rustup directories stay unchanged. RUSTUP_AUTO_INSTALL=0 (rustup 1.28.1 or
# later) keeps rustup from downloading a missing toolchain.
CHANNELBRIDGE_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")/.." && pwd)"

channelbridge_select_rust() {
    local toolchains="${RUSTUP_HOME:-$HOME/.rustup}/toolchains" bin active
    export RUSTUP_AUTO_INSTALL=0
    export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-$(sed -n 's/^channel = "\(.*\)"$/\1/p' "$CHANNELBRIDGE_ROOT/rust-toolchain.toml")}"
    for bin in "$toolchains/$RUSTUP_TOOLCHAIN/bin" "$toolchains/$RUSTUP_TOOLCHAIN-aarch64-apple-darwin/bin"; do
        # Without its own Clippy and rustfmt, cargo would run another toolchain's from PATH.
        if [[ -x "$bin/cargo" && -x "$bin/cargo-clippy" && -x "$bin/cargo-fmt" ]]; then
            export PATH="$bin:$PATH"
            # As rustup does. Without it, rust-objcopy cannot strip a release build.
            export DYLD_FALLBACK_LIBRARY_PATH="${bin%/bin}/lib:${DYLD_FALLBACK_LIBRARY_PATH:-/usr/local/lib:/usr/lib}"
            return
        fi
    done
    if ! command -v cargo >/dev/null 2>&1; then
        export CARGO_HOME="$CHANNELBRIDGE_ROOT/work/rust-bootstrap/cargo"
        export RUSTUP_HOME="$CHANNELBRIDGE_ROOT/work/rust-bootstrap/rustup"
        export PATH="$CARGO_HOME/bin:$PATH"
    fi
    active="$(rustc --version 2>&1)" || true
    if [[ "$active" != "rustc $RUSTUP_TOOLCHAIN "* ]]; then
        printf 'ChannelBridge needs Rust %s with Clippy and rustfmt. Active rustc: %s\n' "$RUSTUP_TOOLCHAIN" "$active" >&2
        printf 'Install it: rustup toolchain install %s --profile minimal --component rustfmt,clippy\n' "$RUSTUP_TOOLCHAIN" >&2
        return 1
    fi
}
channelbridge_select_rust
