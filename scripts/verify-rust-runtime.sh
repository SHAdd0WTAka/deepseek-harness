#!/usr/bin/env bash
# Verify the Rust harness builds, passes tests, and runs without Node/Python.
set -euo pipefail
cd "$(dirname "$0")/.."

echo "== cargo build --workspace --locked"
cargo build --workspace --locked

echo "== cargo test --workspace --locked"
cargo test --workspace --locked

BIN="target/debug/dsh"
if [[ ! -x "$BIN" ]]; then
  echo "missing $BIN" >&2
  exit 1
fi

echo "== rust-only runtime probe (no node/python on PATH)"
TMP_ROOT="$(mktemp -d)"
trap 'rm -rf "$TMP_ROOT"' EXIT
mkdir -p "$TMP_ROOT/home" "$TMP_ROOT/dsh" "$TMP_ROOT/work"
env -i PATH=/usr/bin:/bin HOME="$TMP_ROOT/home" DSH_HOME="$TMP_ROOT/dsh" \
  "$BIN" --version
env -i PATH=/usr/bin:/bin HOME="$TMP_ROOT/home" DSH_HOME="$TMP_ROOT/dsh" \
  "$BIN" --profile headless --dump-config >/dev/null
env -i PATH=/usr/bin:/bin HOME="$TMP_ROOT/home" DSH_HOME="$TMP_ROOT/dsh" \
  "$BIN" --profile sdk --help >/dev/null
env -i PATH=/usr/bin:/bin HOME="$TMP_ROOT/home" DSH_HOME="$TMP_ROOT/dsh" \
  "$BIN" --profile acp --help >/dev/null

echo "== binary linkage check (no Node/Python/V8)"
if ldd "$BIN" | grep -Eiq 'node|python|v8|libjs'; then
  echo "unexpected JS/Python runtime linkage" >&2
  exit 1
fi

echo "== crate source check (runtime crates are Rust-only)"
find crates -type f \( -name '*.py' -o -name '*.ts' -o -name '*.tsx' -o -name '*.mjs' -o -name '*.cjs' \) \
  | grep -v '^$' && { echo "unexpected non-Rust source under crates/" >&2; exit 1; } || true

echo "OK: Rust harness verified"
