#!/usr/bin/env bash
# Builds the miserable-proxy Rune management UI for WebAssembly (wasm32-unknown-unknown).
# Compiles crates/miserable-ui to wasm32-unknown-unknown, runs wasm-bindgen (--target web),
# copies Rune's full Inter font faces beside app.js when present, and writes an index.html
# compatible with WebGPU, WebGL2, and Rune's CPU-first fallback canvas.

set -euo pipefail

OUT_DIR="web-dist"
DEV=0
OPT=0
NO_HTML=0
LOCKED=0

usage() {
  cat <<'EOF'
Usage: build-web-ui.sh [OPTIONS]

Build the miserable-proxy Rune management UI for WebAssembly (wasm32-unknown-unknown).

Options:
  --out DIR     Output directory (default: web-dist)
  --dev         Build debug profile instead of release
  --opt         Run wasm-opt -Oz on app_bg.wasm (release builds only)
  --no-html     Do not write index.html
  --locked      Pass --locked to cargo build and cargo metadata
  -h, --help    Show this help message and exit
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --out)
      if [ "$#" -lt 2 ] || [ -z "$2" ]; then
        echo "[build-web-ui] Error: --out requires a directory argument" >&2
        exit 1
      fi
      OUT_DIR="$2"
      shift 2
      ;;
    --out=*)
      OUT_DIR="${1#*=}"
      if [ -z "$OUT_DIR" ]; then
        echo "[build-web-ui] Error: --out requires a directory argument" >&2
        exit 1
      fi
      shift
      ;;
    --dev)
      DEV=1
      shift
      ;;
    --opt)
      OPT=1
      shift
      ;;
    --no-html)
      NO_HTML=1
      shift
      ;;
    --locked)
      LOCKED=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "[build-web-ui] Error: unknown option: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
UI_MANIFEST="$REPO_ROOT/crates/miserable-ui/Cargo.toml"

if [ ! -f "$UI_MANIFEST" ]; then
  echo "[build-web-ui] Error: UI manifest not found at $UI_MANIFEST" >&2
  exit 1
fi

