#!/usr/bin/env bash
# Host-side GUI tests: compiles the real apps/gui sources (canvas, widgets,
# design, text layout) for the HOST and runs golden-image + widget tests.
# Crate: tests/gui-host (its own workspace; not part of the OS build).
#
# Usage:
#   scripts/host-gui-tests.sh [extra cargo test args...]
#   UPDATE_GOLDENS=1 scripts/host-gui-tests.sh     # regenerate goldens
#   OUT=/some/dir scripts/host-gui-tests.sh        # where failing renders +
#                                                  # diff images are written
#
# Why the cd: the repo-root .cargo/config.toml forces the bare-metal
# x86_64-unknown-none target + build-std, and cargo discovers config from the
# CURRENT directory — so cargo must run from outside the repository.
# CARGO_TARGET_DIR is honoured; otherwise build output goes to a temp dir
# (stable per user, so incremental rebuilds are fast).
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MANIFEST="$REPO/tests/gui-host/Cargo.toml"

TMP_BASE="${TMPDIR:-/tmp}"
TMP_BASE="${TMP_BASE%/}"
RUN_DIR="$(mktemp -d "$TMP_BASE/mikro-gui-host.XXXXXX")"
trap 'rmdir "$RUN_DIR" 2>/dev/null || true' EXIT

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$TMP_BASE/mikro-gui-host-target-$(id -u)}"

# The repo pins nightly via rust-toolchain.toml, which is also resolved from
# the CWD; select it explicitly when rustup is available.
TOOLCHAIN=()
if command -v rustup >/dev/null 2>&1 && [ -z "${RUSTUP_TOOLCHAIN:-}" ]; then
    TOOLCHAIN=(+nightly)
fi

cd "$RUN_DIR"
echo "host-gui-tests: target dir $CARGO_TARGET_DIR" >&2
cargo ${TOOLCHAIN[@]+"${TOOLCHAIN[@]}"} test --manifest-path "$MANIFEST" "$@"
