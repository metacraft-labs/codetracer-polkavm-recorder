#!/usr/bin/env bash
# Regression test for `verify-cli-convention-no-silent-skip.sh`: the CLI
# verifier must run the recorder Cargo actually built, wherever Cargo's
# configuration puts the target directory, and must never fall back to a
# binary that happens to sit under `<checkout>/target/debug/`.
#
# The test runs the verifier with `CARGO_TARGET_DIR` pointing outside the
# checkout (a fresh scratch directory unless the caller already exports one
# outside the checkout) and checks that:
#
#   * the verifier exits 0;
#   * nothing new appears under `<checkout>/target` (the build went to the
#     configured target directory);
#   * a stale recorder at `<checkout>/target/debug/` is not what got
#     verified. When no recorder is there, the test plants a stand-in whose
#     `--help` breaks the CLI convention, so a verifier that runs it fails;
#     it removes the stand-in (and any directory it created) on exit. An
#     existing recorder there is left alone and must come out unchanged.
#
# Exit codes:
#   0  the verifier honoured CARGO_TARGET_DIR
#   1  it did not (the failing check is printed to stderr)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
VERIFIER="${SCRIPT_DIR}/verify-cli-convention-no-silent-skip.sh"
CHECKOUT_TARGET="${REPO_ROOT}/target"
STALE_BIN="${CHECKOUT_TARGET}/debug/codetracer-polkavm-recorder"

SCRATCH_TARGET=""
CREATED_TARGET_DIR=0
CREATED_DEBUG_DIR=0
PLANTED_STALE_BIN=0

cleanup() {
  if [[ "${PLANTED_STALE_BIN}" == 1 ]]; then
    rm -f -- "${STALE_BIN}"
  fi
  if [[ "${CREATED_DEBUG_DIR}" == 1 ]]; then
    rmdir -- "${CHECKOUT_TARGET}/debug" 2>/dev/null || true
  fi
  if [[ "${CREATED_TARGET_DIR}" == 1 ]]; then
    rmdir -- "${CHECKOUT_TARGET}" 2>/dev/null || true
  fi
  if [[ -n "${SCRATCH_TARGET}" ]]; then
    rm -rf -- "${SCRATCH_TARGET}"
  fi
}
trap cleanup EXIT

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

# Pick the target directory the verifier must use. A caller-provided
# CARGO_TARGET_DIR is reused (its build cache makes the run cheap), but
# only when it lies outside the checkout; otherwise use a fresh scratch dir.
if [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
  mkdir -p -- "${CARGO_TARGET_DIR}"
  TARGET_DIR="$(cd "${CARGO_TARGET_DIR}" && pwd)"
  case "${TARGET_DIR}/" in
    "${REPO_ROOT}/"*)
      fail "CARGO_TARGET_DIR=${CARGO_TARGET_DIR} is inside the checkout;" \
        "unset it or point it elsewhere so this test can tell the two apart"
      ;;
  esac
else
  SCRATCH_TARGET="$(mktemp -d "${TMPDIR:-/tmp}/polkavm-recorder-target.XXXXXX")"
  TARGET_DIR="${SCRATCH_TARGET}"
fi
echo "using CARGO_TARGET_DIR=${TARGET_DIR}"

# Record the checkout's target/ tree, then plant the stale stand-in if no
# recorder is there.
[[ -d "${CHECKOUT_TARGET}" ]] || CREATED_TARGET_DIR=1
[[ -d "${CHECKOUT_TARGET}/debug" ]] || CREATED_DEBUG_DIR=1

STALE_BIN_SUM=""
if [[ -e "${STALE_BIN}" ]]; then
  STALE_BIN_SUM="$(sha256sum -- "${STALE_BIN}")"
else
  mkdir -p -- "${CHECKOUT_TARGET}/debug"
  cat > "${STALE_BIN}" <<'EOF'
#!/bin/sh
# Stale stand-in planted by verify-cli-convention-honours-cargo-target-dir.sh.
# It breaks the CLI convention on purpose: a verifier that runs it fails.
echo "stale codetracer-polkavm-recorder --format CODETRACER_FORMAT"
EOF
  chmod +x -- "${STALE_BIN}"
  PLANTED_STALE_BIN=1
  STALE_BIN_SUM="$(sha256sum -- "${STALE_BIN}")"
fi

TREE_BEFORE="$(cd "${CHECKOUT_TARGET}" && find . | LC_ALL=C sort)"

set +e
CARGO_TARGET_DIR="${TARGET_DIR}" bash "${VERIFIER}"
STATUS=$?
set -e

[[ "${STATUS}" == 0 ]] ||
  fail "verifier exited ${STATUS} with CARGO_TARGET_DIR=${TARGET_DIR}"

TREE_AFTER="$(cd "${CHECKOUT_TARGET}" && find . | LC_ALL=C sort)"
if [[ "${TREE_BEFORE}" != "${TREE_AFTER}" ]]; then
  echo "----- new entries under ${CHECKOUT_TARGET} -----" >&2
  diff <(echo "${TREE_BEFORE}") <(echo "${TREE_AFTER}") >&2 || true
  fail "the verifier wrote under ${CHECKOUT_TARGET} instead of ${TARGET_DIR}"
fi

[[ "$(sha256sum -- "${STALE_BIN}")" == "${STALE_BIN_SUM}" ]] ||
  fail "${STALE_BIN} changed during the run"

echo "verify-cli-convention-honours-cargo-target-dir: ok"
