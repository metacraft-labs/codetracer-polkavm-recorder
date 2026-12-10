#!/usr/bin/env bash
# Regression test for `tests/verify-cli-convention-no-silent-skip.sh`:
# the CLI-convention verifier must check the recorder binary that Cargo
# actually built, wherever Cargo's target directory is, and must still
# fail loudly when there is no build.
#
# Cargo writes build output to the directory its configuration selects
# (`CARGO_TARGET_DIR`, `build.target-dir`, `--target-dir`), which some CI
# runners point outside the checkout. A verifier that looks for the
# binary under `<checkout>/target/debug/` then reports it missing, or
# verifies a stale binary an earlier build left there.
#
# The verifier is copied, unchanged, into scratch checkouts of a stub
# crate named `codetracer-polkavm-recorder` whose CLI output satisfies
# every assertion of the verifier. Each scratch checkout has no
# `target/` until a scenario plants one, so the result does not depend
# on what the real checkout holds (`just test` runs `cargo test` first,
# which fills `<checkout>/target/debug/`). The test needs no recorder
# build and leaves the real checkout untouched. Scenarios:
#
#   1. `CARGO_TARGET_DIR` points at an empty scratch directory: the
#      verifier passes, the build lands there, and no `target/` appears
#      in the checkout.
#   2. As 1, but a stale binary under `<checkout>/target/debug/`
#      advertises `--format`: the verifier still passes, because it runs
#      the fresh build rather than the stale binary.
#   3. `CARGO_TARGET_DIR` is unset and the checkout's
#      `.cargo/config.toml` sets `build.target-dir` outside it: the
#      verifier passes and no `target/` appears in the checkout.
#   4. The stub crate does not compile: the verifier fails.
#
# The built binary is looked for anywhere under the target directory,
# by name with or without `.exe`, so a `CARGO_BUILD_TARGET` triple
# directory or a Windows host does not fail the test falsely.
#
# Wire-up: `just test` runs this script right after the verifier, and
# `repro.nim` mirrors it as its own edge.
#
# Exit codes:
#   0  all scenarios behaved as expected
#   1  a scenario did not (the reason and the verifier's output are
#      printed to stderr)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
VERIFIER="${SCRIPT_DIR}/verify-cli-convention-no-silent-skip.sh"
BIN_NAME="codetracer-polkavm-recorder"

WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT

fail() {
  echo "FAIL: $1" >&2
  if [[ -n "${2:-}" ]]; then
    echo "----- verifier output -----" >&2
    echo "$2" >&2
    echo "---------------------------" >&2
  fi
  exit 1
}

# write_file <path>: writes stdin to <path> (bash only, no `cat`).
write_file() {
  printf '%s\n' "$(</dev/stdin)" > "$1"
}

# built_into <dir>: true when the stub's binary is anywhere under <dir>.
built_into() {
  [[ -n "$(find "$1" -type f \( -name "${BIN_NAME}" -o -name "${BIN_NAME}.exe" \) \
    -path '*/debug/*')" ]]
}

# make_checkout <dir>: a stub crate plus a copy of the verifier, laid out
# the way the verifier expects (it resolves the checkout as `tests/..`).
make_checkout() {
  local root="$1"
  mkdir -p "${root}/src" "${root}/tests"
  cp "${VERIFIER}" "${root}/tests/"
  write_file "${root}/Cargo.toml" <<'EOF'
[package]
name = "codetracer-polkavm-recorder"
version = "0.1.0"
edition = "2021"

# Keep the stub out of any workspace above the scratch directory.
[workspace]
EOF
  write_file "${root}/src/main.rs" <<'EOF'
// Stub recorder: just enough CLI surface for the convention verifier.
// Source references it greps for: CODETRACER_POLKAVM_RECORDER_OUT_DIR,
// CODETRACER_POLKAVM_RECORDER_DISABLED.
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = match args.as_slice() {
        ["--version"] => "codetracer-polkavm-recorder 0.1.0",
        [_, "--help"] => "Options:\n  --out-dir <DIR>\n  -h, --help",
        _ => concat!(
            "Usage: codetracer-polkavm-recorder <COMMAND>\n",
            "Convert a trace with `ct print`.\n",
            "Options:\n  -h, --help\n  -V, --version"
        ),
    };
    println!("{out}");
}
EOF
  ( cd "${root}" && cargo generate-lockfile --offline --quiet )
}

