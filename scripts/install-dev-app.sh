#!/bin/bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

export CXXFLAGS="${CXXFLAGS:-"-I$(xcrun --show-sdk-path)/usr/include/c++/v1"}"
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-11.0}"
# Match release builds where possible, so dogfooding exercises what ships.
# engine-sherpa needs cmake to build sherpa-onnx, and its builds ship the isolated
# plugin and its private shared libraries together. To choose explicitly:
#   MINUTES_BUILD_FEATURES=parakeet,metal
if [ -z "${MINUTES_BUILD_FEATURES+x}" ]; then
    if command -v cmake >/dev/null 2>&1; then
        MINUTES_BUILD_FEATURES="parakeet,metal,engine-sherpa"
    else
        MINUTES_BUILD_FEATURES="parakeet,metal"
        echo "cmake not found: building without Parakeet v3 (engine-sherpa)." >&2
    fi
fi

# Match scripts/build.sh: route cargo through rustup so rust-toolchain.toml
# is honored and we don't drift from CI's clippy/rustfmt versions. Uses
# `rustup which cargo` so CARGO_HOME / non-default rustup paths still work.
RUSTUP_CARGO=""
if command -v rustup >/dev/null 2>&1; then
    RUSTUP_CARGO="$(rustup which cargo 2>/dev/null || true)"
fi
if [[ -n "$RUSTUP_CARGO" ]]; then
    export PATH="$(dirname "$RUSTUP_CARGO"):$PATH"
fi
ACTIVE_CARGO="$(command -v cargo || true)"
if [[ -z "$ACTIVE_CARGO" ]]; then
    echo "Error: no cargo on PATH. Install rustup from https://rustup.rs and re-run."
    exit 1
fi
if [[ -n "$RUSTUP_CARGO" && "$ACTIVE_CARGO" != "$RUSTUP_CARGO" ]]; then
    echo "Warning: cargo at $ACTIVE_CARGO is not the rustup-managed cargo ($RUSTUP_CARGO); rust-toolchain.toml may be ignored."
fi

DEV_CONFIG="tauri/src-tauri/tauri.dev.conf.json"
DEV_PRODUCT_NAME="Minutes Dev"
BUILD_APP="target/release/bundle/macos/${DEV_PRODUCT_NAME}.app"
INSTALL_DIR="${INSTALL_DIR:-$HOME/Applications}"
INSTALL_APP="${INSTALL_DIR}/${DEV_PRODUCT_NAME}.app"
SIGNING_IDENTITY="${MINUTES_DEV_SIGNING_IDENTITY:-${APPLE_SIGNING_IDENTITY:-}}"
SIGN_MODE="adhoc"
DEV_BUNDLE_ID="com.useminutes.desktop.dev"
PREVIOUS_DEV_PIDS=""

installed_dev_pids() {
  local installed_executable="$INSTALL_APP/Contents/MacOS/minutes-app"
  ps -axo pid=,command= | awk -v executable="$installed_executable" '
    {
      pid = $1
      sub(/^[[:space:]]*[0-9]+[[:space:]]+/, "", $0)
      # The installed app may have development/test arguments. Match the
      # executable boundary, excluding similarly named bundles or binaries.
      if ($0 == executable || index($0, executable " ") == 1) print pid
    }
  '
}

installed_dev_work_is_active() {
  local installed_cli="$INSTALL_APP/Contents/MacOS/minutes"
  local status_json=""
  if [[ ! -x "$installed_cli" ]]; then
    return 1
  fi
  status_json="$("$installed_cli" status 2>/dev/null || true)"
  grep -Eq '"(recording|processing)"[[:space:]]*:[[:space:]]*true' <<<"$status_json"
}

stop_idle_installed_dev_app() {
  PREVIOUS_DEV_PIDS="$(installed_dev_pids)"
  if [[ -z "$PREVIOUS_DEV_PIDS" ]]; then
    return
  fi

  # A custom launch can use a different data/config root. The CLI status
  # probe below cannot establish that profile's idle state. Refuse replacement
  # until its owner has checked and quit it rather than targeting the wrong PID.
  for existing_pid in $PREVIOUS_DEV_PIDS; do
    local existing_command
    existing_command="$(ps -p "$existing_pid" -o command=)"
    if [[ "$existing_command" != "$INSTALL_APP/Contents/MacOS/minutes-app" ]]; then
      echo "Error: installed ${DEV_PRODUCT_NAME}.app PID $existing_pid has custom launch arguments; its activity profile is unverified. Check and quit that instance before installing." >&2
      exit 1
    fi
  done

  if installed_dev_work_is_active; then
    echo "Error: ${DEV_PRODUCT_NAME}.app is recording or processing. Stop active work before replacing the installed app." >&2
    exit 1
  fi

  echo "=== Stopping idle installed ${DEV_PRODUCT_NAME}.app before replacement ==="
  if ! osascript -e "tell application id \"$DEV_BUNDLE_ID\" to quit"; then
    echo "Error: could not ask the installed ${DEV_PRODUCT_NAME}.app to quit." >&2
    exit 1
  fi

  for _attempt in 1 2 3 4 5 6 7 8 9 10; do
    if [[ -z "$(installed_dev_pids)" ]]; then
      return
    fi
    sleep 1
  done

  echo "Error: the old ${DEV_PRODUCT_NAME}.app process is still running; refusing to replace its bundle." >&2
  echo "Running PID(s): $(installed_dev_pids | tr '\n' ' ')" >&2
  exit 1
}