case "$OUT_DIR" in
  /*|[A-Za-z]:/*|[A-Za-z]:\\*)
    RESOLVED_OUT="$OUT_DIR"
    ;;
  *)
    RESOLVED_OUT="$REPO_ROOT/$OUT_DIR"
    ;;
esac

CARGO_BIN="${CARGO:-cargo}"

if ! command -v wasm-bindgen >/dev/null 2>&1; then
  echo "[build-web-ui] Error: wasm-bindgen CLI not found on PATH. Install with: cargo install wasm-bindgen-cli --version 0.2.129 --locked" >&2
  exit 1
fi

if command -v python3 >/dev/null 2>&1 && python3 -c "import json, os, sys" >/dev/null 2>&1; then
  PYTHON_BIN="python3"
elif command -v python >/dev/null 2>&1 && python -c "import json, os, sys" >/dev/null 2>&1; then
  PYTHON_BIN="python"
else
  echo "[build-web-ui] Error: working python3/python not found on PATH (required to parse cargo metadata)" >&2
  exit 1
fi

BINDGEN_CLI_VERSION="$(wasm-bindgen --version | tr -d '\r')"
echo "[build-web-ui] Using $BINDGEN_CLI_VERSION"

LOCKED_ARGS=()
if [ "$LOCKED" -eq 1 ]; then
  LOCKED_ARGS+=(--locked)
fi

if [ "$DEV" -eq 1 ]; then
  PROFILE="debug"
  echo "[build-web-ui] Building miserable-ui ($PROFILE, wasm32-unknown-unknown)..."
  "$CARGO_BIN" build \
    --manifest-path "$UI_MANIFEST" \
    --lib \
    --target wasm32-unknown-unknown \
    ${LOCKED_ARGS[@]+"${LOCKED_ARGS[@]}"}
else
  PROFILE="release"
  echo "[build-web-ui] Building miserable-ui ($PROFILE, wasm32-unknown-unknown)..."
  CARGO_PROFILE_RELEASE_OPT_LEVEL="${CARGO_PROFILE_RELEASE_OPT_LEVEL:-s}" \
  CARGO_PROFILE_RELEASE_LTO="${CARGO_PROFILE_RELEASE_LTO:-thin}" \
  CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 \
  CARGO_PROFILE_RELEASE_DEBUG=0 \
  CARGO_PROFILE_RELEASE_STRIP=debuginfo \
    "$CARGO_BIN" build \
      --manifest-path "$UI_MANIFEST" \
      --lib \
      --target wasm32-unknown-unknown \
      --release \
      ${LOCKED_ARGS[@]+"${LOCKED_ARGS[@]}"}
fi

METADATA_OUTPUT="$("$CARGO_BIN" metadata --manifest-path "$UI_MANIFEST" --format-version 1 --filter-platform wasm32-unknown-unknown ${LOCKED_ARGS[@]+"${LOCKED_ARGS[@]}"} | "$PYTHON_BIN" -c '
import json, os, sys
meta = json.load(sys.stdin)
print(meta["target_directory"].replace("\\", "/"))
rune_pkgs = [p["manifest_path"] for p in meta.get("packages", []) if p.get("name") == "rune"]
print(os.path.dirname(rune_pkgs[0].replace("\\", "/")) if rune_pkgs else "")
')"

TARGET_DIR="$(printf '%s\n' "$METADATA_OUTPUT" | sed -n '1p' | tr -d '\r')"
RUNE_PKG_DIR="$(printf '%s\n' "$METADATA_OUTPUT" | sed -n '2p' | tr -d '\r')"

if [ -z "$TARGET_DIR" ]; then
  echo "[build-web-ui] Error: failed to determine target directory from cargo metadata" >&2
  exit 1
fi

WASM_ARTIFACT="$TARGET_DIR/wasm32-unknown-unknown/$PROFILE/miserable_ui_lib.wasm"
if [ ! -f "$WASM_ARTIFACT" ]; then
  echo "[build-web-ui] Error: expected wasm artifact missing at $WASM_ARTIFACT" >&2
  exit 1
fi

mkdir -p "$RESOLVED_OUT"
STAGE_DIR="$RESOLVED_OUT/.next"
rm -rf "$STAGE_DIR"
mkdir -p "$STAGE_DIR"

BINDGEN_ARGS=(--target web --out-dir "$STAGE_DIR" --out-name app)
if [ "$DEV" -eq 0 ]; then
  BINDGEN_ARGS+=(--remove-name-section)
fi
BINDGEN_ARGS+=("$WASM_ARTIFACT")

echo "[build-web-ui] Running wasm-bindgen..."
wasm-bindgen "${BINDGEN_ARGS[@]}"

if [ "$OPT" -eq 1 ] && [ "$DEV" -eq 0 ]; then
  if ! command -v wasm-opt >/dev/null 2>&1; then
    echo "[build-web-ui] Error: --opt requested but wasm-opt was not found on PATH." >&2
    exit 1
  fi
  RAW_WASM="$STAGE_DIR/app_bg.wasm"
  OPT_WASM="$STAGE_DIR/app_bg.opt.wasm"
  echo "[build-web-ui] Running wasm-opt -Oz..."
  wasm-opt -Oz \
    --enable-bulk-memory \
    --enable-nontrapping-float-to-int \
    --enable-sign-ext \
    --enable-reference-types \
    --enable-exception-handling \
    "$RAW_WASM" -o "$OPT_WASM"
  mv -f "$OPT_WASM" "$RAW_WASM"
fi

# Copy Rune's full Inter faces beside app.js when present in the resolved rune package.
if [ -n "$RUNE_PKG_DIR" ]; then
  RUNE_WEB_ASSETS="$RUNE_PKG_DIR/assets/web"
  for face in Inter-Regular.ttf Inter-Medium.ttf Inter-SemiBold.ttf; do
    if [ -f "$RUNE_WEB_ASSETS/$face" ]; then
      cp -f "$RUNE_WEB_ASSETS/$face" "$STAGE_DIR/$face"
    fi
  done
fi

# Move staged artifacts into destination cleanly per entry.
shopt -s nullglob
for entry in "$STAGE_DIR"/*; do
  base="$(basename "$entry")"
  rm -rf "$RESOLVED_OUT/$base"
  mv -f "$entry" "$RESOLVED_OUT/$base"
done
shopt -u nullglob
rm -rf "$STAGE_DIR"

if [ "$NO_HTML" -eq 0 ]; then
  cat >"$RESOLVED_OUT/index.html" <<'EOF'
<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1,user-scalable=no,viewport-fit=cover">
<meta name="color-scheme" content="dark light">
<title>Miserable Proxy</title>
<style>
  :root { color-scheme: dark light; }
  html, body {
    margin: 0;
    width: 100%;
    height: 100%;
    overflow: hidden;
    overscroll-behavior: none;
    touch-action: none;
    background: #111317;
    color: #E8ECF2;
    font: 14px/1.5 -apple-system, BlinkMacSystemFont, "Inter", "Segoe UI", system-ui, sans-serif;
  }
  @media (prefers-color-scheme: light) {
    html, body {
      background: #F7F6F3;
      color: #14161A;
    }
  }
  #status {
    position: fixed;
    inset: 0;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 24px;
    text-align: center;
    opacity: 0.82;
  }
</style>
</head>
<body>
<div id="status">Loading Miserable Proxy&hellip;</div>
<script type="module">
import init from './app.js';
try {
    await init();
    document.querySelector('#status')?.remove();
} catch (error) {
    const el = document.querySelector('#status');
    if (el) el.textContent = 'Failed to start Miserable Proxy UI: ' + String(error);
    console.error(error);
}
</script>
</body>
</html>
EOF
fi

WASM_BYTES="$(wc -c < "$RESOLVED_OUT/app_bg.wasm" | tr -d ' ')"
echo "[build-web-ui] Done! Output: $RESOLVED_OUT (app_bg.wasm: $WASM_BYTES bytes)"