# run_verifier <checkout> <target-dir>: prints the verifier's output and
# returns its exit status. An empty <target-dir> unsets CARGO_TARGET_DIR.
run_verifier() {
  if [[ -n "$2" ]]; then
    CARGO_TARGET_DIR="$2" bash "$1/tests/verify-cli-convention-no-silent-skip.sh" 2>&1
  else
    ( unset CARGO_TARGET_DIR CARGO_BUILD_TARGET_DIR
      bash "$1/tests/verify-cli-convention-no-silent-skip.sh" 2>&1 )
  fi
}

# ---------------------------------------------------------------------------
# 1. Empty scratch CARGO_TARGET_DIR, no target/ in the checkout
# ---------------------------------------------------------------------------

CHECKOUT="${WORK}/clean/${BIN_NAME}"
TARGET_DIR="${WORK}/clean/cargo-target"
make_checkout "${CHECKOUT}"
mkdir -p "${TARGET_DIR}"

status=0
out="$(run_verifier "${CHECKOUT}" "${TARGET_DIR}")" || status=$?
if [[ "${status}" -ne 0 ]]; then
  fail "verifier exited ${status} with CARGO_TARGET_DIR=${TARGET_DIR}" "${out}"
fi
built_into "${TARGET_DIR}" ||
  fail "the recorder was not built into CARGO_TARGET_DIR=${TARGET_DIR}" "${out}"
[[ ! -e "${CHECKOUT}/target" ]] ||
  fail "the verifier created ${CHECKOUT}/target although CARGO_TARGET_DIR is set" "${out}"
echo "ok: verifier passes with an out-of-tree CARGO_TARGET_DIR and creates no target/"

# ---------------------------------------------------------------------------
# 2. A stale binary under <checkout>/target/debug/ is not the one verified
# ---------------------------------------------------------------------------

CHECKOUT="${WORK}/stale/${BIN_NAME}"
TARGET_DIR="${WORK}/stale/cargo-target"
make_checkout "${CHECKOUT}"
mkdir -p "${TARGET_DIR}" "${CHECKOUT}/target/debug"
write_file "${CHECKOUT}/target/debug/${BIN_NAME}" <<'EOF'
#!/usr/bin/env bash
echo "stale recorder: --format <FORMAT> (CODETRACER_FORMAT); see ct print; --help --version --out-dir"
EOF
chmod +x "${CHECKOUT}/target/debug/${BIN_NAME}"

status=0
out="$(run_verifier "${CHECKOUT}" "${TARGET_DIR}")" || status=$?
if [[ "${status}" -ne 0 ]]; then
  fail "verifier exited ${status}: it checked a stale binary instead of the build in CARGO_TARGET_DIR=${TARGET_DIR}" "${out}"
fi
echo "ok: verifier checks the fresh build, not a stale target/debug binary"

# ---------------------------------------------------------------------------
# 3. A repo-level build.target-dir, CARGO_TARGET_DIR unset
# ---------------------------------------------------------------------------

CHECKOUT="${WORK}/config/${BIN_NAME}"
TARGET_DIR="${WORK}/config/cargo-target"
make_checkout "${CHECKOUT}"
mkdir -p "${CHECKOUT}/.cargo"
# Relative to the directory holding `.cargo/`, i.e. the checkout.
write_file "${CHECKOUT}/.cargo/config.toml" <<'EOF'
[build]
target-dir = "../cargo-target"
EOF

status=0
out="$(run_verifier "${CHECKOUT}" "")" || status=$?
if [[ "${status}" -ne 0 ]]; then
  fail "verifier exited ${status} with build.target-dir = ../cargo-target in .cargo/config.toml" "${out}"
fi
built_into "${TARGET_DIR}" ||
  fail "the recorder was not built into the configured target-dir ${TARGET_DIR}" "${out}"
[[ ! -e "${CHECKOUT}/target" ]] ||
  fail "the verifier created ${CHECKOUT}/target although build.target-dir is set" "${out}"
echo "ok: verifier follows a repo-level build.target-dir and creates no target/"

# ---------------------------------------------------------------------------
# 4. A failing build still fails the verifier
# ---------------------------------------------------------------------------

CHECKOUT="${WORK}/broken/${BIN_NAME}"
TARGET_DIR="${WORK}/broken/cargo-target"
make_checkout "${CHECKOUT}"
mkdir -p "${TARGET_DIR}"
echo 'compile_error!("deliberately broken stub");' >> "${CHECKOUT}/src/main.rs"

status=0
out="$(run_verifier "${CHECKOUT}" "${TARGET_DIR}")" || status=$?
if [[ "${status}" -eq 0 ]]; then
  fail "verifier exited 0 although the recorder does not build" "${out}"
fi
echo "ok: verifier fails (exit ${status}) when the recorder does not build"

echo "verify-cli-convention-honours-cargo-target-dir: all checks passed"