verify_fresh_installed_dev_process() {
  local running_pids=""
  for _attempt in 1 2 3 4 5 6 7 8 9 10; do
    running_pids="$(installed_dev_pids)"
    if [[ -n "$running_pids" ]]; then
      break
    fi
    sleep 1
  done
  if [[ -z "$running_pids" ]]; then
    echo "Error: ${DEV_PRODUCT_NAME}.app did not launch after installation." >&2
    exit 1
  fi
  for running_pid in $running_pids; do
    if grep -Eq "(^|[[:space:]])${running_pid}($|[[:space:]])" <<<"$PREVIOUS_DEV_PIDS"; then
      echo "Error: stale ${DEV_PRODUCT_NAME}.app PID $running_pid survived replacement." >&2
      exit 1
    fi
    echo "Running installed app: PID $running_pid, started $(ps -o lstart= -p "$running_pid" | sed 's/^[[:space:]]*//')"
  done
}

run_with_ort_retry() {
  local _build_tmp
  _build_tmp=$(mktemp)
  if ! "$@" 2>&1 | tee "$_build_tmp"; then
    if grep -q "library 'clang_rt\." "$_build_tmp"; then
      echo ""
      echo "  Stale ort-sys clang runtime path (Xcode/CLT upgrade detected)."
      echo "  Cleaning stale build cache and retrying..."
      rm -rf target/*/build/ort-sys-*
      rm -f "$_build_tmp"
      "$@"
      return
    fi
    rm -f "$_build_tmp"
    return 1
  fi
  rm -f "$_build_tmp"
}

OPEN_AFTER_INSTALL=1
INSTALL_AFTER_BUILD=1
for arg in "$@"; do
  case "$arg" in
    --no-open)
      OPEN_AFTER_INSTALL=0
      ;;
    --target-only)
      OPEN_AFTER_INSTALL=0
      INSTALL_AFTER_BUILD=0
      ;;
    *)
      echo "Unknown option: $arg" >&2
      echo "Usage: ./scripts/install-dev-app.sh [--no-open] [--target-only]" >&2
      exit 1
      ;;
  esac
done

if [[ -n "$SIGNING_IDENTITY" ]]; then
  if ! security find-identity -v -p codesigning | grep -Fq "$SIGNING_IDENTITY"; then
    echo "Signing identity not found: $SIGNING_IDENTITY" >&2
    echo "Set MINUTES_DEV_SIGNING_IDENTITY (preferred) or APPLE_SIGNING_IDENTITY to a valid codesigning identity in your keychain." >&2
    exit 1
  fi
  SIGN_MODE="identity"
fi

echo "=== Building CLI (release) ==="
run_with_ort_retry cargo build --release -p minutes-cli --features "$MINUTES_BUILD_FEATURES"

echo "=== Staging CLI as Tauri sidecar ==="
HOST_TARGET="$(rustc -Vv | awk '/host:/ {print $2}')"
mkdir -p tauri/src-tauri/bin
cp -f target/release/minutes "tauri/src-tauri/bin/minutes-${HOST_TARGET}"
cp -f target/release/minutes-graph-worker \
  "tauri/src-tauri/bin/minutes-graph-worker-${HOST_TARGET}"
cp -f target/release/minutes-apple-speech-worker \
  "tauri/src-tauri/bin/minutes-apple-speech-worker-${HOST_TARGET}"

echo "=== Building ${DEV_PRODUCT_NAME}.app ==="
# The calendar-events Swift helper is compiled and staged into
# tauri/src-tauri/resources/ by tauri/src-tauri/build.rs, and Tauri bundles it
# into the .app automatically via tauri.conf.json.
# Built from inside the app's own package directory, not the repo root. The
# root is a virtual workspace, so cargo resolves --features against every
# member; once the Archive crates joined the workspace, `--features
# parakeet,metal` started failing with "the package 'minutes-archive-app' does
# not contain these features". Running here scopes resolution to minutes-app.
# Package-qualified syntax (minutes-app/parakeet) does not help -- cargo still
# rejects it against the other members. Outputs are unaffected: target/ is
# workspace-level, so $BUILD_APP below is still correct from the root.
(cd tauri/src-tauri && run_with_ort_retry cargo tauri build --bundles app --config "$ROOT_DIR/$DEV_CONFIG" --features "$MINUTES_BUILD_FEATURES" --no-sign)
# Match the released shared-engine layout in opt-in native dogfood builds.
if [[ ",$MINUTES_BUILD_FEATURES," == *,engine-sherpa,* ]]; then
  (cd crates/sherpa-plugin && cargo build --release --locked)
  for lib in libminutes_sherpa.dylib libsherpa-onnx-c-api.dylib libonnxruntime.dylib; do
    cp -f "crates/sherpa-plugin/target/release/$lib" "$BUILD_APP/Contents/MacOS/$lib"
    chmod 755 "$BUILD_APP/Contents/MacOS/$lib"
  done
fi
if [[ ",$MINUTES_BUILD_FEATURES," == *,engine-transcribe,* ]]; then
  (cd crates/transcribe-plugin && MACOSX_DEPLOYMENT_TARGET=11.0 cargo build --release --locked)
  cp -f "crates/transcribe-plugin/target/release/libminutes_transcribe.dylib" \
    "$BUILD_APP/Contents/MacOS/libminutes_transcribe.dylib"
  chmod 755 "$BUILD_APP/Contents/MacOS/libminutes_transcribe.dylib"
  if [[ -f "crates/transcribe-plugin/target/release/default.metallib" ]]; then
    mkdir -p "$BUILD_APP/Contents/Resources/transcribe"
    cp -f "crates/transcribe-plugin/target/release/default.metallib" \
      "$BUILD_APP/Contents/Resources/transcribe/default.metallib"
  fi
fi
# Semantic search worker: its own process with a pinned llama.cpp, found by
# the app beside its own binary. Signed below with the other nested binaries.
(cd crates/embed-worker && cargo build --release --locked)
cp -f crates/embed-worker/target/release/minutes-embed-worker "$BUILD_APP/Contents/MacOS/minutes-embed-worker"
chmod 755 "$BUILD_APP/Contents/MacOS/minutes-embed-worker"
# Inside-out signing (#311): sign every nested executable FIRST (the CLI
# sidecar with its own entitlements), then the outer bundle WITHOUT --deep.
# --deep re-signs nested code with the outer entitlements (clobbering the
# sidecar's), and any post-seal patching of nested code invalidates the
# bundle seal, so copied/downloaded apps fail Gatekeeper as "damaged".
SIDECAR_BIN="$BUILD_APP/Contents/MacOS/minutes"
MAIN_BIN="$BUILD_APP/Contents/MacOS/minutes-app"
# The call helper reads a Core Audio tap in-process (#1266), which hardened
# runtime gates on audio-input. Release bundles get the app entitlements on
# it from the Tauri bundler; give Dev the same so Dev tests what ships.
CALL_HELPER_BIN="$BUILD_APP/Contents/MacOS/system_audio_record"
# Signing the main executable also seals its containing app. Leave it for
# the final outer-bundle sign: Intel nested binaries may still be unsigned,
# and the XPC packaging steps below must patch the parent before it is sealed.
if [[ "$SIGN_MODE" == "identity" ]]; then
  echo "=== Signing nested executables (inside-out) with configured identity ==="
  while IFS= read -r nested_executable; do
    if [[ "$nested_executable" == "$MAIN_BIN" ]]; then
      continue
    fi
    if [[ "$nested_executable" == "$SIDECAR_BIN" ]]; then
      codesign --force --options runtime --timestamp \
        --entitlements tauri/src-tauri/minutes-cli.entitlements \
        --sign "$SIGNING_IDENTITY" \
        "$nested_executable"
    elif [[ "$nested_executable" == "$CALL_HELPER_BIN" ]]; then
      codesign --force --options runtime --timestamp \
        --entitlements tauri/src-tauri/entitlements.plist \
        --sign "$SIGNING_IDENTITY" \
        "$nested_executable"
    else
      codesign --force --options runtime --timestamp \
        --sign "$SIGNING_IDENTITY" \
        "$nested_executable"
    fi
  done < <(find "$BUILD_APP/Contents/MacOS" -maxdepth 1 -type f \( -perm -100 -o -perm -010 -o -perm -001 \))
  ./scripts/package-graph-xpc.sh \
    "$BUILD_APP" \
    "$SIGNING_IDENTITY" \
    tauri/src-tauri/minutes-graph-worker.entitlements
  ./scripts/package-apple-speech-xpc.sh \
    "$BUILD_APP" \
    "$SIGNING_IDENTITY" \
    tauri/src-tauri/minutes-apple-speech-worker.entitlements

  echo "=== Signing ${DEV_PRODUCT_NAME}.app (outer, no --deep) ==="
  codesign --force --options runtime --timestamp \
    --entitlements tauri/src-tauri/entitlements.plist \
    --sign "$SIGNING_IDENTITY" \
    "$BUILD_APP"
else
  echo "=== Signing ${DEV_PRODUCT_NAME}.app ad-hoc (inside-out) ==="
  echo "No MINUTES_DEV_SIGNING_IDENTITY / APPLE_SIGNING_IDENTITY configured."
  echo "Using ad-hoc signing so the app remains runnable for contributors."
  echo "TCC-sensitive features may still require re-granting permissions after rebuilds."
  while IFS= read -r nested_executable; do
    if [[ "$nested_executable" == "$MAIN_BIN" ]]; then
      continue
    fi
    if [[ "$nested_executable" == "$SIDECAR_BIN" ]]; then
      codesign --force --options runtime \
        --entitlements tauri/src-tauri/minutes-cli.entitlements \
        --sign - "$nested_executable"
    elif [[ "$nested_executable" == "$CALL_HELPER_BIN" ]]; then
      codesign --force --options runtime \
        --entitlements tauri/src-tauri/entitlements.plist \
        --sign - "$nested_executable"
    else
      codesign --force --sign - "$nested_executable"
    fi
  done < <(find "$BUILD_APP/Contents/MacOS" -maxdepth 1 -type f \( -perm -100 -o -perm -010 -o -perm -001 \))
  ./scripts/package-graph-xpc.sh \
    "$BUILD_APP" \
    - \
    tauri/src-tauri/minutes-graph-worker.entitlements
  ./scripts/package-apple-speech-xpc.sh \
    "$BUILD_APP" \
    - \
    tauri/src-tauri/minutes-apple-speech-worker.entitlements
  codesign --force --sign - "$BUILD_APP"
fi

echo "=== Verifying bundle seal (strict) ==="
codesign --verify --deep --strict "$BUILD_APP"
echo "  Seal OK"

if [[ "$INSTALL_AFTER_BUILD" == "1" ]]; then
  echo "=== Installing ${DEV_PRODUCT_NAME}.app to ${INSTALL_DIR} ==="
  mkdir -p "$INSTALL_DIR"
  stop_idle_installed_dev_app
  rm -rf "$INSTALL_APP"
  cp -rf "$BUILD_APP" "$INSTALL_APP"

  echo "=== Running native hotkey diagnostic from installed dev app ==="
  set +e
  ./scripts/diagnose-desktop-hotkey.sh "$INSTALL_APP"
  DIAG_EXIT=$?
  set -e
else
  DIAG_EXIT="skipped"
fi

echo ""
if [[ "$INSTALL_AFTER_BUILD" == "1" ]]; then
  echo "Installed app: $INSTALL_APP"
else
  echo "Built app: $BUILD_APP"
fi
echo "Bundle id: com.useminutes.desktop.dev"
echo "Build features: $MINUTES_BUILD_FEATURES"
echo "Signing mode: $SIGN_MODE"
echo "Hotkey diagnostic exit code: $DIAG_EXIT"
echo "  0 = CGEventTap started successfully"
echo "  2 = Input Monitoring / macOS identity is still blocking the hotkey"
if [[ "$INSTALL_AFTER_BUILD" == "1" ]]; then
  echo ""
  echo "For TCC-sensitive testing, launch only this installed dev app."
  echo "Avoid the repo symlink (./Minutes.app), raw target bundles, or ad-hoc builds."
fi
if [[ "$SIGN_MODE" == "adhoc" ]]; then
  echo ""
  echo "Tip: export MINUTES_DEV_SIGNING_IDENTITY to a consistent local signing identity"
  echo "if you want more stable macOS permission behavior across rebuilds."
fi

if [[ "$INSTALL_AFTER_BUILD" == "0" ]]; then
  echo ""
  echo "Target-only mode: launch $BUILD_APP directly for packaging checks."
fi

if [[ "$OPEN_AFTER_INSTALL" == "1" && "$INSTALL_AFTER_BUILD" == "1" ]]; then
  echo ""
  echo "=== Launching ${DEV_PRODUCT_NAME}.app ==="
  open -a "$INSTALL_APP"
  verify_fresh_installed_dev_process
fi
