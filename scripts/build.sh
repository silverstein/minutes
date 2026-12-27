#!/bin/bash
# Build everything: CLI, Tauri app, and optional production-style install (macOS only)
set -euo pipefail

if [[ "$(uname -s)" != "Darwin" ]]; then
    echo "Error: build.sh is macOS-only (requires xcrun, swiftc, codesign)."
    echo "For cross-platform CLI builds: cargo build --release -p minutes-cli"
    exit 1
fi

export CXXFLAGS="-I$(xcrun --show-sdk-path)/usr/include/c++/v1"
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-11.0}"
# engine-sherpa / vad-ort stay OPT-IN for app builds pending the #369 release
# decision. Opt-in engine-sherpa builds ship the isolated plugin and its private
# shared libraries together.
# Opt in explicitly:
#   MINUTES_BUILD_FEATURES=parakeet,metal,engine-sherpa
if [ -z "${MINUTES_BUILD_FEATURES+x}" ]; then
    MINUTES_BUILD_FEATURES="parakeet,metal"
fi

# Ensure cargo runs through rustup so rust-toolchain.toml is honored.
# Without this, a system Homebrew rustc (e.g. /opt/homebrew/bin/cargo)
# silently ignores the pin and produces local-vs-CI drift on clippy lints
# that fire only on the pinned version. PR #206's CI failure was exactly
# this: Rust 1.95 lint fired on CI, Homebrew's 1.94 ignored it locally.
#
# Detection uses `rustup which cargo` rather than a hardcoded path so
# CARGO_HOME / non-default rustup install locations work too.
RUSTUP_CARGO=""
if command -v rustup >/dev/null 2>&1; then
    RUSTUP_CARGO="$(rustup which cargo 2>/dev/null || true)"
fi
if [[ -n "$RUSTUP_CARGO" ]]; then
    RUSTUP_CARGO_DIR="$(dirname "$RUSTUP_CARGO")"
    export PATH="$RUSTUP_CARGO_DIR:$PATH"
fi
ACTIVE_CARGO="$(command -v cargo || true)"
if [[ -z "$ACTIVE_CARGO" ]]; then
    echo "Error: no cargo on PATH. Install rustup from https://rustup.rs and re-run."
    exit 1
fi
if [[ -n "$RUSTUP_CARGO" && "$ACTIVE_CARGO" != "$RUSTUP_CARGO" ]]; then
    echo "Warning: cargo at $ACTIVE_CARGO is not the rustup-managed cargo ($RUSTUP_CARGO)."
    echo "         rust-toolchain.toml may be silently ignored, causing local-vs-CI clippy drift."
    echo "         Fix: prepend rustup's bin dir to PATH in your shell, or 'brew uninstall rust' if installed via Homebrew."
fi
if [[ -z "$RUSTUP_CARGO" ]]; then
    echo "Note: rustup not found; using cargo at $ACTIVE_CARGO directly."
    echo "      rust-toolchain.toml requires rustup to be honored — install from https://rustup.rs for full reproducibility."
fi

# Code signing + notarization are optional for local source builds.
# Maintainers can export APPLE_SIGNING_IDENTITY / APPLE_API_* when they want
# cargo-tauri to produce a signed + notarized bundle.

echo "=== Building CLI (release) ==="
_build_tmp=$(mktemp)
if ! cargo build --release -p minutes-cli --features "$MINUTES_BUILD_FEATURES" 2>&1 | tee "$_build_tmp"; then
    if grep -q "library 'clang_rt\." "$_build_tmp"; then
        echo ""
        echo "  Stale ort-sys clang runtime path (Xcode/CLT upgrade detected)."
        echo "  Cleaning stale build cache and retrying..."
        rm -rf target/*/build/ort-sys-*
        cargo build --release -p minutes-cli --features "$MINUTES_BUILD_FEATURES"
    else
        rm -f "$_build_tmp"
        exit 1
    fi
fi
rm -f "$_build_tmp"

echo "=== Staging CLI as Tauri sidecar ==="
# v1: aarch64-only sidecars. x86_64 cross-compile is a v2 follow-up. The Tauri
# sidecar convention requires an arch-suffixed filename.
HOST_TARGET="$(rustc -Vv | awk '/host:/ {print $2}')"
mkdir -p tauri/src-tauri/bin
cp -f target/release/minutes "tauri/src-tauri/bin/minutes-${HOST_TARGET}"
cp -f target/release/minutes-graph-worker \
    "tauri/src-tauri/bin/minutes-graph-worker-${HOST_TARGET}"
cp -f target/release/minutes-apple-speech-worker \
    "tauri/src-tauri/bin/minutes-apple-speech-worker-${HOST_TARGET}"

echo "=== Building Tauri app ==="
# The calendar-events Swift helper is compiled and staged into
# tauri/src-tauri/resources/ by tauri/src-tauri/build.rs, and Tauri bundles it
# into Minutes.app/Contents/Resources/ automatically via tauri.conf.json.
TAURI_BUILD_ARGS=(cargo tauri build --features "$MINUTES_BUILD_FEATURES" --bundles app)
if [[ -z "${TAURI_SIGNING_PRIVATE_KEY:-}" ]]; then
    echo "  No TAURI_SIGNING_PRIVATE_KEY configured; building updater artifacts with --no-sign."
    TAURI_BUILD_ARGS+=(--no-sign)
fi
# Run from the app crate: with archive/src-tauri also present, the tauri CLI
# resolves the wrong tauri.conf.json from the repo root.
( cd "$(git rev-parse --show-toplevel)/tauri/src-tauri" && "${TAURI_BUILD_ARGS[@]}" )

echo "=== Re-signing bundled CLI sidecar with its own entitlements ==="
# The CLI sidecar needs `com.apple.security.device.audio-input` so `minutes record`
# from a terminal hits the macOS TCC mic prompt instead of silently failing. The
# outer `cargo tauri build` (with `--deep` under the hood) clobbers any nested
# entitlements, so we explicitly re-sign the sidecar AFTER the bundle is built.
#
# Ad-hoc signing fallback for OSS contributors: TCC entitlements are largely
# ignored without a Team ID, so contributor builds will still see the TCC denial
# on first terminal `minutes record`. The setup UI surfaces this when the
# running bundle is ad-hoc-signed (detected via codesign -dv).
SIGN_ID="${APPLE_SIGNING_IDENTITY:-${MINUTES_DEV_SIGNING_IDENTITY:--}}"
APP_BUNDLE="target/release/bundle/macos/Minutes.app"
# Tauri's bundler strips the target-triple suffix from externalBin names when
# copying into the .app — the on-disk filename is `minutes`, not
# `minutes-${HOST_TARGET}`. Both the package input ($HOST_TARGET file in
# tauri/src-tauri/bin/) and the bundled output (plain `minutes`) are required.
SIDECAR="${APP_BUNDLE}/Contents/MacOS/minutes"
if [[ ",$MINUTES_BUILD_FEATURES," == *,engine-sherpa,* ]]; then
    (cd crates/sherpa-plugin && cargo build --release --locked)
    for lib in libminutes_sherpa.dylib libsherpa-onnx-c-api.dylib libonnxruntime.dylib; do
        cp -f "crates/sherpa-plugin/target/release/$lib" "$APP_BUNDLE/Contents/MacOS/$lib"
        codesign --force --options runtime --sign "$SIGN_ID" "$APP_BUNDLE/Contents/MacOS/$lib"
    done
fi
if [[ ",$MINUTES_BUILD_FEATURES," == *,engine-transcribe,* ]]; then
    (cd crates/transcribe-plugin && MACOSX_DEPLOYMENT_TARGET=11.0 cargo build --release --locked)
    cp -f "crates/transcribe-plugin/target/release/libminutes_transcribe.dylib" \
        "$APP_BUNDLE/Contents/MacOS/libminutes_transcribe.dylib"
    codesign --force --options runtime --sign "$SIGN_ID" \
        "$APP_BUNDLE/Contents/MacOS/libminutes_transcribe.dylib"
    if [[ -f "crates/transcribe-plugin/target/release/default.metallib" ]]; then
        mkdir -p "$APP_BUNDLE/Contents/Resources/transcribe"
        cp -f "crates/transcribe-plugin/target/release/default.metallib" \
            "$APP_BUNDLE/Contents/Resources/transcribe/default.metallib"
    fi
fi
(cd crates/embed-worker && cargo build --release --locked)
cp -f crates/embed-worker/target/release/minutes-embed-worker "$APP_BUNDLE/Contents/MacOS/minutes-embed-worker"
codesign --force --options runtime --sign "$SIGN_ID" "$APP_BUNDLE/Contents/MacOS/minutes-embed-worker"
if [[ -f "$SIDECAR" ]]; then
    codesign --force --options runtime \
        --entitlements tauri/src-tauri/minutes-cli.entitlements \
        --sign "$SIGN_ID" \
        "$SIDECAR"
    echo "  Signed sidecar with identity: $SIGN_ID"
else
    echo "  WARNING: expected sidecar not found at $SIDECAR — skipping re-sign."
fi
./scripts/package-graph-xpc.sh \
    "$APP_BUNDLE" \
    "$SIGN_ID" \
    tauri/src-tauri/minutes-graph-worker.entitlements
echo "  Signed embedded graph XPC service with identity: $SIGN_ID"
./scripts/package-apple-speech-xpc.sh \
    "$APP_BUNDLE" \
    "$SIGN_ID" \
    tauri/src-tauri/minutes-apple-speech-worker.entitlements
echo "  Signed embedded Apple Speech XPC service with identity: $SIGN_ID"
# Re-signing nested code after the bundle was sealed invalidates the outer
# seal (#311). Re-seal once, without --deep, preserving nested entitlements.
if [[ "$SIGN_ID" == "-" ]]; then
    codesign --force --sign - "$APP_BUNDLE"
else
    codesign --force --options runtime --timestamp \
        --entitlements tauri/src-tauri/entitlements.plist \
        --sign "$SIGN_ID" \
        "$APP_BUNDLE"
fi
codesign --verify --deep --strict "$APP_BUNDLE" && echo "  Bundle seal OK"

APP_VERSION="$(python3 - <<'PY'
import json
from pathlib import Path
print(json.loads(Path("tauri/src-tauri/tauri.conf.json").read_text())["version"])
PY
)"
# Local installs treat the DMG window cosmetics as best-effort: a Finder
# AppleEvent failure must not block installing the app that was just built.
# The ${arr[@]+...} guard keeps set -u happy on the bash 3.2 macOS ships.
DMG_LAYOUT_ARGS=()
if [[ " $* " == *" --install "* ]]; then
    DMG_LAYOUT_ARGS=(--layout-best-effort)
fi
./scripts/create-branded-dmg.sh \
    --app target/release/bundle/macos/Minutes.app \
    --version "$APP_VERSION" \
    --output "target/release/bundle/dmg/Minutes_${APP_VERSION}_aarch64.dmg" \
    ${DMG_LAYOUT_ARGS[@]+"${DMG_LAYOUT_ARGS[@]}"}

echo "=== Signing + Installing CLI ==="
mkdir -p ~/.local/bin
codesign -s - -f target/release/minutes 2>/dev/null || true
# rm-then-copy gives the new binary a fresh inode. Copying OVER the existing
# file invalidates its code signature while any process (e.g. `minutes watch`)
# is still executing from it, and the kernel then SIGKILLs every new launch
# of that path (exit 137) until reinstall.
rm -f ~/.local/bin/minutes
cp target/release/minutes ~/.local/bin/minutes && echo "  Installed to ~/.local/bin/"

echo ""

# Install to /Applications if --install flag is passed
if [[ " $* " == *" --install "* ]]; then
    echo "=== Installing app to /Applications ==="
    # Never copy INTO the existing bundle: macOS App Management can deny the
    # write mid-copy and `cp -rf` leaves /Applications/Minutes.app hollowed out
    # (skeleton dir, files gone) — the app is destroyed, not just stale (#422).
    # Stage to a fresh sibling path first (App Management denial surfaces there,
    # harmlessly), then atomically swap only after the staged copy succeeds.
    STAGING="/Applications/.Minutes.app.installing.$$"
    rm -rf "$STAGING" 2>/dev/null || true
    if ! ditto target/release/bundle/macos/Minutes.app "$STAGING" 2>/tmp/minutes-install-err.$$; then
        echo "  ERROR: could not write to /Applications — the existing app was NOT touched." >&2
        sed 's/^/    /' /tmp/minutes-install-err.$$ >&2 2>/dev/null || true
        rm -rf "$STAGING" /tmp/minutes-install-err.$$ 2>/dev/null || true
        echo "  This is usually macOS App Management: grant your terminal" >&2
        echo "  System Settings → Privacy & Security → App Management, then re-run." >&2
        exit 1
    fi
    rm -f /tmp/minutes-install-err.$$ 2>/dev/null || true
    # Staged copy succeeded, so /Applications is writable — swap is now safe.
    rm -rf "/Applications/Minutes.app" 2>/dev/null || true
    mv "$STAGING" "/Applications/Minutes.app"
    echo "  Installed to /Applications/Minutes.app"
fi

echo "=== Done ==="
echo "  Build features: $MINUTES_BUILD_FEATURES"
RESOLVED="$(which minutes 2>/dev/null || true)"
if [ -n "$RESOLVED" ]; then
    echo "  CLI:  $RESOLVED — $("$RESOLVED" --version 2>&1)"
else
    echo "  CLI:  ~/.local/bin/minutes (not in PATH) — $(~/.local/bin/minutes --version 2>&1 || echo 'unknown')"
fi
if [ -n "$RESOLVED" ]; then
    RESOLVED_REAL="$(readlink -f "$RESOLVED" 2>/dev/null || echo "$RESOLVED")"
    EXPECTED_REAL="$(readlink -f "$HOME/.local/bin/minutes" 2>/dev/null || echo "$HOME/.local/bin/minutes")"
fi
if [ -n "$RESOLVED" ] && [ "$RESOLVED_REAL" != "$EXPECTED_REAL" ]; then
    echo ""
    echo "  ⚠  PATH shadowing: 'minutes' resolves to $RESOLVED"
    echo "     The build installed to ~/.local/bin/minutes but a stale binary takes priority."
    if [[ "$RESOLVED" == */homebrew/* ]] || [[ "$RESOLVED" == */Cellar/* ]]; then
        echo "     Fix: brew unlink minutes"
    elif [[ "$RESOLVED" == */.cargo/bin/* ]]; then
        echo "     Fix: cargo uninstall minutes"
    else
        echo "     Fix: rm '$RESOLVED'"
    fi
fi
echo "  App:  target/release/bundle/macos/Minutes.app"
echo ""
if [ -d "/Applications/Minutes.app" ]; then
    echo "  Relaunch: open /Applications/Minutes.app"
else
    echo "  Launch: open target/release/bundle/macos/Minutes.app"
    echo "  Install: ./scripts/build.sh --install"
fi
echo "  Dev app (stable TCC identity): ./scripts/install-dev-app.sh"
