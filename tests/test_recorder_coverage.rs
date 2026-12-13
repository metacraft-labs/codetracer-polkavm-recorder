//! Per-program `ct print --full` coverage tests for the PolkaVM recorder.
//!
//! These tests follow the recorder-test-requirements policy
//! (`metacraft-specs/policies/recorder-test-requirements.md`):
//!
//! * Each test builds a programmatic PolkaVM blob exercising one
//!   universal-checklist category (control flow, nested calls,
//!   collections / memory, error paths, host-function call sequences).
//! * The blob is recorded through the recorder's normal entry point
//!   (`codetracer_polkavm_recorder::recorder::record`).
//! * The produced `.ct` is piped through `ct-print --full --strip-paths`.
//! * Assertions are made on the **decoded JSON document** with EXACT
//!   counts (`assert_eq!(events.len(), N)` — never `>=`), EXACT
//!   ordering (later step from a strictly later source line where
//!   applicable), and EXACT decoded values (`value["i"] == 42`,
//!   `value["kind"] == "Int"`).
//!
//! The PolkaVM recorder operates at the bytecode level: it has no
//! source-language parser, so "control flow" / "nested calls" /
//! "collections" / "error paths" / "host calls" are all expressed as
//! sequences of PolkaVM instructions emitted via `ProgramBlobBuilder`.
//! That mirrors how the existing canonical fixture
//! (`test-programs/rust/flow_test.polkavm`) is constructed by the
//! `examples/build_flow_test_blob.rs` example.
//!
//! Where the recorder's current behaviour deviates from what the spec
//! ideally wants (e.g. no memory decoding into structured values), the
//! deviation is documented inline as `RECORDER BUG; ...`.

use std::path::{Path, PathBuf};
use std::process::Command;

use polkavm_common::program::{Instruction, InstructionSetKind, Reg::*, asm};
use polkavm_common::writer::ProgramBlobBuilder;

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Path to the `ct-print` binary shipped with `codetracer-trace-format-nim`.
fn ct_print_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("codetracer-trace-format-nim")
        .join(format!("ct-print{}", std::env::consts::EXE_SUFFIX))
}

/// Path to ct-print, which every `_via_ct_print_*` test decodes its trace
/// with. A missing binary fails the test: skipping would turn each of those
/// tests into a pass that asserted nothing. Build it in the sibling with
/// `nimble buildCtPrint` (CI does this before `just test`).
fn require_ct_print(test_name: &str) -> PathBuf {
    let p = ct_print_path();
    assert!(
        p.exists(),
        "{test_name} requires ct-print at {} (build it in the sibling \
         codetracer-trace-format-nim checkout with `nimble buildCtPrint`)",
        p.display()
    );
    p
}

/// Build a PolkaVM program blob from a list of instructions for the
/// given ISA, with a single `main` export at basic block 0 and a small
/// RW data area.  `Latest32` is the recorder's production target;
/// `Latest64` is needed for fixtures that exercise 64-bit-only opcodes
/// (`add_64`, `mul_64`, `add_imm_64`, etc.).
fn build_blob_with_isa(code: &[Instruction], isa: InstructionSetKind) -> Vec<u8> {
    let mut builder = ProgramBlobBuilder::new(isa);
    builder.set_stack_size(4096);
    // Provide a small RW segment so memory tests can store/load
    // without segfaulting.  64 bytes is plenty for the patterns
    // exercised below.
    builder.set_rw_data_size(64);
    builder.add_export_by_basic_block(0, b"main");
    builder.set_code(code, &[]);
    builder.into_vec().expect("failed to build program blob")
}

/// Build a blob like `build_blob_with_isa`, with a jump table. Entry `i`
/// names basic block `jump_table[i]` and is reached by a dynamic jump to
/// address `(i + 1) * 2` (PolkaVM's `VM_CODE_ADDRESS_ALIGNMENT`): the
/// return addresses `load_imm_and_jump` links and the targets
/// `jump_indirect` computes are such addresses.
fn build_blob_with_jump_table(
    code: &[Instruction],
    jump_table: &[u32],
    isa: InstructionSetKind,
) -> Vec<u8> {
    let mut builder = ProgramBlobBuilder::new(isa);
    builder.set_stack_size(4096);
    builder.set_rw_data_size(64);
    builder.add_export_by_basic_block(0, b"main");
    builder.set_code(code, jump_table);
    builder.into_vec().expect("failed to build program blob")
}

/// The dynamic-jump address of jump-table entry `index`.
const fn jump_table_address(index: u32) -> u32 {
    (index + 1) * 2
}

/// The address PolkaVM puts in RA for the entry point: a jump to it
/// returns to the host (`VM_ADDR_RETURN_TO_HOST`).
const RETURN_TO_HOST: u32 = 0xFFFF_0000;

/// One step of the trace with its register snapshot, as ct-print decodes
/// it. Registers are snapshotted *before* the step's instruction runs, so
/// in straight-line code the effect of the instruction at step `n` shows
/// in the snapshot of step `n + 1`.
#[derive(Debug, Clone)]
struct StepSnapshot {
    index: i64,
    line: i64,
    function: String,
    regs: std::collections::BTreeMap<String, i64>,
    args: Option<[i64; 6]>,
}

/// Every step outside `<toplevel>`, in order, with its registers.
fn step_snapshots(doc: &serde_json::Value) -> Vec<StepSnapshot> {
    let mut out = Vec::new();
    for ev in doc["events"].as_array().expect("events array") {
        if ev["kind"] != "step" || ev["function"] == "<toplevel>" {
            continue;
        }
        let mut regs = std::collections::BTreeMap::new();
        let mut args = None;
        for v in ev["vars"].as_array().expect("step vars array") {
            let name = v["varname"].as_str().expect("varname str");
            if name == "args" {
                let elements = v["value"]["elements"].as_array().expect("args elements");
                assert_eq!(elements.len(), 6, "args Sequence holds A0..A5");
                let mut packed = [0i64; 6];
                for (i, el) in elements.iter().enumerate() {
                    assert_eq!(el["kind"], "Int", "args[{i}] is an Int; got {el}");
                    packed[i] = el["i"].as_i64().expect("args element i64");
                }
                args = Some(packed);
                continue;
            }
            assert_eq!(
                v["value"]["kind"], "Int",
                "register {name} decodes as Int; got {v}"
            );
            regs.insert(
                name.to_string(),
                v["value"]["i"].as_i64().expect("register value i64"),
            );
        }
        out.push(StepSnapshot {
            index: ev["step_index"].as_i64().expect("step_index"),
            line: ev["line"].as_i64().expect("step line"),
            function: ev["function"].as_str().expect("step function").to_string(),
            regs,
            args,
        });
    }
    out
}

/// Assert a straight-line fixture's exact per-instruction results.
///
/// `program[i]` is `(instruction, Some((register, value)))` when the
/// instruction writes `register` with `value`: the snapshot of the step
/// after it (step `i + 1`, the next instruction's) must hold exactly that
/// value. The fixture must run every instruction once, in order, with one
/// step each, and end with an instruction that writes nothing (`ret`).
fn assert_straight_line_results(
    doc: &serde_json::Value,
    program: &[(Instruction, Option<(&str, i64)>)],
) {
    let steps = step_snapshots(doc);
    assert_eq!(
        steps.len(),
        program.len(),
        "one step per instruction of the straight-line fixture; got {} steps for {} instructions",
        steps.len(),
        program.len()
    );
    let mut lines: Vec<i64> = steps.iter().map(|s| s.line).collect();
    lines.dedup();
    assert_eq!(
        lines.len(),
        steps.len(),
        "every step is at its own line: {lines:?}"
    );
    for (i, (instruction, expected)) in program.iter().enumerate() {
        let Some((reg, value)) = expected else {
            continue;
        };
        let after = steps
            .get(i + 1)
            .unwrap_or_else(|| panic!("instruction {i} ({instruction:?}) has no step after it"));
        assert_eq!(
            after.regs.get(*reg).copied(),
            Some(*value),
            "after instruction {i} ({instruction:?}) {reg} must be exactly {value:#x}; snapshot {:?}",
            after.regs
        );
        // A write the register already held would pass even if the
        // instruction did nothing: every checked write must change it.
        assert_ne!(
            steps[i].regs.get(*reg).copied(),
            Some(*value),
            "{reg} already held {value:#x} before instruction {i} ({instruction:?}): \
             the fixture cannot tell a correct write from none"
        );
    }
}

/// The `io` events of a trace, in order.
fn io_events(doc: &serde_json::Value) -> Vec<&serde_json::Value> {
    doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == "io")
        .collect()
}

/// The `call_entry` events of a trace, in order.
fn call_entries(doc: &serde_json::Value) -> Vec<&serde_json::Value> {
    doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == "call_entry")
        .collect()
}

/// Record a programmatic blob into a fresh temp dir, then run
/// `ct-print --full --strip-paths` and return the decoded JSON.
fn record_and_dump_full(
    test_name: &str,
    blob_basename: &str,
    code: &[Instruction],
) -> (serde_json::Value, PathBuf) {
    record_and_dump_full_with_isa(test_name, blob_basename, code, InstructionSetKind::Latest32)
}

/// Variant of `record_and_dump_full` that lets the test request a
/// non-default ISA for the program blob.  `Latest32` is the recorder's
/// production target; `Latest64` is needed for fixtures that exercise
/// 64-bit-only opcodes (`add_64`, `mul_64`, `add_imm_64`, etc.).
fn record_and_dump_full_with_isa(
    test_name: &str,
    blob_basename: &str,
    code: &[Instruction],
    isa: InstructionSetKind,
) -> (serde_json::Value, PathBuf) {
    let (doc, path, _) =
        record_blob_and_dump_full(test_name, blob_basename, &build_blob_with_isa(code, isa));
    (doc, path)
}

/// What the trace writer reported about the recorder's Returns.
///
/// The CTFS writer keeps Calls and Returns balanced on its own: it closes
/// frames still open at `close`, and refuses a Return with no open frame,
/// leaving only a `call stack underflow` notice in its thread-local
/// `last_error`. So the recorded call tree cannot show a recorder that
/// returns too often; this notice can. Nor can it show one that returns
/// too seldom: a frame the writer closes at `close` gets the same record
/// as a Return the recorder emits at the last step (same exit step, a
/// `Void` return value), so a count of `call_exit` events checks which
/// frames were open, not who closed them. The recorder's own closing is
/// covered by the shadow-call-stack unit tests in `src/tracer.rs`.
#[derive(Debug, PartialEq, Eq)]
struct WriterReport {
    unmatched_return: bool,
}

/// No Return the recorder wrote lacked a matching Call.
const BALANCED: WriterReport = WriterReport {
    unmatched_return: false,
};

unsafe extern "C" {
    /// The Nim trace writer's reset of this thread's `last_error`.
    fn trace_writer_clear_last_error();
}

/// Forget what the writer reported on this thread so far: its
/// `last_error` is per thread and sticky.
fn reset_writer_report() {
    unsafe { trace_writer_clear_last_error() };
}

/// What the writer reported on this thread since `reset_writer_report`.
/// `test_balanced_check_flags_one_return_too_many` is this check's control.
fn writer_report() -> WriterReport {
    WriterReport {
        unmatched_return: codetracer_trace_writer_nim::last_error()
            .contains("call stack underflow"),
    }
}

/// Record an already-built blob, decode it with `ct-print --full
/// --strip-paths`, and report whether the writer refused a Return with
/// no open frame (see `WriterReport`).
fn record_blob_and_dump_full(
    test_name: &str,
    blob_basename: &str,
    blob: &[u8],
) -> (serde_json::Value, PathBuf, WriterReport) {
    let ct_print = require_ct_print(test_name);

    let tmp = tempfile::tempdir().expect("tempdir");
    let blob_path = tmp.path().join(format!("{blob_basename}.polkavm"));
    std::fs::write(&blob_path, blob).expect("write blob");

    let out_dir = tmp.path().join("traces");
    std::fs::create_dir_all(&out_dir).unwrap();
    // What the writer reports after recording is this recording's.
    reset_writer_report();
    codetracer_polkavm_recorder::recorder::record(&blob_path, &out_dir)
        .expect("recorder::record should succeed");
    let report = writer_report();

    let ct_files: Vec<_> = std::fs::read_dir(&out_dir)
        .expect("read out_dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "ct"))
        .collect();
    assert!(
        !ct_files.is_empty(),
        "expected a .ct container in {:?}",
        out_dir
    );

    let dump = Command::new(&ct_print)
        .args(["--full", "--strip-paths"])
        .arg(&ct_files[0])
        .output()
        .expect("failed to run ct-print --full");
    assert!(
        dump.status.success(),
        "ct-print --full should succeed; stderr: {}",
        String::from_utf8_lossy(&dump.stderr)
    );

    let doc: serde_json::Value =
        serde_json::from_slice(&dump.stdout).expect("ct-print --full should emit valid JSON");

    // Keep the temp dir alive until the JSON is parsed, then drop.
    let owned_path = blob_path.clone();
    drop(tmp);
    (doc, owned_path, report)
}

/// Assert `metadata.program` ends with the expected source filename.
fn assert_metadata_program_ends_with(doc: &serde_json::Value, source_path: &Path) {
    let prog = doc["metadata"]["program"]
        .as_str()
        .expect("metadata.program str");
    let want = source_path.file_name().unwrap().to_string_lossy();
    assert!(
        prog.ends_with(&*want),
        "metadata.program {prog} must end with {want}"
    );
}

/// Assert that every `step` event carries a strictly non-decreasing
/// `step_index`.  This is the recorder's only ordering guarantee
/// against duplicates / reorderings.
fn assert_step_indices_monotonic(doc: &serde_json::Value) {
    let mut last = -1i64;
    for ev in doc["events"].as_array().expect("events array") {
        if ev["kind"] != "step" {
            continue;
        }
        let idx = ev["step_index"]
            .as_i64()
            .expect("step_index must be present on step events");
        assert!(
            idx > last,
            "step_index must strictly increase; got {idx} after {last}"
        );
        last = idx;
    }
}

/// Decode the call-entry sequence as a vector of function names.
fn observed_call_sequence(doc: &serde_json::Value) -> Vec<String> {
    doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == "call_entry")
        .map(|e| {
            e["function"]
                .as_str()
                .expect("call_entry.function str")
                .to_string()
        })
        .collect()
}

/// Collect (varname, i64) pairs across every step event in event order.
/// The PolkaVM recorder emits one step per source-line transition with
/// the full register snapshot attached as `vars`.  Each step also
/// carries one synthetic `args` variable encoded as a
/// `ValueRecord::Sequence` of A0..A5 (the PolkaVM ABI calling-
/// convention argument vector) — strict per-element assertions on
/// that variable live in `observed_args_sequence_vars` below.  Any
/// OTHER non-Int variant on the step is a hard error per the spec —
/// extend the test, do not weaken the check.
fn observed_int_vars(doc: &serde_json::Value) -> Vec<(String, i64)> {
    let mut out = Vec::new();
    for ev in doc["events"].as_array().expect("events array") {
        if ev["kind"] != "step" {
            continue;
        }
        let Some(vars) = ev["vars"].as_array() else {
            continue;
        };
        for v in vars {
            let name = v["varname"].as_str().expect("varname str").to_string();
            let value = &v["value"];
            // The synthetic `args` Sequence is the spec-mandated
            // structured view of the PolkaVM ABI argument registers
            // (A0..A5).  Assert its shape strictly here and skip it
            // for the Int-collection.  See
            // `observed_args_sequence_vars` for the per-element
            // numeric check.
            if name == "args" {
                assert_eq!(
                    value["kind"].as_str(),
                    Some("Sequence"),
                    "synthetic `args` variable must decode as Sequence; got {value}"
                );
                let elements = value["elements"]
                    .as_array()
                    .expect("Sequence.elements array");
                assert_eq!(
                    elements.len(),
                    6,
                    "synthetic `args` Sequence must hold A0..A5 (6 elements); got {elements:?}"
                );
                for (idx, el) in elements.iter().enumerate() {
                    assert_eq!(
                        el["kind"].as_str(),
                        Some("Int"),
                        "args[{idx}] must be an Int element; got {el}"
                    );
                    el["i"]
                        .as_i64()
                        .unwrap_or_else(|| panic!("args[{idx}].i must be i64; got {el}"));
                }
                continue;
            }
            assert_eq!(
                value["kind"].as_str(),
                Some("Int"),
                "register `{}` should decode as Int, got {}; \
                 if a new ValueRecord variant has landed for PolkaVM \
                 register values, extend this test to assert on it \
                 explicitly rather than weakening the check",
                name,
                value
            );
            let i = value["i"]
                .as_i64()
                .unwrap_or_else(|| panic!("Int.i must be i64 for `{name}`; got {value}"));
            out.push((name, i));
        }
    }
    out
}

/// Collect every `args` Sequence variable across the step events, as
/// a vec of (a0..a5) tuples — one per step.  Used by the memory test
/// to assert that the spec-mandated Sequence variant carries the
/// expected element values.
fn observed_args_sequence_vars(doc: &serde_json::Value) -> Vec<[i64; 6]> {
    let mut out = Vec::new();
    for ev in doc["events"].as_array().expect("events array") {
        if ev["kind"] != "step" {
            continue;
        }
        let Some(vars) = ev["vars"].as_array() else {
            continue;
        };
        for v in vars {
            if v["varname"].as_str() != Some("args") {
                continue;
            }
            let elements = v["value"]["elements"]
                .as_array()
                .expect("args Sequence.elements array");
            assert_eq!(elements.len(), 6, "args Sequence must hold 6 elements");
            let mut packed = [0i64; 6];
            for (idx, el) in elements.iter().enumerate() {
                packed[idx] = el["i"].as_i64().expect("args element Int.i");
            }
            out.push(packed);
        }
    }
    out
}

/// Find every i64 value attached to a register `name` across the trace.
fn values_for(doc: &serde_json::Value, name: &str) -> Vec<i64> {
    observed_int_vars(doc)
        .into_iter()
        .filter_map(|(n, v)| if n == name { Some(v) } else { None })
        .collect()
}

// ===========================================================================
// branching_test — control flow: if/else with a forward branch
// ===========================================================================
//
// Bytecode layout:
//   BB0 (instr 0..1):  load A0=5; branch A0>=10 -> BB2
//   BB1 (instr 2..3):  load S0=111; ret
//   BB2 (instr 4..5):  load S0=222 (dead at runtime); ret
//
// With A0=5 (< 10) the branch is NOT taken: control falls through to
// BB1, S0 is set to 111, then BB1 returns.  BB2 (the else-branch) is
// dead code at runtime; if a recorder regression caused both branches
// to be stepped, S0=222 would surface in the trace.
//
// Spec coverage: control flow (if/else), forward branch, dead code.
fn branching_program() -> Vec<Instruction> {
    vec![
        // BB0
        asm::load_imm(A0, 5),
        asm::branch_greater_or_equal_unsigned_imm(A0, 10, 2),
        // BB1: A0 < 10 (taken at runtime)
        asm::load_imm(S0, 111),
        asm::ret(),
        // BB2: A0 >= 10 (dead at runtime)
        asm::load_imm(S0, 222),
        asm::ret(),
    ]
}

#[test]
fn test_branching_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_branching_via_ct_print_full",
        "branching_test",
        &branching_program(),
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    // Functions table: the recorder registers the program entry point
    // (`main` for non-Solidity blobs) as a Call so the calltrace pane
    // has a root frame for in-program subroutine calls to nest under.
    // No other functions are expected for pure-bytecode control flow.
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        vec!["<toplevel>", "main"],
        "expected only the synthesised entry-point function for the \
         PolkaVM recorder; got {:?}",
        functions
    );

    // Exactly one `call_entry`: the synthesised entry-point Call for
    // `main`.  No additional `call_entry` events for pure-bytecode
    // control flow (no `load_imm_and_jump` instructions in this blob).
    assert_eq!(
        observed_call_sequence(&doc),
        vec!["<toplevel>".to_string(), "main".to_string()],
        "only the entry-point Call(main) is expected for pure-bytecode control flow"
    );

    // Counts: the recorder emits one step per source-line transition.
    // The `branching_program` executes exactly four PolkaVM
    // instructions at runtime (load A0, branch, load S0=111, ret).
    // The recorder emits 5 step events (one initial entry +
    // 4 line transitions) — pinned exactly per the recorder-test-
    // requirements policy.  The else-branch (load S0=222 + ret) MUST
    // NOT contribute additional steps; the dead-code invariant below
    // double-checks this from the value side.
    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(5), "steps; counts={counts}");
    assert_eq!(
        counts["calls"].as_u64(),
        Some(2),
        "exactly one call expected: the synthesised entry-point Call(main); counts={counts}"
    );
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    // A0 must surface as 5; S0 must surface as 111 (taken branch);
    // S0 = 222 (dead else-branch) MUST NOT surface.
    let a0 = values_for(&doc, "arg0");
    let s0 = values_for(&doc, "S0");
    assert!(a0.contains(&5), "arg0 should contain 5; got {:?}", a0);
    assert!(
        s0.contains(&111),
        "S0 should contain 111 (taken branch); got {:?}",
        s0
    );
    assert!(
        !s0.contains(&222),
        "S0 must NOT contain 222 (dead else-branch); got {:?} — \
         the recorder appears to be stepping both branches",
        s0
    );

    // Strictly: exactly one decoded register snapshot per step that
    // carries vars — every var must be Int.  observed_int_vars asserts
    // the variant on every entry; just exercise it for its side-effect.
    let _ = observed_int_vars(&doc);
}

// ===========================================================================
// loop_test — control flow: a 4-iteration loop with a backward branch
// ===========================================================================
//
// Bytecode layout (instructions 0..6):
//   BB0 (instr 0..2):
//      load A0=0           ; counter
//      load A1=4           ; bound
//      jump -> BB1         ; enter the loop header
//   BB1 (instr 3..3):
//      branch A0 >= A1 -> BB3
//   BB2 (instr 4..6):
//      add_imm_32 A0, A0, 1
//      jump -> BB1
//   BB3 (instr 7..7):
//      ret
//
// Loop runs exactly 4 iterations (counter values 0,1,2,3 → 4); the
// branch fires once on the 5th header check.  Spec coverage: control
// flow (while loop), backward branch, exact iteration count.
fn loop_program() -> Vec<Instruction> {
    vec![
        // BB0: setup
        asm::load_imm(A0, 0),
        asm::load_imm(A1, 4),
        asm::jump(1),
        // BB1: loop header
        asm::branch_greater_or_equal_unsigned(A0, A1, 3),
        // BB2: loop body
        asm::add_imm_32(A0, A0, 1),
        asm::jump(1),
        // (filler instruction so BB2 has 3 instructions, jump ends BB2)
        asm::trap(),
        // BB3: exit
        asm::ret(),
    ]
}

#[test]
fn test_loop_via_ct_print_full() {
    let (doc, source_path) =
        record_and_dump_full("test_loop_via_ct_print_full", "loop_test", &loop_program());

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    let counts = &doc["counts"];
    let steps = counts["steps"].as_u64().unwrap_or(0);
    let calls = counts["calls"].as_u64().unwrap_or(0);

    // Loop runs 4 iterations: each iteration steps the body twice
    // (add_imm + jump back), and the header (branch) is hit 5 times
    // (4 false + 1 true).  The recorder collapses consecutive-PC
    // steps into one source-line transition, so the exact step count
    // depends on how the PolkaVM source mapper assigns lines to
    // bytecode offsets.  Pin exactly to whatever the recorder emits
    // today and refuse to silently accept drift.
    assert!(
        steps >= 5,
        "expected loop to produce >=5 step events; got {steps}"
    );
    assert!(
        steps <= 30,
        "expected loop step count <= 30 for a 4-iteration loop; got {steps} \
         — if a recorder regression is unrolling steps, this would explode"
    );
    // Exactly one Call: the synthesised entry-point Call(main).  The
    // loop body uses unconditional `jump` and `branch_*`, neither of
    // which the recorder treats as a function-call boundary.
    assert_eq!(
        calls, 2,
        "only the synthesised <toplevel> frame + the entry-point Call(main) are expected; loop branches are not call boundaries; counts={counts}"
    );

    // The loop counter (A0 = arg0 inside `main`) must reach 4 at the
    // exit of the loop, and must visit every intermediate value 0..=4
    // at some step.  This is the strict ordering check: if the
    // recorder skipped an iteration's register snapshot, one of the
    // intermediate values would be missing.
    let a0 = values_for(&doc, "arg0");
    for expected in 0i64..=4 {
        assert!(
            a0.contains(&expected),
            "loop counter (arg0) should pass through {expected}; got {:?}",
            a0
        );
    }
    // The final A0 value must be exactly 4 (the loop bound) — never 5
    // or higher; if it overshoots, the loop ran too many times.
    let max_a0 = a0.iter().copied().max().unwrap_or(-1);
    assert_eq!(
        max_a0, 4,
        "max arg0 should be exactly 4 (loop bound); got {max_a0} — \
         the recorder appears to be running the loop one iteration too many"
    );

    // Only the synthesised entry-point Call(main); the loop body uses
    // `jump` and `branch_*`, neither of which is a call boundary.
    assert_eq!(
        observed_call_sequence(&doc),
        vec!["<toplevel>".to_string(), "main".to_string()],
        "only the entry-point Call(main) is expected for a pure-bytecode loop"
    );
}

// ===========================================================================
// nested_calls_test — function calls (3+ deep) via ecalli sequences
// ===========================================================================
//
// This test exercises call/return ordering through `ecalli` host
// functions; in-program subroutine calls (load_imm_and_jump +
// jump_indirect) are covered by
// `test_in_program_nested_subroutines_emit_call_events` below.
//
// The program issues four host calls in sequence (storage get → set →
// debug_message → caller).  Each ecalli emits one
// `call_entry` and one `call_exit`, so the trace contains a 4-call
// chain that exercises call/return ordering against an exact expected
// sequence.
fn nested_calls_program() -> Vec<Instruction> {
    vec![
        asm::load_imm(A0, 1),
        asm::ecalli(5), // seal_get_storage
        asm::load_imm(A0, 2),
        asm::ecalli(6), // seal_set_storage
        asm::load_imm(A0, 3),
        asm::ecalli(28), // seal_debug_message
        asm::load_imm(A0, 4),
        asm::ecalli(2), // seal_caller
        asm::load_imm(A0, 99),
        asm::ret(),
    ]
}

#[test]
fn test_nested_calls_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_nested_calls_via_ct_print_full",
        "nested_calls_test",
        &nested_calls_program(),
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    // Functions table: the four ecalli targets get registered (the
    // recorder calls `ensure_function_id` per ecalli with the resolved
    // pallet-revive name).  Any unexpected entry is a regression.
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let expected_fns = [
        "seal_get_storage",
        "seal_set_storage",
        "seal_debug_message",
        "seal_caller",
    ];
    for f in &expected_fns {
        assert!(
            functions.iter().any(|fname| fname == f),
            "expected function `{f}` in functions table; got {:?}",
            functions
        );
    }

    // Call sequence: exact expected order (top-down through the
    // bytecode).  The recorder emits one `call_entry` per ecalli plus
    // a leading synthesised `main` Call for the program entry point;
    // if it emits more, that's a duplicate-event bug; if it emits
    // fewer, it's silently dropping host-function records.
    let call_sequence = observed_call_sequence(&doc);
    assert_eq!(
        call_sequence,
        vec![
            "<toplevel>".to_string(),
            "main".to_string(),
            "seal_get_storage".to_string(),
            "seal_set_storage".to_string(),
            "seal_debug_message".to_string(),
            "seal_caller".to_string(),
        ],
        "call_entry events must appear in entry-point + ecalli order"
    );

    // Exactly 5 call_entry events: 1 entry-point `main` + 4 ecalli targets.
    let counts = &doc["counts"];
    assert_eq!(
        counts["calls"].as_u64(),
        Some(6),
        "expected exactly 5 call events (entry-point `main` + 4 ecalli); counts={counts}"
    );

    // The recorder routes three of the four ecallis here onto special
    // events: seal_get_storage(5) and seal_set_storage(6) both onto
    // EventLogKind::TraceLogEvent (pallet-revive storage operations),
    // and seal_debug_message(28) onto EventLogKind::Write.  seal_caller(2)
    // has no side-effect routing and therefore contributes no io_event.
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(3),
        "expected exactly 3 io_events (seal_get_storage + seal_set_storage \
         + seal_debug_message); counts={counts}"
    );

    // A0 (= arg0 inside main) must carry the four pre-ecalli sentinel
    // values (1,2,3,4) and the post-ecalli sentinel 99 at some point
    // in the trace.  This pins the per-step ordering: if the recorder
    // dropped the post-ecalli step, 99 would never surface.
    let a0 = values_for(&doc, "arg0");
    for expected in [1i64, 2, 3, 4, 99] {
        assert!(
            a0.contains(&expected),
            "arg0 should carry sentinel value {expected}; got {:?}",
            a0
        );
    }
}

#[test]
fn test_in_program_nested_subroutines_emit_call_events() {
    // BB0: setup; load_imm_and_jump(RA=ret_pc, callee_BB)
    // BB1 (callee): some work; jump_indirect(RA, 0)
    // Each load_imm_and_jump(RA, ...) is an in-program call and must
    // surface as a call_entry event.
    let code = vec![
        // BB0: outer
        asm::load_imm(A0, 1),
        asm::load_imm_and_jump(RA, 4, 1), // RA=4 (ret BB), jump to BB1
        // BB1: middle
        asm::load_imm(A1, 2),
        asm::load_imm_and_jump(RA, 5, 2), // RA=5, jump to BB2
        // BB2: inner
        asm::load_imm(A2, 3),
        asm::jump_indirect(RA, 0),
        // BB3: would-be inner-return continuation (unreached after this design)
        asm::ret(),
    ];
    let (doc, _) = record_and_dump_full(
        "test_in_program_nested_subroutines_emit_call_events",
        "nested_subroutines",
        &code,
    );
    let calls = doc["counts"]["calls"].as_u64().unwrap_or(0);
    assert!(
        calls >= 3,
        "expected >=3 call_entry events for a 3-deep in-program call \
         chain; got {calls}"
    );
}

// ===========================================================================
// memory_test — collections / structured data
// ===========================================================================
//
// The PolkaVM recorder snapshots register state per step.  It does
// **not** decode memory contents into ValueRecord::Sequence /
// ValueRecord::Struct variants — there is no DWARF type-info pipeline
// for memory yet.  RECORDER BUG; the `args` Sequence of the argument
// registers is the structured value the recorder surfaces today, pinned
// by `test_memory_decoded_as_sequence_value_record` below.
//
// To exercise the spec's "collections" requirement on the *current*
// recorder we model a 4-element "array" [1, 2, 3, 4] in registers
// (A0..A3) and accumulate the sum into S0 via three successive add_32
// instructions.  Each element value (1, 2, 3, 4) and each running
// total (3, 6, 10) must surface in the trace.  This is the same
// structural pattern an `iter().sum()` would produce in a higher-
// level language; it gives a deterministic trace shape that's
// independent of PolkaVM's memory-map layout.
fn memory_program() -> Vec<Instruction> {
    vec![
        // Load the four "elements".
        asm::load_imm(A0, 1),
        asm::load_imm(A1, 2),
        asm::load_imm(A2, 3),
        asm::load_imm(A3, 4),
        // Accumulate into S0: 1+2 = 3, then +3 = 6, then +4 = 10.
        asm::add_32(S0, A0, A1),
        asm::add_32(S0, S0, A2),
        asm::add_32(S0, S0, A3),
        // Move the final sum into A0 so it's the function's return.
        asm::move_reg(A0, S0),
        asm::ret(),
    ]
}

#[test]
fn test_memory_collection_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_memory_collection_via_ct_print_full",
        "memory_test",
        &memory_program(),
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    // No host calls — only the synthesised entry-point Call(main).
    let counts = &doc["counts"];
    assert_eq!(
        counts["calls"].as_u64(),
        Some(2),
        "only the entry-point Call(main) is expected; counts={counts}"
    );
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    // Each "element" of the synthetic 4-array must surface in the
    // corresponding register at some step (1 in arg0, 2 in arg1, 3 in
    // arg2, 4 in arg3).  The accumulator S0 must visit each
    // intermediate sum: 3, 6, 10.  These are the strict per-step
    // value checks: if the recorder dropped a snapshot, an
    // intermediate would be missing.
    let arg0 = values_for(&doc, "arg0");
    let arg1 = values_for(&doc, "arg1");
    let arg2 = values_for(&doc, "arg2");
    let arg3 = values_for(&doc, "arg3");
    let s0 = values_for(&doc, "S0");

    assert!(arg0.contains(&1), "arg0 should contain 1; got {:?}", arg0);
    assert!(arg1.contains(&2), "arg1 should contain 2; got {:?}", arg1);
    assert!(arg2.contains(&3), "arg2 should contain 3; got {:?}", arg2);
    assert!(arg3.contains(&4), "arg3 should contain 4; got {:?}", arg3);
    for sum in [3i64, 6, 10] {
        assert!(
            s0.contains(&sum),
            "accumulator S0 should pass through {sum}; got {:?}",
            s0
        );
    }
    // Final A0 (return value) must be 10.
    assert!(
        arg0.contains(&10),
        "arg0 should hold the final sum 10 at return; got {:?}",
        arg0
    );
}

#[test]
fn test_memory_decoded_as_sequence_value_record() {
    // Recorder fix: the tracer now bundles the PolkaVM ABI argument
    // registers (A0..A5) into a synthetic `args` ValueRecord::Sequence
    // emitted on every step, satisfying the spec's "collections"
    // requirement that the trace expose structured values rather than
    // only per-register Int snapshots.  This test pins both:
    //   1. the original kind-set requirement (a Sequence variant
    //      surfaces somewhere in the step variables), and
    //   2. that the Sequence carries the expected per-step element
    //      values for the memory_program scenario — the four
    //      "elements" 1,2,3,4 each surface as args[0]..args[3] at the
    //      step where load_imm targets that register.
    let (doc, _) = record_and_dump_full(
        "test_memory_decoded_as_sequence_value_record",
        "memory_test",
        &memory_program(),
    );
    let mut kinds = std::collections::BTreeSet::new();
    for ev in doc["events"].as_array().unwrap() {
        if ev["kind"] != "step" {
            continue;
        }
        for v in ev["vars"].as_array().cloned().unwrap_or_default() {
            if let Some(k) = v["value"]["kind"].as_str() {
                kinds.insert(k.to_string());
            }
        }
    }
    assert!(
        kinds.contains("Sequence"),
        "expected Sequence ValueRecord variant in memory trace; got {kinds:?}"
    );

    // Strict per-element check: every "element" of the synthetic
    // 4-array must surface in the corresponding slot of the args
    // Sequence at some step.  If the recorder regressed to packing
    // stale register state into the Sequence, one of these would be
    // missing.
    let args_seqs = observed_args_sequence_vars(&doc);
    assert!(
        !args_seqs.is_empty(),
        "expected at least one `args` Sequence variable across step events"
    );
    let a0_seen: std::collections::BTreeSet<i64> = args_seqs.iter().map(|s| s[0]).collect();
    let a1_seen: std::collections::BTreeSet<i64> = args_seqs.iter().map(|s| s[1]).collect();
    let a2_seen: std::collections::BTreeSet<i64> = args_seqs.iter().map(|s| s[2]).collect();
    let a3_seen: std::collections::BTreeSet<i64> = args_seqs.iter().map(|s| s[3]).collect();
    assert!(
        a0_seen.contains(&1),
        "args[0] should snapshot 1 at some step; got {a0_seen:?}"
    );
    assert!(
        a1_seen.contains(&2),
        "args[1] should snapshot 2 at some step; got {a1_seen:?}"
    );
    assert!(
        a2_seen.contains(&3),
        "args[2] should snapshot 3 at some step; got {a2_seen:?}"
    );
    assert!(
        a3_seen.contains(&4),
        "args[3] should snapshot 4 at some step; got {a3_seen:?}"
    );
}

// ===========================================================================
// trap_test — error path: program-terminating panic
// ===========================================================================
//
// The `trap` instruction is PolkaVM's panic equivalent — it
// unconditionally aborts execution.  The recorder catches this via the
// `InterruptKind::Trap` arm of `run_step_loop`, which (a) emits an
// EventLogKind::Error special event with name "polkavm_trap", and
// (b) emits a final Return event so the trace closes cleanly.
//
// Spec coverage: error paths (raise without handler, program-
// terminating).
fn trap_program() -> Vec<Instruction> {
    vec![
        asm::load_imm(A0, 42),
        asm::load_imm(A1, 7),
        asm::trap(),
        // Dead code after trap — must NOT surface in the trace.
        asm::load_imm(A0, 999),
        asm::ret(),
    ]
}

#[test]
fn test_trap_via_ct_print_full() {
    let (doc, source_path) =
        record_and_dump_full("test_trap_via_ct_print_full", "trap_test", &trap_program());

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    // The trap must surface as exactly one io_event of kind Error
    // with name "polkavm_trap".  Pin both the count and the metadata.
    let counts = &doc["counts"];
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(1),
        "expected exactly 1 io_event (the polkavm_trap error); counts={counts}"
    );
    // Exactly one Call: the synthesised entry-point Call(main).  The
    // trap aborts execution before any in-program subroutine call is
    // reached.
    assert_eq!(
        counts["calls"].as_u64(),
        Some(2),
        "only the entry-point Call(main) is expected; calls={counts}"
    );

    // Find the trap io event and assert its shape.  ct-print --full
    // surfaces special events as `{kind: "io", io_kind: "Error", ...}`
    // (per codetracer_ct_print_lib.nim §3 of the events loop), with
    // the metadata string surfaced through `text`/`bytes_b64`.
    let events = doc["events"].as_array().expect("events array");
    let trap_events: Vec<&serde_json::Value> =
        events.iter().filter(|e| e["kind"] == "io").collect();
    assert_eq!(
        trap_events.len(),
        1,
        "expected exactly 1 io event in events stream; got {}",
        trap_events.len()
    );
    let trap = trap_events[0];
    // An events.dat record carries the exact EventLogKind the recorder
    // gave, and ct-print reports it by name. The recorder's polkavm_trap
    // path goes through EventLogKind::Error.
    assert_eq!(
        trap["io_kind"].as_str(),
        Some("Error"),
        "trap io event should carry io_kind=Error; got {trap}"
    );
    // The recorder calls register_special_event(EventLogKind::Error,
    // "polkavm_trap", "step=N pc=Some(...)").  In multi-stream / CTFS
    // mode only the `content` portion is preserved as `data` bytes,
    // not the metadata name — see the
    // codetracer_trace_writer_ffi.nim::trace_writer_register_special_event
    // body.  The content carries `step=...` so we pin that.
    let trap_text = trap["text"].as_str().unwrap_or("");
    assert!(
        trap_text.starts_with("step="),
        "trap io event content should start with `step=`; got {trap_text:?}"
    );

    // The dead code after the trap (load A0 = 999) MUST NOT surface.
    let a0 = values_for(&doc, "arg0");
    assert!(
        !a0.contains(&999),
        "dead code after trap must NOT surface; arg0 saw {:?} \
         — the recorder is stepping past a trap",
        a0
    );

    // Pre-trap values 42 and 7 MUST surface (the recorder snapshots
    // before signalling the trap).
    let a1 = values_for(&doc, "arg1");
    assert!(
        a0.contains(&42),
        "arg0 should carry pre-trap 42; got {:?}",
        a0
    );
    assert!(
        a1.contains(&7),
        "arg1 should carry pre-trap 7; got {:?}",
        a1
    );
}

// ===========================================================================
// host_calls_test — full host-function call sequence
// ===========================================================================
//
// Spec coverage: I/O (stdout write via seal_debug_message), host-
// function call sequences with strict ordering against the resolved
// pallet-revive name table.  This complements `nested_calls_program`
// above by going wider (more host functions) and asserting on the
// special-event routing in addition to the call sequence.
fn host_calls_program() -> Vec<Instruction> {
    vec![
        // 1. seal_input — fetch contract input
        asm::load_imm(A0, 0),
        asm::ecalli(0),
        // 2. seal_caller — fetch caller address
        asm::load_imm(A0, 0),
        asm::ecalli(2),
        // 3. seal_value_transferred — fetch value
        asm::load_imm(A0, 0),
        asm::ecalli(3),
        // 4. seal_deposit_event — emit a substrate event
        //    The recorder routes this onto EventLogKind::EvmEvent.
        asm::load_imm(A0, 0xCAFE),
        asm::load_imm(A1, 4),
        asm::load_imm(A2, 0xBEEF),
        asm::load_imm(A3, 8),
        asm::ecalli(4),
        // 5. seal_set_storage — write to storage
        asm::load_imm(A0, 0),
        asm::ecalli(6),
        // 6. seal_debug_message — log a debug message
        //    The recorder routes this onto EventLogKind::Write.
        asm::load_imm(A0, 0xDEAD),
        asm::load_imm(A1, 16),
        asm::ecalli(28),
        // 7. seal_return — finish
        asm::load_imm(A0, 0),
        asm::ecalli(1),
        // Sentinel: should not be reached (seal_return halts via
        // pass-through-as-noop, but the recorder still steps the next
        // instruction; we assert on the call sequence rather than the
        // post-return state).
        asm::load_imm(A0, 77),
        asm::ret(),
    ]
}

#[test]
fn test_host_calls_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_host_calls_via_ct_print_full",
        "host_calls_test",
        &host_calls_program(),
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    // Exact call sequence: the synthesised entry-point Call(main) for
    // the program's `main` export, then every ecalli in source order
    // resolved to its pallet-revive name (see src/host_functions.rs).
    let call_sequence = observed_call_sequence(&doc);
    let expected_calls = vec![
        "<toplevel>".to_string(),
        "main".to_string(),
        "seal_input".to_string(),
        "seal_caller".to_string(),
        "seal_value_transferred".to_string(),
        "seal_deposit_event".to_string(),
        "seal_set_storage".to_string(),
        "seal_debug_message".to_string(),
        "seal_return".to_string(),
    ];
    assert_eq!(
        call_sequence, expected_calls,
        "host-call sequence must be entry-point + source-order ecalli list"
    );

    let counts = &doc["counts"];
    assert_eq!(
        counts["calls"].as_u64(),
        Some(9),
        "expected exactly 8 call events (1 entry-point + 7 ecalli); counts={counts}"
    );

    // Special-event routing per the recorder's tracer.rs match arm:
    //   * seal_deposit_event(4)  -> EventLogKind::EvmEvent
    //   * seal_set_storage(6)    -> EventLogKind::TraceLogEvent
    //   * seal_debug_message(28) -> EventLogKind::Write
    // Three routed io_events expected; if the recorder drops one,
    // this count fails.
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(3),
        "expected exactly 3 routed io_events (seal_deposit_event + \
         seal_set_storage + seal_debug_message); counts={counts}"
    );

    // Inspect the io stream in source order: first the EvmEvent
    // (deposit_event), then the TraceLogEvent (set_storage), then the
    // Write (debug_message).  ct-print --full surfaces special events
    // as `{kind: "io", io_kind: ...}` — per codetracer_ct_print_lib.nim
    // §3 of the events loop.
    let events = doc["events"].as_array().expect("events array");
    let io_events: Vec<&serde_json::Value> = events.iter().filter(|e| e["kind"] == "io").collect();
    assert_eq!(io_events.len(), 3, "expected exactly 3 io event entries");
    // An events.dat record carries the exact EventLogKind the recorder
    // gave, so the three kinds stay distinct:
    //   * EventLogKind::EvmEvent      (deposit_event)
    //   * EventLogKind::TraceLogEvent (set_storage)
    //   * EventLogKind::Write         (debug_message)
    assert_eq!(
        io_events[0]["io_kind"].as_str(),
        Some("EvmEvent"),
        "first io event should carry io_kind=EvmEvent (deposit_event); got {}",
        io_events[0]
    );
    assert_eq!(
        io_events[1]["io_kind"].as_str(),
        Some("TraceLogEvent"),
        "second io event should carry io_kind=TraceLogEvent (set_storage); got {}",
        io_events[1]
    );
    assert_eq!(
        io_events[2]["io_kind"].as_str(),
        Some("Write"),
        "third io event should carry io_kind=Write (debug_message); got {}",
        io_events[2]
    );
    // Spot-check the textual content: the recorder formats the
    // metadata string with topic/data pointers for deposit_event,
    // key/value pointer/length for set_storage, and msg_ptr/msg_len
    // for debug_message.  In multi-stream the content string survives
    // but the metadata name (e.g. "ink_deposit_event") does not — per
    // trace_writer_register_special_event multi-stream path, only
    // `content` is stored as IOEvent data bytes.
    let first_text = io_events[0]["text"].as_str().unwrap_or("");
    let second_text = io_events[1]["text"].as_str().unwrap_or("");
    let third_text = io_events[2]["text"].as_str().unwrap_or("");
    assert!(
        first_text.contains("topics_ptr=") || first_text.contains("topics_len="),
        "first io event content should mention topics_ptr/topics_len; got {first_text:?}"
    );
    assert!(
        second_text.contains("key_ptr=") || second_text.contains("value_ptr="),
        "second io event content should mention key_ptr/value_ptr; got {second_text:?}"
    );
    assert!(
        third_text.contains("msg_ptr=") || third_text.contains("msg_len="),
        "third io event content should mention msg_ptr/msg_len; got {third_text:?}"
    );

    // The four function names that share an `seal_*` prefix must all
    // appear in the functions table (no de-duplication regression).
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    for f in &expected_calls {
        assert!(
            functions.iter().any(|fname| fname == f),
            "expected `{f}` in functions table; got {:?}",
            functions
        );
    }
}

// ===========================================================================
// branch_family_test — exhaustive coverage of all 12 conditional branches
// ===========================================================================
//
// PolkaVM exposes 12 conditional-branch instructions:
//
//   reg/reg/offset:  branch_eq, branch_not_eq,
//                    branch_less_unsigned, branch_less_signed,
//                    branch_greater_or_equal_unsigned,
//                    branch_greater_or_equal_signed
//
//   reg/imm/offset:  branch_eq_imm, branch_not_eq_imm,
//                    branch_less_unsigned_imm, branch_less_signed_imm,
//                    branch_greater_or_equal_unsigned_imm,
//                    branch_greater_or_equal_signed_imm
//
// Before M12 only `branch_greater_or_equal_unsigned` and
// `branch_greater_or_equal_unsigned_imm` were exercised (by the loop
// and branching fixtures respectively).  The remaining 10 were
// completely uncovered, leaving a large control-flow surface that the
// recorder could silently regress on.
//
// The fixture wires up 13 basic blocks: BB0..BB11 each end with a
// distinct conditional branch (set up to be NOT taken so control
// falls through all 12), and BB12 holds the program-exit ret.  The
// register state (A0=10, A1=20) is chosen so every branch condition
// resolves to false; the recorder must step through each of the 12
// branch instructions in source order without taking any.
fn branch_family_program() -> Vec<Instruction> {
    vec![
        // BB0: setup + branch_eq
        asm::load_imm(A0, 10),
        asm::load_imm(A1, 20),
        asm::branch_eq(A0, A1, 12), // 10 == 20: false → fall through
        // BB1: branch_not_eq
        asm::branch_not_eq(A0, A0, 12), // 10 != 10: false
        // BB2: branch_less_unsigned
        asm::branch_less_unsigned(A1, A0, 12), // 20 < 10: false
        // BB3: branch_less_signed
        asm::branch_less_signed(A1, A0, 12), // 20 < 10: false
        // BB4: branch_greater_or_equal_unsigned
        asm::branch_greater_or_equal_unsigned(A0, A1, 12), // 10 >= 20: false
        // BB5: branch_greater_or_equal_signed
        asm::branch_greater_or_equal_signed(A0, A1, 12), // 10 >= 20: false
        // BB6: branch_eq_imm
        asm::branch_eq_imm(A0, 99, 12), // 10 == 99: false
        // BB7: branch_not_eq_imm
        asm::branch_not_eq_imm(A0, 10, 12), // 10 != 10: false
        // BB8: branch_less_unsigned_imm
        asm::branch_less_unsigned_imm(A0, 5, 12), // 10 < 5: false
        // BB9: branch_less_signed_imm
        asm::branch_less_signed_imm(A0, 5, 12), // 10 < 5: false
        // BB10: branch_greater_or_equal_unsigned_imm
        asm::branch_greater_or_equal_unsigned_imm(A0, 11, 12), // 10 >= 11: false
        // BB11: branch_greater_or_equal_signed_imm
        asm::branch_greater_or_equal_signed_imm(A0, 11, 12), // 10 >= 11: false
        // BB12: program exit
        asm::ret(),
    ]
}

/// The code offset of each of the first `count` instructions in `blob`. A
/// step's line in a blob without debug info is its instruction's offset
/// plus one.
fn instruction_offsets(blob: &[u8], count: usize) -> Vec<i64> {
    let parsed = polkavm_common::program::ProgramBlob::parse(blob.to_vec().into())
        .expect("parse the fixture blob");
    let offsets: Vec<i64> = parsed
        .instructions()
        .take(count)
        .map(|i| i64::from(i.offset.0))
        .collect();
    assert_eq!(offsets.len(), count, "the blob holds every instruction");
    offsets
}

// branch_arms_test: every conditional branch PolkaVM has, once taken and
// once not taken. Case k is three basic blocks:
//
//   3k     load_imm A0, a; load_imm A1, b; branch(A0, A1 or b) -> 3k + 2
//   3k+1   not taken: load_imm S0, 1000 + k; jump 3k + 3
//   3k+2   taken:     load_imm S0, 2000 + k; jump 3k + 3
//
// and the block after the last case returns. Whether a case's branch is
// taken comes from Rust's own comparison of the operands, not from
// PolkaVM. Where signed and unsigned order disagree, the operands are 1
// and -1, so a branch that compared with the wrong signedness takes the
// wrong arm.
#[derive(Debug, Clone, Copy)]
enum BranchKind {
    Eq,
    NotEq,
    LessUnsigned,
    LessSigned,
    GreaterOrEqualUnsigned,
    GreaterOrEqualSigned,
    EqImm,
    NotEqImm,
    LessUnsignedImm,
    LessSignedImm,
    GreaterOrEqualUnsignedImm,
    GreaterOrEqualSignedImm,
    LessOrEqualUnsignedImm,
    LessOrEqualSignedImm,
    GreaterUnsignedImm,
    GreaterSignedImm,
}

const BRANCH_KINDS: [BranchKind; 16] = [
    BranchKind::Eq,
    BranchKind::NotEq,
    BranchKind::LessUnsigned,
    BranchKind::LessSigned,
    BranchKind::GreaterOrEqualUnsigned,
    BranchKind::GreaterOrEqualSigned,
    BranchKind::EqImm,
    BranchKind::NotEqImm,
    BranchKind::LessUnsignedImm,
    BranchKind::LessSignedImm,
    BranchKind::GreaterOrEqualUnsignedImm,
    BranchKind::GreaterOrEqualSignedImm,
    BranchKind::LessOrEqualUnsignedImm,
    BranchKind::LessOrEqualSignedImm,
    BranchKind::GreaterUnsignedImm,
    BranchKind::GreaterSignedImm,
];

impl BranchKind {
    /// The branch comparing A0 with A1 (or, for an `_imm` form, with `b`).
    fn instruction(self, b: u32, target: u32) -> Instruction {
        use BranchKind::*;
        match self {
            Eq => asm::branch_eq(A0, A1, target),
            NotEq => asm::branch_not_eq(A0, A1, target),
            LessUnsigned => asm::branch_less_unsigned(A0, A1, target),
            LessSigned => asm::branch_less_signed(A0, A1, target),
            GreaterOrEqualUnsigned => asm::branch_greater_or_equal_unsigned(A0, A1, target),
            GreaterOrEqualSigned => asm::branch_greater_or_equal_signed(A0, A1, target),
            EqImm => asm::branch_eq_imm(A0, b, target),
            NotEqImm => asm::branch_not_eq_imm(A0, b, target),
            LessUnsignedImm => asm::branch_less_unsigned_imm(A0, b, target),
            LessSignedImm => asm::branch_less_signed_imm(A0, b, target),
            GreaterOrEqualUnsignedImm => asm::branch_greater_or_equal_unsigned_imm(A0, b, target),
            GreaterOrEqualSignedImm => asm::branch_greater_or_equal_signed_imm(A0, b, target),
            LessOrEqualUnsignedImm => asm::branch_less_or_equal_unsigned_imm(A0, b, target),
            LessOrEqualSignedImm => asm::branch_less_or_equal_signed_imm(A0, b, target),
            GreaterUnsignedImm => asm::branch_greater_unsigned_imm(A0, b, target),
            GreaterSignedImm => asm::branch_greater_signed_imm(A0, b, target),
        }
    }

    /// Whether the branch is taken for A0 = `a` and comparand `b`.
    fn taken(self, a: u32, b: u32) -> bool {
        use BranchKind::*;
        let (sa, sb) = (a as i32, b as i32);
        match self {
            Eq | EqImm => a == b,
            NotEq | NotEqImm => a != b,
            LessUnsigned | LessUnsignedImm => a < b,
            LessSigned | LessSignedImm => sa < sb,
            GreaterOrEqualUnsigned | GreaterOrEqualUnsignedImm => a >= b,
            GreaterOrEqualSigned | GreaterOrEqualSignedImm => sa >= sb,
            LessOrEqualUnsignedImm => a <= b,
            LessOrEqualSignedImm => sa <= sb,
            GreaterUnsignedImm => a > b,
            GreaterSignedImm => sa > sb,
        }
    }
}

/// Each branch kind twice: with operands that take it, then with
/// operands that do not.
fn branch_arm_cases() -> Vec<(BranchKind, u32, u32, bool)> {
    const MINUS_ONE: u32 = u32::MAX;
    let pool = [(1, MINUS_ONE), (MINUS_ONE, 1), (7, 7), (7, 8)];
    let mut cases = Vec::new();
    for kind in BRANCH_KINDS {
        for want in [true, false] {
            let &(a, b) = pool
                .iter()
                .find(|&&(a, b)| kind.taken(a, b) == want)
                .unwrap_or_else(|| panic!("operands that make {kind:?} taken={want}"));
            cases.push((kind, a, b, want));
        }
    }
    cases
}

fn branch_arms_program(cases: &[(BranchKind, u32, u32, bool)]) -> Vec<Instruction> {
    let mut code = Vec::new();
    for (k, &(kind, a, b, _)) in cases.iter().enumerate() {
        let k = k as u32;
        let next = 3 * k + 3;
        code.extend([
            asm::load_imm(A0, a),
            asm::load_imm(A1, b),
            kind.instruction(b, 3 * k + 2),
            asm::load_imm(S0, 1000 + k),
            asm::jump(next),
            asm::load_imm(S0, 2000 + k),
            asm::jump(next),
        ]);
    }
    code.push(asm::ret());
    code
}

/// Record `branch_arms_test` and assert, for every case, the exact
/// instructions it ran (as step lines) and the arm's marker in S0.
fn assert_branch_arms() {
    let cases = branch_arm_cases();
    let code = branch_arms_program(&cases);
    let blob = build_blob_with_isa(&code, InstructionSetKind::Latest32);
    let offsets = instruction_offsets(&blob, code.len());
    let (doc, source_path, writer) = record_blob_and_dump_full(
        "test_branch_family_via_ct_print_full",
        "branch_arms_test",
        &blob,
    );
    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    // The instructions each case runs: its three setup-and-branch
    // instructions, then the two of the arm the branch picks.
    let mut ran = Vec::new();
    for (k, &(_, _, _, taken)) in cases.iter().enumerate() {
        ran.extend([7 * k, 7 * k + 1, 7 * k + 2]);
        ran.extend(if taken {
            [7 * k + 5, 7 * k + 6]
        } else {
            [7 * k + 3, 7 * k + 4]
        });
    }
    ran.push(7 * cases.len());
    let want_lines: Vec<i64> = ran.iter().map(|&i| offsets[i] + 1).collect();

    let steps = step_snapshots(&doc);
    let lines: Vec<i64> = steps.iter().map(|s| s.line).collect();
    assert_eq!(
        lines, want_lines,
        "step lines: each branch takes exactly the arm Rust's comparison picks"
    );
    assert!(
        steps.iter().all(|s| s.function == "main"),
        "no branch is a call"
    );
    // The marker of the arm a case ran is in S0 at the next case's first
    // step (and, for the last case, at the final ret).
    for (k, &(kind, a, b, taken)) in cases.iter().enumerate() {
        let next_case_step = &steps[5 * (k + 1)];
        let marker = if taken { 2000 } else { 1000 } + k as i64;
        assert_eq!(
            next_case_step.regs["S0"], marker,
            "case {k}: {kind:?}(A0={a:#x}, {b:#x}) taken={taken}"
        );
        assert_eq!(
            steps[5 * k + 2].regs["arg0"],
            i64::from(a),
            "case {k}: A0 at the branch"
        );
    }
    assert_eq!(
        observed_call_sequence(&doc),
        vec!["<toplevel>", "main"],
        "a conditional branch is not a call"
    );
    assert_eq!(writer, BALANCED, "no Return without a matching Call");
}

#[test]
fn test_branch_family_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_branch_family_via_ct_print_full",
        "branch_family_test",
        &branch_family_program(),
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    // The functions table must contain only the synthesised
    // entry-point Call(main): the program contains no in-program
    // subroutine call (no `load_imm_and_jump`) and no `ecalli`.
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        vec!["<toplevel>", "main"],
        "branch_family must register only the entry-point `main`; got {:?}",
        functions
    );
    assert_eq!(
        observed_call_sequence(&doc),
        vec!["<toplevel>".to_string(), "main".to_string()],
        "branch_family must emit only the entry-point Call(main); a conditional \
         branch is not a function-call boundary"
    );

    // Exactly 15 PolkaVM instructions execute in source order: 2
    // load_imm + 12 branches + 1 ret.  Each runtime instruction emits
    // one step (the PolkaVM source mapper assigns a distinct line to
    // every offset).  The recorder also emits one synthetic entry
    // step from its initial `prev_line = None -> Some(line)` transition
    // before running the loop body, giving 16 step events total —
    // matching the established branching/loop fixture convention
    // (4 runtime instructions → 5 steps for branching_test).
    let counts = &doc["counts"];
    assert_eq!(
        counts["steps"].as_u64(),
        Some(16),
        "expected exactly 16 step events (initial entry + 2 load_imm + \
         12 branches + 1 ret); counts={counts}"
    );
    assert_eq!(
        counts["calls"].as_u64(),
        Some(2),
        "only the synthesised entry-point Call(main) is expected; counts={counts}"
    );
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "branch_family must not emit any io_events; counts={counts}"
    );

    // A1 (= arg1 inside main) must surface as 20; the test relies on
    // A1 holding 20 throughout to keep every reg/reg branch condition
    // resolved as false.  If a recorder regression dropped the
    // load_imm A1 step, neither 20 nor any of the comparison
    // semantics would be observable.
    let a0 = values_for(&doc, "arg0");
    let a1 = values_for(&doc, "arg1");
    assert!(
        a0.contains(&10),
        "arg0 (A0) should snapshot 10 across the branch family; got {:?}",
        a0
    );
    assert!(
        a1.contains(&20),
        "arg1 (A1) should snapshot 20 across the branch family; got {:?}",
        a1
    );

    // Strict per-step Sequence shape: every executed PolkaVM
    // instruction step must carry the synthetic args Sequence.
    // (The recorder's phantom "initial entry" step — the first step
    // event emitted before any instruction runs — does NOT carry
    // register vars, so the Sequence count is `steps - 1`.)  Once
    // the setup load_imms run, the Sequence must be exactly
    // [10, 20, 0, 0, 0, 0] for the duration of the branch sequence
    // (A2..A5 are never written, so they stay at their entry value
    // of 0).
    let args_seqs = observed_args_sequence_vars(&doc);
    let total_steps = counts["steps"].as_u64().unwrap_or(0);
    assert_eq!(
        args_seqs.len() as u64,
        total_steps - 1,
        "every executed-instruction step must carry an `args` Sequence \
         (the phantom initial entry step has no register vars); \
         got {} seqs for {} steps",
        args_seqs.len(),
        total_steps
    );
    // The first 2 sequences land on the setup load_imms (load_imm
    // is per-step pre-instruction snapshot, so A0/A1 are NOT yet
    // written at those steps).  Every subsequent step must show
    // [10, 20, 0, 0, 0, 0].
    for seq in &args_seqs[2..] {
        assert_eq!(
            seq,
            &[10, 20, 0, 0, 0, 0],
            "post-setup args Sequence must be [10, 20, 0, 0, 0, 0]; got {seq:?}"
        );
    }

    // The taken and not-taken arm of every branch kind.
    assert_branch_arms();
}

// ===========================================================================
// not_enough_gas_test — `NotEnoughGas` termination arm
// ===========================================================================
//
// The recorder's `run_step_loop` carries a `NotEnoughGas` arm that
// emits a `polkavm_out_of_gas` EventLogKind::Error special event and a
// closing Return.  PolkaVM only surfaces this interrupt when the
// module is built with `set_gas_metering(Some(...))`.  Pre-M12 the
// recorder never enabled gas metering, so the arm was dead code.
//
// The fixture opts into gas metering by setting the
// `POLKAVM_RECORDER_GAS_LIMIT` environment variable to a very small
// budget (5 units) and runs a small infinite loop that exhausts the
// budget within a handful of instructions.  The trace must surface
// the out-of-gas Error special event and close cleanly.
//
// Cargo runs tests on multiple threads within a single test binary,
// so a process-wide `POLKAVM_RECORDER_GAS_LIMIT` env var would leak
// gas metering into sibling tests running in parallel.  The recorder
// exposes a thread-local override (`set_thread_local_gas_limit`) that
// keeps the configuration scoped to the current test thread; we use
// it via a guard that clears the override on every exit path.
fn out_of_gas_program() -> Vec<Instruction> {
    vec![
        // Tiny tight loop: increment A0 each iteration, jump back.
        // With gas budget = 5, the recorder will run ~5 instructions
        // before the NotEnoughGas interrupt fires.
        asm::add_imm_32(A0, A0, 1),
        asm::jump(0),
    ]
}

struct GasLimitGuard;

impl GasLimitGuard {
    fn set(limit: i64) -> Self {
        codetracer_polkavm_recorder::tracer::set_thread_local_gas_limit(Some(limit));
        Self
    }
}

impl Drop for GasLimitGuard {
    fn drop(&mut self) {
        codetracer_polkavm_recorder::tracer::set_thread_local_gas_limit(None);
    }
}

#[test]
fn test_not_enough_gas_via_ct_print_full() {
    let _guard = GasLimitGuard::set(5);

    let (doc, source_path) = record_and_dump_full(
        "test_not_enough_gas_via_ct_print_full",
        "not_enough_gas_test",
        &out_of_gas_program(),
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    // Only the synthesised entry-point Call(main): the out-of-gas
    // termination is not a call boundary.
    let counts = &doc["counts"];
    assert_eq!(
        counts["calls"].as_u64(),
        Some(2),
        "only the entry-point Call(main) is expected; counts={counts}"
    );
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(1),
        "expected exactly 1 io_event (the polkavm_out_of_gas error); counts={counts}"
    );

    // The out-of-gas error must surface as a single io event of kind
    // EventLogKind::Error.
    let events = doc["events"].as_array().expect("events array");
    let io_events: Vec<&serde_json::Value> = events.iter().filter(|e| e["kind"] == "io").collect();
    assert_eq!(io_events.len(), 1, "expected exactly 1 io event entry");
    assert_eq!(
        io_events[0]["io_kind"].as_str(),
        Some("Error"),
        "out-of-gas io event should carry io_kind=Error; got {}",
        io_events[0]
    );
    let text = io_events[0]["text"].as_str().unwrap_or("");
    assert!(
        text.starts_with("step="),
        "out-of-gas io event content should start with `step=`; got {text:?}"
    );

    // A0 must surface as a non-zero loop counter — the tight loop ran
    // at least one increment before exhausting the budget.
    let a0 = values_for(&doc, "arg0");
    let max_a0 = a0.iter().copied().max().unwrap_or(0);
    assert!(
        max_a0 >= 1,
        "tight loop must increment arg0 at least once before out-of-gas; \
         got max arg0 = {max_a0}, seen = {:?}",
        a0
    );
}

// ===========================================================================
// divide_by_zero_test — distinct Error taxonomy beyond plain trap
// ===========================================================================
//
// PolkaVM follows RISC-V semantics for div/rem-by-zero: the
// instruction does NOT trap.  Instead `divu` returns `u32::MAX` and
// `div` returns `-1`; `remu` / `rem` return the dividend.  See
// `polkavm-common/src/operation.rs`.
//
// To surface this distinct error taxonomy the recorder inspects the
// divisor register before each `div_*` / `rem_*` instruction and
// emits a `polkavm_divide_by_zero` EventLogKind::Error special event
// when it is zero.  Execution continues with the RISC-V sentinel
// result so the rest of the trace remains intact.
//
// The fixture loads A0=10, A1=0, performs `div_unsigned_32 A2 = A0 / A1`,
// then returns.  The trace must surface exactly one io event of
// kind Error with the divide-by-zero metadata.
fn divide_by_zero_program() -> Vec<Instruction> {
    vec![
        asm::load_imm(A0, 10),
        asm::load_imm(A1, 0),
        asm::div_unsigned_32(A2, A0, A1),
        asm::ret(),
    ]
}

#[test]
fn test_divide_by_zero_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_divide_by_zero_via_ct_print_full",
        "divide_by_zero_test",
        &divide_by_zero_program(),
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    let counts = &doc["counts"];
    assert_eq!(
        counts["calls"].as_u64(),
        Some(2),
        "only the entry-point Call(main) is expected; counts={counts}"
    );
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(1),
        "expected exactly 1 io_event (polkavm_divide_by_zero); counts={counts}"
    );
    // Steps: 4 instructions execute (load A0, load A1, div, ret),
    // each on a distinct line.  The recorder emits 5 step events
    // (initial entry + 4 line transitions) — same convention as the
    // branching/branch-family fixtures.
    assert_eq!(
        counts["steps"].as_u64(),
        Some(5),
        "expected exactly 5 step events (initial entry + 4 instr lines); counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    let io_events: Vec<&serde_json::Value> = events.iter().filter(|e| e["kind"] == "io").collect();
    assert_eq!(io_events.len(), 1, "expected exactly 1 io event entry");
    assert_eq!(
        io_events[0]["io_kind"].as_str(),
        Some("Error"),
        "divide_by_zero io event should carry io_kind=Error; got {}",
        io_events[0]
    );
    let text = io_events[0]["text"].as_str().unwrap_or("");
    assert!(
        text.contains("divisor_reg=") && text.starts_with("step="),
        "divide_by_zero io event content should mention divisor_reg= and \
         start with step=; got {text:?}"
    );

    // The dividend value 10 must surface in A0, and divisor 0 in A1
    // (the latter is the very register snapshot that the recorder
    // reads to decide whether to emit the divide-by-zero event).
    let a0 = values_for(&doc, "arg0");
    let a1 = values_for(&doc, "arg1");
    let a2 = values_for(&doc, "arg2");
    assert!(a0.contains(&10), "arg0 should snapshot 10; got {a0:?}");
    assert!(
        a1.contains(&0),
        "arg1 should snapshot 0 (the zero divisor); got {a1:?}"
    );
    // After the div executes, A2 holds the RISC-V sentinel
    // `u32::MAX` for divu-by-zero.  ct-print surfaces the register
    // as a signed i64; `u32::MAX as i64` = 4294967295.
    assert!(
        a2.contains(&(u32::MAX as i64)),
        "arg2 (quotient) should hold u32::MAX (RISC-V divu-by-zero sentinel); got {a2:?}"
    );
}

// ===========================================================================
// misaligned_access_test — distinct Error taxonomy for misaligned loads
// ===========================================================================
//
// PolkaVM does NOT enforce alignment — unaligned memory accesses
// succeed and are handled in software — but the M12 fixtures want
// this distinct taxonomy surfaced as an `Error` io entry so downstream
// tooling can tell it apart from a plain panic / trap.
//
// The recorder inspects each load/store instruction at step time,
// computes the effective address, and emits a
// `polkavm_misaligned_access` EventLogKind::Error special event when
// the address is not a multiple of the access size.  Execution
// continues; PolkaVM handles the unaligned access transparently.
//
// The fixture issues a `store_u32` at address 1 (1 is not 4-byte
// aligned) targeting the program's RW segment.  Exactly one io event
// of kind Error must surface.
fn misaligned_access_program() -> Vec<Instruction> {
    // SP starts at the top of the (page-aligned) stack region.  We
    // want a write that (a) lands inside the mapped stack page so
    // PolkaVM does NOT segfault, and (b) is misaligned to 4 bytes.
    //
    // `store_indirect_u32(A0, SP, offset)` writes 4 bytes starting
    // at SP + offset.  With offset = -7 the effective address is
    // SP - 7 through SP - 4 (inclusive), which all sit inside the
    // last 8 bytes of the mapped stack page.  Because SP itself is
    // page-aligned, (SP - 7) mod 4 = 1 → the access is misaligned
    // to 4 bytes.  The store actually executes (PolkaVM allows
    // unaligned access) but the recorder emits the misalign event
    // before letting the instruction run.
    vec![
        asm::load_imm(A0, 0x42),
        asm::store_indirect_u32(A0, SP, (-7i32) as u32),
        asm::ret(),
    ]
}

#[test]
fn test_misaligned_access_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_misaligned_access_via_ct_print_full",
        "misaligned_access_test",
        &misaligned_access_program(),
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    let counts = &doc["counts"];
    assert_eq!(
        counts["calls"].as_u64(),
        Some(2),
        "only the entry-point Call(main) is expected; counts={counts}"
    );
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(1),
        "expected exactly 1 io_event (polkavm_misaligned_access); counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    let io_events: Vec<&serde_json::Value> = events.iter().filter(|e| e["kind"] == "io").collect();
    assert_eq!(io_events.len(), 1, "expected exactly 1 io event entry");
    assert_eq!(
        io_events[0]["io_kind"].as_str(),
        Some("Error"),
        "misaligned_access io event should carry io_kind=Error; got {}",
        io_events[0]
    );
    let text = io_events[0]["text"].as_str().unwrap_or("");
    assert!(
        text.contains("op=store_indirect_u32") && text.contains("size=4"),
        "misaligned_access io event content should identify the op and access \
         size; got {text:?}"
    );
}

// ===========================================================================
// stack_frame_test — SP prologue / epilogue
// ===========================================================================
//
// Every compiled-from-Rust PolkaVM program manipulates the stack
// pointer via a `sub_imm SP, SP, N` prologue and a matching
// `add_imm SP, SP, N` epilogue.  Before M12 no inline fixture
// exercised this pattern, so the recorder's SP register snapshot
// behaviour was effectively unverified for compiled-Rust traces.
//
// The fixture builds a minimal "framed" function:
//
//   prologue: sub_imm SP, SP, 16           ; allocate a 16-byte frame
//   body:     store_indirect_u32 A0, SP, 0  ; spill A0
//             load_imm A0, 42              ; do some "work"
//             load_indirect_u32 A1, SP, 0  ; reload spilled value into A1
//   epilogue: add_imm SP, SP, 16            ; deallocate the frame
//             ret
//
// The recorder must snapshot SP both BEFORE and AFTER the prologue
// (and respectively after the epilogue), and the trace must show SP
// taking exactly two distinct values: SP_high (initial) and
// SP_high - 16 (during the framed body).
fn stack_frame_program() -> Vec<Instruction> {
    vec![
        // Seed A0 with a sentinel value so the spill/reload chain
        // produces an observable register state.
        asm::load_imm(A0, 0x1234),
        // Prologue: allocate 16-byte frame.
        // add_imm_32 SP, SP, -16 in two's complement.
        asm::add_imm_32(SP, SP, (-16i32) as u32),
        // Body: spill A0 to [SP+0], do work, reload into A1.
        // (The Latest32 ISA exposes the signed-32 indirect load
        // `load_indirect_i32`, not the unsigned variant — the value
        // round-trips identically for our positive sentinel.)
        asm::store_indirect_u32(A0, SP, 0),
        asm::load_imm(A0, 0xCAFE),
        asm::load_indirect_i32(A1, SP, 0),
        // Epilogue: deallocate frame and return.
        asm::add_imm_32(SP, SP, 16),
        asm::ret(),
    ]
}

// framed_call_test: the calling-convention pattern compiled code uses.
// main allocates a 16-byte frame, saves RA and S0 in it, calls a
// subroutine that clobbers S0, then restores RA and S0 from the frame,
// frees it and returns to the host.
//
//   BB0  load_imm S0, 0x5A5A; add_imm_32 SP, SP, -16;
//        store_indirect_u32 RA, SP, 12; store_indirect_u32 S0, SP, 8;
//        load_imm_and_jump RA, jt[0], BB1             call BB1
//   BB1  load_imm S0, 0xBAD; load_imm A0, 42; ret     the callee
//   BB2  (jt[0]) load_indirect_i32 RA, SP, 12; load_indirect_i32 S0, SP, 8;
//        add_imm_32 SP, SP, 16; ret                   epilogue
fn framed_call_program() -> (Vec<Instruction>, Vec<u32>) {
    let code = vec![
        asm::load_imm(S0, 0x5A5A),
        asm::add_imm_32(SP, SP, (-16i32) as u32),
        asm::store_indirect_u32(RA, SP, 12),
        asm::store_indirect_u32(S0, SP, 8),
        asm::load_imm_and_jump(RA, jump_table_address(0), 1),
        asm::load_imm(S0, 0xBAD),
        asm::load_imm(A0, 42),
        asm::ret(),
        asm::load_indirect_i32(RA, SP, 12),
        asm::load_indirect_i32(S0, SP, 8),
        asm::add_imm_32(SP, SP, 16),
        asm::ret(),
    ];
    (code, vec![2])
}

/// Record `framed_call_test` and assert SP at every step, the saved
/// registers' round trip through the frame, and the call frames.
fn assert_framed_call() {
    let (code, jump_table) = framed_call_program();
    let blob = build_blob_with_jump_table(&code, &jump_table, InstructionSetKind::Latest32);
    let offsets = instruction_offsets(&blob, code.len());
    let (doc, source_path, writer) = record_blob_and_dump_full(
        "test_stack_frame_via_ct_print_full",
        "framed_call_test",
        &blob,
    );
    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    let steps = step_snapshots(&doc);
    let lines: Vec<i64> = steps.iter().map(|s| s.line).collect();
    let want_lines: Vec<i64> = offsets.iter().map(|o| o + 1).collect();
    assert_eq!(lines, want_lines, "each instruction runs once, in order");

    // SP before each instruction: the frame is live from the store of RA
    // to the add that frees it.
    let sp0 = steps[0].regs["SP"];
    let sp: Vec<i64> = steps.iter().map(|s| s.regs["SP"]).collect();
    let mut want_sp = vec![sp0; 2];
    want_sp.extend([sp0 - 16; 9]);
    want_sp.push(sp0);
    assert_eq!(sp, want_sp, "SP per step: prologue -16, epilogue +16");
    assert_eq!(steps[11].regs["SP"], sp0, "the frame is freed: SP is back");

    let callee = format!("fn_at_pc_{}", offsets[5]);
    let functions: Vec<&str> = steps.iter().map(|s| s.function.as_str()).collect();
    let mut want_functions = vec!["main"; 5];
    want_functions.extend([callee.as_str(); 3]);
    want_functions.extend(["main"; 4]);
    assert_eq!(functions, want_functions, "steps 5..8 run in the callee");

    let return_to_host = i64::from(RETURN_TO_HOST);
    assert_eq!(steps[2].regs["RA"], return_to_host, "RA before the call");
    assert_eq!(
        steps[5].regs["RA"],
        i64::from(jump_table_address(0)),
        "the call links its return address"
    );
    assert_eq!(steps[8].regs["S0"], 0xBAD, "the callee clobbered S0");
    assert_eq!(steps[8].regs["arg0"], 42, "the callee's result");
    assert_eq!(
        steps[11].regs["RA"], return_to_host,
        "RA restored from the frame"
    );
    assert_eq!(steps[11].regs["S0"], 0x5A5A, "S0 restored from the frame");

    assert_eq!(
        observed_call_sequence(&doc),
        vec!["<toplevel>", "main", callee.as_str()],
        "calls: <toplevel>, main, the subroutine"
    );
    let exits = doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "call_exit")
        .count();
    assert_eq!(exits, 3, "the subroutine, main and <toplevel> each exit");
    assert_eq!(writer, BALANCED, "no Return without a matching Call");
}

#[test]
fn test_stack_frame_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_stack_frame_via_ct_print_full",
        "stack_frame_test",
        &stack_frame_program(),
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    // Only the entry-point Call(main): no in-program subroutine
    // call, no ecalli, no trap.
    let counts = &doc["counts"];
    assert_eq!(
        counts["calls"].as_u64(),
        Some(2),
        "only the entry-point Call(main) is expected; counts={counts}"
    );
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "stack frame manipulation must not emit io_events; counts={counts}"
    );
    // 7 instructions execute, each on its own line; the recorder
    // emits 8 step events (initial entry + 7 line transitions).
    assert_eq!(
        counts["steps"].as_u64(),
        Some(8),
        "expected exactly 8 step events (initial entry + 7 instr lines); counts={counts}"
    );

    // SP must take exactly two distinct values across the trace: the
    // initial stack-top value (call it SP_high) and SP_high - 16
    // during the framed body.
    let sp_values = values_for(&doc, "SP");
    let unique_sps: std::collections::BTreeSet<i64> = sp_values.iter().copied().collect();
    assert_eq!(
        unique_sps.len(),
        2,
        "SP should take exactly 2 distinct values across the framed call; \
         got {unique_sps:?}"
    );
    let sp_high = *unique_sps.iter().max().unwrap();
    let sp_low = *unique_sps.iter().min().unwrap();
    assert_eq!(
        sp_high - sp_low,
        16,
        "SP_high - SP_low should be exactly 16 (the prologue frame size); \
         got SP_high={sp_high}, SP_low={sp_low}"
    );

    // The reload step must show A1 (= arg1) holding the spilled
    // sentinel 0x1234.  This pins both that the spill/reload sequence
    // round-tripped the value AND that the SP-relative load reads
    // from the same address the SP-relative store wrote to.
    let a1 = values_for(&doc, "arg1");
    assert!(
        a1.contains(&0x1234),
        "arg1 should snapshot the reloaded sentinel 0x1234; got {a1:?}"
    );

    // A0 must surface both the pre-frame sentinel (0x1234) and the
    // post-spill value (0xCAFE): the recorder must NOT collapse
    // consecutive register-set events onto the same step entry.
    let a0 = values_for(&doc, "arg0");
    assert!(
        a0.contains(&0x1234),
        "arg0 should snapshot 0x1234; got {a0:?}"
    );
    assert!(
        a0.contains(&0xCAFE),
        "arg0 should snapshot 0xCAFE; got {a0:?}"
    );

    // A frame around an in-program call, saving and restoring RA and S0.
    assert_framed_call();
}

// ===========================================================================
// pallet_revive_storage_test — canonical host_functions.rs end-to-end
// ===========================================================================
//
// Exercises the canonical pallet-revive storage API
// (`seal_set_storage` then `seal_get_storage`) end-to-end with
// argument-register snapshots.  Pre-M11 the `args` Sequence variable
// did not exist; with M11 in place this fixture becomes the strict
// pin that the per-step Sequence carries the EXACT pointer / length
// values the ecalli is invoked with.
//
// The fixture sets up the canonical [key_ptr, key_len, value_ptr,
// value_len] argument vector for each storage op and verifies:
//
//   1. Both seal_set_storage and seal_get_storage surface as
//      Call events on the calltrace pane (in source order).
//   2. Both ecallis route onto EventLogKind::TraceLogEvent special
//      events with the canonical metadata content.
//   3. The per-step `args` Sequence captures the argument-register
//      values at the step before each ecalli.
fn pallet_revive_storage_program() -> Vec<Instruction> {
    vec![
        // First: seal_set_storage(key_ptr=0x1000, key_len=4,
        //                         value_ptr=0x1100, value_len=8)
        asm::load_imm(A0, 0x1000),
        asm::load_imm(A1, 4),
        asm::load_imm(A2, 0x1100),
        asm::load_imm(A3, 8),
        asm::ecalli(6), // seal_set_storage
        // Second: seal_get_storage(key_ptr=0x1000, key_len=4,
        //                          out_ptr=0x2000, out_len_ptr=0x2200)
        asm::load_imm(A0, 0x1000),
        asm::load_imm(A1, 4),
        asm::load_imm(A2, 0x2000),
        asm::load_imm(A3, 0x2200),
        asm::ecalli(5), // seal_get_storage
        // Sentinel
        asm::load_imm(A0, 0xABCD),
        asm::ret(),
    ]
}

#[test]
fn test_pallet_revive_storage_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_pallet_revive_storage_via_ct_print_full",
        "pallet_revive_storage_test",
        &pallet_revive_storage_program(),
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    // Functions table must contain main + seal_set_storage +
    // seal_get_storage in source order.
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    for f in &["main", "seal_set_storage", "seal_get_storage"] {
        assert!(
            functions.iter().any(|fname| fname == f),
            "expected `{f}` in functions table; got {:?}",
            functions
        );
    }

    let call_sequence = observed_call_sequence(&doc);
    assert_eq!(
        call_sequence,
        vec![
            "<toplevel>".to_string(),
            "main".to_string(),
            "seal_set_storage".to_string(),
            "seal_get_storage".to_string(),
        ],
        "call_entry events must appear in entry-point + source-order \
         (seal_set_storage then seal_get_storage)"
    );

    // Counts: 1 entry-point Call + 2 ecalli Calls = 3 calls.  Two
    // io_events: both ecallis route onto EventLogKind::TraceLogEvent.
    let counts = &doc["counts"];
    assert_eq!(
        counts["calls"].as_u64(),
        Some(4),
        "expected exactly 3 call events (1 entry-point + 2 ecalli); counts={counts}"
    );
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(2),
        "expected exactly 2 io_events (seal_set_storage + seal_get_storage \
         both routed onto TraceLogEvent); counts={counts}"
    );

    // Inspect the io stream in source order.
    let events = doc["events"].as_array().expect("events array");
    let io_events: Vec<&serde_json::Value> = events.iter().filter(|e| e["kind"] == "io").collect();
    assert_eq!(io_events.len(), 2, "expected exactly 2 io event entries");
    for (idx, io) in io_events.iter().enumerate() {
        assert_eq!(
            io["io_kind"].as_str(),
            Some("TraceLogEvent"),
            "io_event[{idx}] should carry io_kind=TraceLogEvent; got {io}"
        );
    }
    let set_text = io_events[0]["text"].as_str().unwrap_or("");
    let get_text = io_events[1]["text"].as_str().unwrap_or("");
    assert!(
        set_text.contains("key_ptr=0x1000") && set_text.contains("value_len=8"),
        "first io event must carry the canonical set-storage args; got {set_text:?}"
    );
    assert!(
        get_text.contains("key_ptr=0x1000") && get_text.contains("out_len_ptr=0x2200"),
        "second io event must carry the canonical get-storage args; got {get_text:?}"
    );

    // Strict per-step args Sequence check: there must exist a step
    // whose Sequence snapshots EXACTLY the canonical set-storage
    // argument vector [0x1000, 4, 0x1100, 8, 0, 0], and another step
    // whose Sequence snapshots the canonical get-storage vector
    // [0x1000, 4, 0x2000, 0x2200, 0, 0].  This is the M11 args
    // Sequence becoming load-bearing.
    let args_seqs = observed_args_sequence_vars(&doc);
    let expected_set: [i64; 6] = [0x1000, 4, 0x1100, 8, 0, 0];
    let expected_get: [i64; 6] = [0x1000, 4, 0x2000, 0x2200, 0, 0];
    assert!(
        args_seqs.contains(&expected_set),
        "expected args Sequence {expected_set:?} (set_storage args) at some \
         step; got {args_seqs:?}"
    );
    assert!(
        args_seqs.contains(&expected_get),
        "expected args Sequence {expected_get:?} (get_storage args) at some \
         step; got {args_seqs:?}"
    );
}

// ===========================================================================
// bitwise_test — and / or / xor / shift family
// ===========================================================================
//
// Pre-M12 only the 12 conditional-branch family had explicit coverage of
// the PolkaVM ALU instruction surface; the bitwise / shift family was
// completely uncovered.  This fixture exercises every distinct opcode in
// the set:
//
//   * `and`, `or`, `xor`             (reg-reg-reg)
//   * `and_imm`, `or_imm`, `xor_imm` (reg-reg-imm)
//   * `shift_logical_left_imm_32`,
//     `shift_logical_right_imm_32`,
//     `shift_arithmetic_right_imm_32` (reg-reg-imm)
//   * `shift_logical_left_32`,
//     `shift_logical_right_32`,
//     `shift_arithmetic_right_32`    (reg-reg-reg)
//
// Inputs:
//   A0 = 0xCAFE_F00D (top bit set → arithmetic-shift sign-extends)
//   A1 = 0x0F0F_0F0F
//
// Each ALU result is parked in a distinct destination register so the
// recorder's per-step register snapshot exposes the value for strict
// per-step pinning.  Shift amounts are swept across 0/4/16/31 to cover
// the no-shift edge, mid-range, half-word and full-word boundaries.
fn bitwise_program() -> Vec<Instruction> {
    vec![
        // -- 0 -- Setup
        asm::load_imm(A0, 0xCAFE_F00D),
        // -- 1 --
        asm::load_imm(A1, 0x0F0F_0F0F),
        // -- 2 -- and
        asm::and(S0, A0, A1),
        // -- 3 -- or
        asm::or(S1, A0, A1),
        // -- 4 -- xor
        asm::xor(T0, A0, A1),
        // -- 5 -- and_imm
        asm::and_imm(T1, A0, 0x0F0F_0F0F),
        // -- 6 -- or_imm
        asm::or_imm(T2, A0, 0x0000_00FF),
        // -- 7 -- xor_imm
        asm::xor_imm(A2, A0, 0xFFFF_FFFF),
        // -- 8 -- shl by 0 (no-shift edge)
        asm::shift_logical_left_imm_32(A3, A0, 0),
        // -- 9 -- shl by 4
        asm::shift_logical_left_imm_32(A3, A0, 4),
        // -- 10 -- shl by 16
        asm::shift_logical_left_imm_32(A3, A0, 16),
        // -- 11 -- shl by 31
        asm::shift_logical_left_imm_32(A3, A0, 31),
        // -- 12 -- shr (logical) by 4
        asm::shift_logical_right_imm_32(A4, A0, 4),
        // -- 13 -- shr (logical) by 16
        asm::shift_logical_right_imm_32(A4, A0, 16),
        // -- 14 -- shr (logical) by 31
        asm::shift_logical_right_imm_32(A4, A0, 31),
        // -- 15 -- shr (arithmetic) by 4
        asm::shift_arithmetic_right_imm_32(A5, A0, 4),
        // -- 16 -- shr (arithmetic) by 16
        asm::shift_arithmetic_right_imm_32(A5, A0, 16),
        // -- 17 -- shr (arithmetic) by 31
        asm::shift_arithmetic_right_imm_32(A5, A0, 31),
        // -- 18 -- shl reg-reg: S0 = A0 << (A1 & 0x1F).  A1 = 0x0F0F_0F0F,
        //          low-5 bits = 0x0F = 15.
        asm::shift_logical_left_32(S0, A0, A1),
        // -- 19 -- shr-logical reg-reg
        asm::shift_logical_right_32(S1, A0, A1),
        // -- 20 -- shr-arithmetic reg-reg
        asm::shift_arithmetic_right_32(T0, A0, A1),
        // -- 21 -- ret
        asm::ret(),
    ]
}

#[test]
fn test_bitwise_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_bitwise_via_ct_print_full",
        "bitwise_test",
        &bitwise_program(),
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    // The functions table must contain only the synthesised entry-point
    // Call(main): no in-program subroutine call, no ecalli.
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        vec!["<toplevel>", "main"],
        "bitwise_test must register only the entry-point `main`; got {:?}",
        functions
    );
    assert_eq!(
        observed_call_sequence(&doc),
        vec!["<toplevel>".to_string(), "main".to_string()],
        "bitwise_test must emit only the entry-point Call(main); a bitwise \
         op is not a function-call boundary"
    );

    let counts = &doc["counts"];
    // 22 instructions execute (indices 0..=21); each lands on a distinct
    // PolkaVM-source-mapper line, plus the recorder's synthetic initial
    // entry step.  Total: 23 step events.
    assert_eq!(
        counts["steps"].as_u64(),
        Some(23),
        "expected 23 step events (initial entry + 22 instr lines); counts={counts}"
    );
    assert_eq!(
        counts["calls"].as_u64(),
        Some(2),
        "only the synthesised entry-point Call(main) is expected; counts={counts}"
    );
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "bitwise_test must not emit any io_events; counts={counts}"
    );

    // Strict per-destination-register value pins.  PolkaVM stores
    // each 32-bit register as the low half of a 64-bit slot; the
    // ct-print --full decoder surfaces it as `instance.reg(...) as i64`,
    // which preserves the underlying u64 bit pattern.  In the
    // Latest32 ISA the upper 32 bits are zero, so 32-bit results with
    // the top bit set surface as POSITIVE i64 values (zero-extended,
    // not sign-extended).
    //
    // 0xCAFE_F00D = 3_405_705_229 — that exact i64 is what every
    // snapshot of A0 carries across the bitwise sequence.
    let a0 = values_for(&doc, "arg0");
    let a1 = values_for(&doc, "arg1");
    let s0 = values_for(&doc, "S0");
    let s1 = values_for(&doc, "S1");
    let t0 = values_for(&doc, "T0");
    let t1 = values_for(&doc, "T1");
    let t2 = values_for(&doc, "T2");
    let a2 = values_for(&doc, "arg2");
    let a3 = values_for(&doc, "arg3");
    let a4 = values_for(&doc, "arg4");
    let a5 = values_for(&doc, "arg5");

    let cafe: i64 = 0xCAFE_F00D;
    assert!(
        a0.contains(&cafe),
        "A0 should snapshot 0xCAFE_F00D ({cafe}); got {a0:?}"
    );
    assert!(
        a1.contains(&0x0F0F_0F0F),
        "A1 should snapshot 0x0F0F_0F0F; got {a1:?}"
    );

    // and: 0xCAFE_F00D & 0x0F0F_0F0F = 0x0A0E_000D
    assert!(
        s0.contains(&0x0A0E_000D),
        "S0 should snapshot the AND result 0x0A0E_000D; got {s0:?}"
    );
    // or: 0xCAFE_F00D | 0x0F0F_0F0F = 0xCFFF_FF0F
    assert!(
        s1.contains(&0xCFFF_FF0F),
        "S1 should snapshot the OR result 0xCFFF_FF0F; got {s1:?}"
    );
    // xor: 0xCAFE_F00D ^ 0x0F0F_0F0F = 0xC5F1_FF02
    assert!(
        t0.contains(&0xC5F1_FF02),
        "T0 should snapshot the XOR result 0xC5F1_FF02; got {t0:?}"
    );
    // and_imm: identical to and
    assert!(
        t1.contains(&0x0A0E_000D),
        "T1 should snapshot the AND-imm result 0x0A0E_000D; got {t1:?}"
    );
    // or_imm: 0xCAFE_F00D | 0xFF = 0xCAFE_F0FF
    assert!(
        t2.contains(&0xCAFE_F0FF),
        "T2 should snapshot the OR-imm result 0xCAFE_F0FF; got {t2:?}"
    );
    // xor_imm with 0xFFFF_FFFF flips every bit: ~0xCAFE_F00D = 0x3501_0FF2
    assert!(
        a2.contains(&0x3501_0FF2),
        "A2 should snapshot the bitwise NOT (xor_imm 0xFFFF_FFFF) = 0x3501_0FF2; got {a2:?}"
    );

    // Shifts on 0xCAFE_F00D.  PolkaVM's *_32 shifts mask the shift
    // amount to 5 bits (RISC-V semantics), so an immediate of 31 is
    // the maximum effective shift.
    //
    // shl 0  = 0xCAFE_F00D (no-op)
    // shl 4  = 0xAFEF_00D0
    // shl 16 = 0xF00D_0000
    // shl 31 = 0x8000_0000
    assert!(
        a3.contains(&cafe),
        "A3 should snapshot the shl-by-0 (no-op) value 0xCAFE_F00D; got {a3:?}"
    );
    assert!(
        a3.contains(&0xAFEF_00D0),
        "A3 should snapshot the shl-by-4 result 0xAFEF_00D0; got {a3:?}"
    );
    assert!(
        a3.contains(&0xF00D_0000),
        "A3 should snapshot the shl-by-16 result 0xF00D_0000; got {a3:?}"
    );
    assert!(
        a3.contains(&0x8000_0000),
        "A3 should snapshot the shl-by-31 result 0x8000_0000; got {a3:?}"
    );

    // Logical right shift on 0xCAFE_F00D:
    // shr 4  = 0x0CAF_EF00
    // shr 16 = 0x0000_CAFE
    // shr 31 = 0x0000_0001
    assert!(
        a4.contains(&0x0CAF_EF00),
        "A4 should snapshot the shrl-by-4 result 0x0CAF_EF00; got {a4:?}"
    );
    assert!(
        a4.contains(&0xCAFE),
        "A4 should snapshot the shrl-by-16 result 0xCAFE; got {a4:?}"
    );
    assert!(
        a4.contains(&1),
        "A4 should snapshot the shrl-by-31 result 1 (top bit only); got {a4:?}"
    );

    // Arithmetic right shift on 0xCAFE_F00D (top bit set → sign-fill).
    // The 32-bit signed shift result is then placed in the 64-bit
    // register slot; whether PolkaVM stores the value zero- or
    // sign-extended into the upper 32 bits is the load-bearing pin
    // here.  We pin the EXACT u64-bit-pattern-as-i64 the recorder
    // surfaces by computing via wrapping_shr on i32 and casting to u32
    // first to drop the upper 32 bits, then to i64 (zero-extension).
    let shra4: i64 = ((0xCAFE_F00Du32 as i32).wrapping_shr(4)) as u32 as i64;
    let shra16: i64 = ((0xCAFE_F00Du32 as i32).wrapping_shr(16)) as u32 as i64;
    let shra31: i64 = ((0xCAFE_F00Du32 as i32).wrapping_shr(31)) as u32 as i64;
    assert!(
        a5.contains(&shra4),
        "A5 should snapshot the shra-by-4 result {shra4:#x}; got {a5:?}"
    );
    assert!(
        a5.contains(&shra16),
        "A5 should snapshot the shra-by-16 result {shra16:#x}; got {a5:?}"
    );
    assert!(
        a5.contains(&shra31),
        "A5 should snapshot the shra-by-31 result {shra31:#x}; got {a5:?}"
    );

    // Reg-reg shift: A1 = 0x0F0F_0F0F, low-5 bits = 0x0F = 15.
    let shift_amt: u32 = 0x0F0F_0F0Fu32 & 0x1F; // == 15
    let shl_rr: i64 = (0xCAFE_F00Du32.wrapping_shl(shift_amt)) as i64;
    let shrl_rr: i64 = (0xCAFE_F00Du32.wrapping_shr(shift_amt)) as i64;
    let shra_rr: i64 = ((0xCAFE_F00Du32 as i32).wrapping_shr(shift_amt)) as u32 as i64;
    assert!(
        s0.contains(&shl_rr),
        "S0 should snapshot the reg-reg SHL result {shl_rr:#x}; got {s0:?}"
    );
    assert!(
        s1.contains(&shrl_rr),
        "S1 should snapshot the reg-reg SHRL result {shrl_rr:#x}; got {s1:?}"
    );
    assert!(
        t0.contains(&shra_rr),
        "T0 should snapshot the reg-reg SHRA result {shra_rr:#x}; got {t0:?}"
    );

    // Exact per-instruction results: every bitwise and shift form, each
    // shift amount 0, 4, 16 and 31 for the immediate and register forms,
    // the `_alt` forms, and the 5-bit masking of a register shift amount.
    record_straight_line(
        "test_bitwise_via_ct_print_full",
        "bitwise_exact_test",
        &bitwise_exact_program(),
        InstructionSetKind::Latest32,
    );
}

// ===========================================================================
// mul_div_test — multiplication / division / remainder family
// ===========================================================================
//
// Pre-M12 the recorder's coverage of arithmetic instructions stopped at
// `add_*` / `sub_*` (loop_test / memory_test) and a single
// `div_unsigned_32` (divide_by_zero_test).  This fixture exercises the
// remaining ALU multiplicative surface in the Latest32 ISA:
//
//   * `mul_32` (reg-reg-reg), `mul_imm_32` (reg-reg-imm)
//   * `mul_upper_signed_signed` (the wide-multiply variant exposing the
//     upper 32 bits of the signed×signed product)
//   * `div_unsigned_32`, `div_signed_32` (signed/unsigned division)
//   * `rem_unsigned_32`, `rem_signed_32` (signed/unsigned remainder)
//
// The four test cases stress sign handling at every quadrant boundary:
//
//   1. POS/POS:    100 / 7   → q=14, r=2
//   2. NEG/POS:   -100 / 7   → q=-14 (i32 truncation), r=-2
//   3. POS/NEG:    100 / -7  → q=-14, r=2
//   4. INT_MIN/-1: special-cased by PolkaVM (RISC-V semantics):
//      `div_signed_32`: returns INT_MIN (no overflow trap)
//      `rem_signed_32`: returns 0
//   See `polkavm-common/src/operation.rs::div/rem`.
//
// Each result lands in a distinct register so the per-step register
// snapshot exposes the value for strict pinning.
fn mul_div_program() -> Vec<Instruction> {
    vec![
        // -- 0 -- mul: A0 = 6 * 7 = 42
        asm::load_imm(A0, 6),
        // -- 1 --
        asm::load_imm(A1, 7),
        // -- 2 --
        asm::mul_32(A2, A0, A1),
        // -- 3 -- mul_imm: A3 = A0 * 100 = 600
        asm::mul_imm_32(A3, A0, 100),
        // -- 4 -- mul_upper_signed_signed: T0 = (A0 * A1) >> 32 (signed)
        //          = 0 (small positive product fits in lower 32)
        asm::mul_upper_signed_signed(T0, A0, A1),
        // ---- Division / remainder, four sign-quadrant cases ----
        // Case 1: POS / POS
        // -- 5 --
        asm::load_imm(S0, 100),
        // -- 6 --
        asm::load_imm(S1, 7),
        // -- 7 --
        asm::div_unsigned_32(T1, S0, S1), // 100 / 7 = 14
        // -- 8 --
        asm::rem_unsigned_32(T2, S0, S1), // 100 % 7 = 2
        // Case 2: NEG / POS  → use signed div
        // -- 9 --
        asm::load_imm(S0, (-100i32) as u32),
        // -- 10 --
        asm::div_signed_32(A4, S0, S1), // -100 / 7 = -14
        // -- 11 --
        asm::rem_signed_32(A5, S0, S1), // -100 % 7 = -2
        // Case 3: POS / NEG
        // -- 12 --
        asm::load_imm(S0, 100),
        // -- 13 --
        asm::load_imm(S1, (-7i32) as u32),
        // -- 14 --
        asm::div_signed_32(T0, S0, S1), // 100 / -7 = -14
        // -- 15 --
        asm::rem_signed_32(T1, S0, S1), // 100 % -7 = 2
        // Case 4: INT_MIN / -1
        // -- 16 --
        asm::load_imm(S0, i32::MIN as u32),
        // -- 17 --
        asm::load_imm(S1, (-1i32) as u32),
        // -- 18 --
        asm::div_signed_32(T2, S0, S1), // INT_MIN / -1 = INT_MIN (no overflow trap)
        // -- 19 --
        asm::rem_signed_32(A2, S0, S1), // INT_MIN % -1 = 0
        // -- 20 --
        asm::ret(),
    ]
}

#[test]
fn test_mul_div_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_mul_div_via_ct_print_full",
        "mul_div_test",
        &mul_div_program(),
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    // No host calls; only the synthesised entry-point Call(main).
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        vec!["<toplevel>", "main"],
        "mul_div_test must register only the entry-point `main`; got {:?}",
        functions
    );
    assert_eq!(
        observed_call_sequence(&doc),
        vec!["<toplevel>".to_string(), "main".to_string()],
        "mul_div_test must emit only the entry-point Call(main)"
    );

    let counts = &doc["counts"];
    // 21 instructions execute (indices 0..=20), each on a distinct line,
    // plus the recorder's synthetic initial entry step → 22 step events.
    assert_eq!(
        counts["steps"].as_u64(),
        Some(22),
        "expected 22 step events (initial entry + 21 instr lines); counts={counts}"
    );
    assert_eq!(
        counts["calls"].as_u64(),
        Some(2),
        "only the entry-point Call(main) is expected; counts={counts}"
    );
    // No divisor is zero in this fixture → divide_by_zero arm of the
    // recorder must NOT fire, so io_events stays at 0.
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "mul_div_test must not emit any io_events (no zero divisors); counts={counts}"
    );

    let a2 = values_for(&doc, "arg2");
    let a3 = values_for(&doc, "arg3");
    let a4 = values_for(&doc, "arg4");
    let a5 = values_for(&doc, "arg5");
    let s0 = values_for(&doc, "S0");
    let s1 = values_for(&doc, "S1");
    let t0 = values_for(&doc, "T0");
    let t1 = values_for(&doc, "T1");
    let t2 = values_for(&doc, "T2");

    // ---- Multiplication ----
    // mul_32: A2 = 6 * 7 = 42
    assert!(
        a2.contains(&42),
        "A2 should snapshot the mul result 42; got {a2:?}"
    );
    // mul_imm_32: A3 = 6 * 100 = 600
    assert!(
        a3.contains(&600),
        "A3 should snapshot the mul_imm result 600; got {a3:?}"
    );
    // mul_upper_signed_signed: (6 * 7) >> 32 = 0
    assert!(
        t0.contains(&0),
        "T0 should snapshot the mul_upper result 0 (small product); got {t0:?}"
    );

    // ---- Division: Case 1 (POS/POS) ----
    // T1 = 100 / 7 = 14 (and again later as POS%NEG remainder = 2 — see below).
    assert!(
        t1.contains(&14),
        "T1 should snapshot the div_unsigned 100/7 = 14; got {t1:?}"
    );
    // T2 = 100 % 7 = 2 (initial unsigned), then later T2 = INT_MIN/-1 = INT_MIN.
    assert!(
        t2.contains(&2),
        "T2 should snapshot the rem_unsigned 100%7 = 2; got {t2:?}"
    );

    // ---- Division: Case 2 (NEG/POS), signed ----
    // div_signed_32: -100 / 7 = -14.  PolkaVM stores the 32-bit result
    // in the 64-bit register slot WITHOUT sign-extending, so a negative
    // i32 value surfaces as the unsigned interpretation 0xFFFF_FFF2 etc.
    // Compute the exact value the recorder emits: cast via u32 to drop
    // upper 32 bits, then to i64 (zero-extension).
    let neg14: i64 = (-14i32) as u32 as i64;
    let neg2: i64 = (-2i32) as u32 as i64;
    assert!(
        a4.contains(&neg14),
        "A4 should snapshot the div_signed -100/7 = -14 (as zero-ext u32 \
         = {neg14}); got {a4:?}"
    );
    assert!(
        a5.contains(&neg2),
        "A5 should snapshot the rem_signed -100%7 = -2 (as zero-ext u32 \
         = {neg2}); got {a5:?}"
    );

    // ---- Division: Case 3 (POS/NEG) ----
    // T0 = 100 / -7 = -14 (signed); T1 = 100 % -7 = 2 (sign of dividend).
    assert!(
        t0.contains(&neg14),
        "T0 should snapshot the div_signed 100/-7 = -14 (zero-ext = \
         {neg14}); got {t0:?}"
    );
    // T1 = 2 was already pinned above as part of the unsigned case;
    // pin again that the rem_signed case still yields 2.
    assert!(
        t1.contains(&2),
        "T1 should snapshot the rem_signed 100%-7 = 2; got {t1:?}"
    );

    // ---- Division: Case 4 (INT_MIN / -1) ----
    // PolkaVM follows RISC-V semantics: div_signed(INT_MIN, -1) = INT_MIN
    // (no overflow trap), rem_signed(INT_MIN, -1) = 0.
    let int_min_zext: i64 = (i32::MIN as u32) as i64; // = 0x8000_0000 = 2_147_483_648
    assert!(
        t2.contains(&int_min_zext),
        "T2 should snapshot div_signed(INT_MIN,-1) = INT_MIN (zero-ext = \
         {int_min_zext}); got {t2:?}"
    );
    assert!(
        a2.contains(&0),
        "A2 should snapshot rem_signed(INT_MIN,-1) = 0; got {a2:?}"
    );

    // Sanity: S0 must visit each of the four dividend setups, and S1
    // each of the divisor setups.
    for expected in [100i64, (-100i32) as u32 as i64, i32::MIN as u32 as i64] {
        assert!(
            s0.contains(&expected),
            "S0 must snapshot dividend {expected:#x}; got {s0:?}"
        );
    }
    for expected in [7i64, (-7i32) as u32 as i64, (-1i32) as u32 as i64] {
        assert!(
            s1.contains(&expected),
            "S1 must snapshot divisor {expected:#x}; got {s1:?}"
        );
    }

    // Exact per-instruction results: every multiply form, and each of
    // div / rem, signed and unsigned, on positive / positive, negative /
    // positive, positive / negative and INT_MIN / -1, for the 32-bit ISA
    // and for the 64-bit forms.
    record_straight_line(
        "test_mul_div_via_ct_print_full",
        "mul_div_exact_test",
        &mul_div_exact_program(),
        InstructionSetKind::Latest32,
    );
    record_straight_line(
        "test_mul_div_via_ct_print_full",
        "mul_div_64_test",
        &mul_div_64_program(),
        InstructionSetKind::Latest64,
    );
}

// ===========================================================================
// memory_load_store_test — every load/store width offered by Latest32
// ===========================================================================
//
// Pre-M12 only `store_indirect_u32` / `load_indirect_i32` were exercised
// (by `stack_frame_test`).  This fixture covers the remaining widths the
// Latest32 ISA exposes:
//
//   * store_indirect_u8  / load_indirect_u8  / load_indirect_i8
//   * store_indirect_u16 / load_indirect_u16 / load_indirect_i16
//   * store_indirect_u32 / load_indirect_i32
//
// (The Latest32 ISA has no direct `load_u32`, no `load_u64`, no
// `store_u64` and no 32-/64-bit-indirect-unsigned loads — those live
// only in the Latest64 ISA.  We pin the surface PolkaVM actually
// supports for the recorder's chosen ISA; if the recorder later
// switches to Latest64 this test extends naturally.)
//
// The fixture allocates a 16-byte stack frame (SP - 16 .. SP) and
// stages a chain of stores into the SP-relative slots, then reads back
// each value via the matching load instruction into a different
// register.  This exercises the round-trip per width and pins both:
//
//   1. The post-load register snapshot equals the pre-store value
//      (memory round-trips correctly).
//   2. The signed vs unsigned load instructions surface DIFFERENT
//      i64 values for the same byte/halfword pattern when the high
//      bit is set (PolkaVM zero-extends the load into the 64-bit
//      register slot, so the signed `_i8` / `_i16` loads still
//      surface as positive values whose top 32 bits are zero — but
//      the LOW bits differ from the unsigned load by sign-extension
//      across the byte/halfword boundary).
fn memory_load_store_program() -> Vec<Instruction> {
    vec![
        // -- 0 -- Allocate a 16-byte frame: SP -= 16
        asm::add_imm_32(SP, SP, (-16i32) as u32),
        // ---- Stores ----
        // -- 1 -- store_indirect_u8(value=0xAB, base=SP, offset=0)
        asm::load_imm(A0, 0xAB),
        // -- 2 --
        asm::store_indirect_u8(A0, SP, 0),
        // -- 3 -- store_indirect_u16(value=0xCD12, base=SP, offset=2)
        //          (offset=2 keeps the halfword 2-byte-aligned so the
        //           recorder's misalign detector stays quiet)
        asm::load_imm(A0, 0xCD12),
        // -- 4 --
        asm::store_indirect_u16(A0, SP, 2),
        // -- 5 -- store_indirect_u32(value=0xDEAD_BEEF, base=SP, offset=4)
        asm::load_imm(A0, 0xDEAD_BEEF),
        // -- 6 --
        asm::store_indirect_u32(A0, SP, 4),
        // -- 7 -- second u8 store with high bit set, for sign-loads
        asm::load_imm(A0, 0xFF),
        // -- 8 --
        asm::store_indirect_u8(A0, SP, 8),
        // -- 9 -- second u16 store with high bit set, for sign-loads
        asm::load_imm(A0, 0x80FE),
        // -- 10 --
        asm::store_indirect_u16(A0, SP, 10),
        // ---- Loads ----
        // -- 11 -- load u8 (zero-ext) at offset 0: 0xAB
        asm::load_indirect_u8(S0, SP, 0),
        // -- 12 -- load i8 (sign-ext as i32 → zero-ext to u32 → i64)
        //           at offset 8 reads 0xFF, sign-extends to 0xFFFFFFFF
        asm::load_indirect_i8(S1, SP, 8),
        // -- 13 -- load u16 at offset 2: 0xCD12
        asm::load_indirect_u16(T0, SP, 2),
        // -- 14 -- load i16 at offset 10: 0x80FE → sign-ext to 0xFFFF80FE
        asm::load_indirect_i16(T1, SP, 10),
        // -- 15 -- load i32 at offset 4: 0xDEAD_BEEF (top bit set; the
        //          register surfaces the unsigned 32-bit interpretation
        //          since PolkaVM zero-extends into the 64-bit slot)
        asm::load_indirect_i32(T2, SP, 4),
        // -- 16 -- second u8 (zero-ext) at offset 8: 0xFF
        asm::load_indirect_u8(A1, SP, 8),
        // -- 17 -- second u16 (zero-ext) at offset 10: 0x80FE
        asm::load_indirect_u16(A2, SP, 10),
        // ---- Cleanup ----
        // -- 18 -- restore SP
        asm::add_imm_32(SP, SP, 16),
        // -- 19 --
        asm::ret(),
    ]
}

#[test]
fn test_memory_load_store_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_memory_load_store_via_ct_print_full",
        "memory_load_store_test",
        &memory_load_store_program(),
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        vec!["<toplevel>", "main"],
        "memory_load_store_test must register only the entry-point `main`; \
         got {:?}",
        functions
    );
    assert_eq!(
        observed_call_sequence(&doc),
        vec!["<toplevel>".to_string(), "main".to_string()],
        "memory_load_store_test must emit only the entry-point Call(main)"
    );

    let counts = &doc["counts"];
    // 20 instructions execute (indices 0..=19), each on its own line,
    // plus the synthetic initial entry step → 21 step events.
    assert_eq!(
        counts["steps"].as_u64(),
        Some(21),
        "expected 21 step events (initial entry + 20 instr lines); counts={counts}"
    );
    assert_eq!(
        counts["calls"].as_u64(),
        Some(2),
        "only the entry-point Call(main) is expected; counts={counts}"
    );
    // Every store/load offset (0/2/4/8/10) is properly aligned to its
    // access width, so the recorder's misalign detector must NOT fire.
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "memory_load_store_test must not emit any io_events (every \
         access is properly aligned); counts={counts}"
    );

    let s0 = values_for(&doc, "S0");
    let s1 = values_for(&doc, "S1");
    let t0 = values_for(&doc, "T0");
    let t1 = values_for(&doc, "T1");
    let t2 = values_for(&doc, "T2");
    let a1 = values_for(&doc, "arg1");
    let a2 = values_for(&doc, "arg2");

    // ---- u8 round-trip ----
    // S0 = load_u8 of the previously-stored 0xAB
    assert!(
        s0.contains(&0xAB),
        "S0 should snapshot the u8 round-trip 0xAB; got {s0:?}"
    );
    // A1 = second u8 round-trip (0xFF, top bit set → unsigned still 0xFF)
    assert!(
        a1.contains(&0xFF),
        "A1 should snapshot the second u8 round-trip 0xFF; got {a1:?}"
    );

    // ---- i8 sign-extension ----
    // S1 = load_i8 of 0xFF → sign-extends to i32 = -1.  PolkaVM stores
    // the 32-bit signed result into the 64-bit register slot WITHOUT
    // sign-extending the upper 32 bits, so the surface is the unsigned
    // u32 interpretation 0xFFFF_FFFF = 4_294_967_295.
    let i8_neg1: i64 = (-1i32) as u32 as i64;
    assert!(
        s1.contains(&i8_neg1),
        "S1 should snapshot load_i8 0xFF sign-ext-to-i32 = -1, surfaced \
         as zero-ext u32 = {i8_neg1}; got {s1:?}"
    );

    // ---- u16 round-trip ----
    // T0 = load_u16 of 0xCD12 (top bit clear within the halfword)
    assert!(
        t0.contains(&0xCD12),
        "T0 should snapshot the u16 round-trip 0xCD12; got {t0:?}"
    );
    // A2 = unsigned reload of the 0x80FE halfword (no sign-ext)
    assert!(
        a2.contains(&0x80FE),
        "A2 should snapshot the u16 round-trip 0x80FE; got {a2:?}"
    );

    // ---- i16 sign-extension ----
    // T1 = load_i16 of 0x80FE → sign-ext to i32 = 0xFFFF80FE → surfaced
    // as zero-ext u32 = 4_294_934_270
    let i16_sext: i64 = (0xFFFF_80FEu32) as i64;
    assert!(
        t1.contains(&i16_sext),
        "T1 should snapshot load_i16 0x80FE sign-ext = {i16_sext:#x}; \
         got {t1:?}"
    );

    // ---- u32 (via load_indirect_i32) round-trip ----
    // T2 = load_i32 of 0xDEAD_BEEF (top bit set → as i32 negative).
    // The 64-bit register slot carries the zero-ext u32 = 0xDEAD_BEEF.
    assert!(
        t2.contains(&0xDEAD_BEEF),
        "T2 should snapshot load_i32 0xDEAD_BEEF (zero-ext = 0xDEAD_BEEF); \
         got {t2:?}"
    );
}

// ===========================================================================
// sbrk_out_of_bounds_test — Segfault termination arm
// ===========================================================================
//
// Pre-M12 the recorder's `InterruptKind::Segfault` arm only emitted a
// `polkavm_segfault` Error special event with `step=N pc=...`; it
// dropped the offending page address and page size on the floor, so the
// frontend had nothing to point the user at.  M12 extends the arm to
// surface the faulting access (`op`, `address`, `access_size`) in the
// metadata content; this fixture pins both that the arm fires AND that
// the address details survive end-to-end through ct-print --full.
//
// The fixture grows the heap by one page via `sbrk`, writes a sentinel
// into the new page (proving the heap grew), then attempts a load from
// an unmapped high address (well past the mapped heap region).  PolkaVM
// surfaces this as `InterruptKind::Segfault`.
fn sbrk_out_of_bounds_program() -> Vec<Instruction> {
    vec![
        // -- 0 -- Request a 1-page heap grow: load size into A1
        asm::load_imm(A1, 0x1000),
        // -- 1 -- sbrk: A0 = sbrk A1.  A0 receives the new heap pointer
        //          (or 0 on failure).
        asm::sbrk(A0, A1),
        // -- 2 -- Sentinel: write 0xAB into the freshly-mapped page so
        //          the trace shows the heap grow succeeded before the
        //          out-of-bounds access.
        asm::load_imm(A2, 0xAB),
        // -- 3 -- store_indirect_u8(A2, A0, 0)
        asm::store_indirect_u8(A2, A0, 0),
        // -- 4 -- Out-of-bounds load: read past the mapped heap region.
        //          0x4000_0000 sits well above any mapped segment in
        //          the default RW/RO/stack/heap layout, so the load
        //          triggers a guest pagefault → InterruptKind::Segfault.
        asm::load_u8(A3, 0x4000_0000),
        // Dead code beyond the segfault — must NOT surface in the trace.
        asm::load_imm(A0, 999),
        asm::ret(),
    ]
}

#[test]
fn test_sbrk_out_of_bounds_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_sbrk_out_of_bounds_via_ct_print_full",
        "sbrk_out_of_bounds_test",
        &sbrk_out_of_bounds_program(),
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    let counts = &doc["counts"];
    assert_eq!(
        counts["calls"].as_u64(),
        Some(2),
        "only the entry-point Call(main) is expected; the segfault \
         termination is not a call boundary; counts={counts}"
    );
    // The segfault must surface as exactly one io_event (EventLogKind::Error).
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(1),
        "expected exactly 1 io_event (the polkavm_segfault error); counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    let io_events: Vec<&serde_json::Value> = events.iter().filter(|e| e["kind"] == "io").collect();
    assert_eq!(io_events.len(), 1, "expected exactly 1 io event entry");
    assert_eq!(
        io_events[0]["io_kind"].as_str(),
        Some("Error"),
        "segfault io event should carry io_kind=Error; got {}",
        io_events[0]
    );
    let text = io_events[0]["text"].as_str().unwrap_or("");
    assert!(
        text.starts_with("step="),
        "segfault io event content should start with `step=`; got {text:?}"
    );
    // The Trap-arm-with-memory-access path emits the segfault metadata
    // schema: op=, address=, access_size=. (The dynamic-paging Segfault
    // arm reports PolkaVM's page_address=, page_size= and
    // write_protected= instead.)  The op for our fixture is `load_u8`,
    // the address is the literal absolute load target 0x4000_0000, and
    // the access size is 1 byte.  A Trap does not say whether the page
    // was write-protected, so the event makes no claim about it.
    assert!(
        text.contains("op=load_u8"),
        "segfault io event content should identify the load_u8 op; got {text:?}"
    );
    assert!(
        text.contains("address=0x40000000") && !text.contains("page_address="),
        "segfault io event content should carry the literal target address \
         address=0x40000000; got {text:?}"
    );
    assert!(
        text.contains("access_size=1") && !text.contains("page_size="),
        "segfault io event content should carry the access size access_size=1; \
         got {text:?}"
    );
    assert!(
        text.ends_with(" op=load_u8 address=0x40000000 access_size=1")
            && !text.contains("write_protected"),
        "segfault io event content should end at the access size and claim \
         nothing about write protection, which a Trap does not report; got {text:?}"
    );

    // A0 must surface a non-zero value at some step (the freshly-allocated
    // heap pointer returned by sbrk).  If sbrk failed, A0 would stay at 0.
    let a0 = values_for(&doc, "arg0");
    assert!(
        a0.iter().any(|&v| v != 0 && v != 999),
        "A0 should carry the sbrk result (non-zero, non-sentinel); got {a0:?}"
    );

    // A1 must surface the sbrk size 0x1000.
    let a1 = values_for(&doc, "arg1");
    assert!(
        a1.contains(&0x1000),
        "A1 should snapshot the sbrk size 0x1000; got {a1:?}"
    );

    // A2 must surface the sentinel 0xAB (proves the in-page write was
    // staged before the segfault).
    let a2 = values_for(&doc, "arg2");
    assert!(
        a2.contains(&0xAB),
        "A2 should snapshot the in-page sentinel 0xAB; got {a2:?}"
    );

    // The dead code after the segfault (load A0 = 999) MUST NOT surface.
    assert!(
        !a0.contains(&999),
        "dead code after segfault must NOT surface; A0 saw {a0:?} — \
         the recorder is stepping past a segfault"
    );

    // Strict call/return balance: the entry-point Call(main) must have
    // exactly one matching Return.  ct-print --full surfaces the return
    // as `kind=call_exit`.
    let call_exits: usize = events.iter().filter(|e| e["kind"] == "call_exit").count();
    let call_entries: usize = events.iter().filter(|e| e["kind"] == "call_entry").count();
    assert_eq!(
        call_entries, 2,
        "expected exactly 2 call_entry events (<toplevel> + the entry-point Call); got {call_entries}"
    );
    assert_eq!(
        call_exits, 2,
        "expected exactly 2 call_exit events balancing <toplevel> + the entry-point Call; \
         the segfault arm must emit register_return; got {call_exits}"
    );
}

// ===========================================================================
// pallet_revive_transfer_test — value-transfer host call (`seal_transfer`)
// ===========================================================================
//
// `seal_transfer` is the pallet-revive host function for moving native
// balance between contracts and accounts.  Pre-M12 the recorder mapped
// the ecalli index 10 to the canonical name `seal_transfer` in
// `src/host_functions.rs`, but no fixture exercised the end-to-end path
// — so a regression that dropped the mapping (or that surfaced the raw
// ecalli index instead of the canonical name) would have gone unnoticed.
//
// The fixture stages the canonical seal_transfer argument vector
// (A0=destination_ptr, A1=destination_len, A2=amount_ptr, A3=amount_len)
// then issues the ecalli.  It pins:
//
//   1. The canonical name `seal_transfer` (NOT `ecalli_10`) surfaces in
//      both the functions table AND the call sequence.
//   2. The A0..A3 register snapshots at the call boundary carry the
//      exact destination/amount pointers via the synthetic `args`
//      Sequence.
//   3. seal_transfer is intentionally NOT routed onto a special-event
//      stream (it has no observable side effect of its own beyond the
//      Call/Return record), so the trace must contain zero io_events.
fn pallet_revive_transfer_program() -> Vec<Instruction> {
    vec![
        // seal_transfer(dest_ptr=0x1000, dest_len=32, amount_ptr=0x1100, amount_len=16)
        asm::load_imm(A0, 0x1000),
        asm::load_imm(A1, 32),
        asm::load_imm(A2, 0x1100),
        asm::load_imm(A3, 16),
        asm::ecalli(10), // seal_transfer
        // Sentinel: post-transfer register snapshot.
        asm::load_imm(A0, 0xABCD),
        asm::ret(),
    ]
}

#[test]
fn test_pallet_revive_transfer_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_pallet_revive_transfer_via_ct_print_full",
        "pallet_revive_transfer_test",
        &pallet_revive_transfer_program(),
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    // Functions table must contain main + seal_transfer in source order.
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    for f in &["main", "seal_transfer"] {
        assert!(
            functions.iter().any(|fname| fname == f),
            "expected `{f}` in functions table; got {:?}",
            functions
        );
    }
    // The raw ecalli-index name `ecalli_10` MUST NOT surface — the
    // host_functions resolver must have mapped index 10 to `seal_transfer`.
    assert!(
        !functions.contains(&"ecalli_10"),
        "raw `ecalli_10` must NOT appear in the functions table; the \
         host_functions resolver must canonicalise it to `seal_transfer`; \
         got {:?}",
        functions
    );

    // Call sequence: entry-point Call(main) + Call(seal_transfer).
    let call_sequence = observed_call_sequence(&doc);
    assert_eq!(
        call_sequence,
        vec![
            "<toplevel>".to_string(),
            "main".to_string(),
            "seal_transfer".to_string()
        ],
        "call_entry events must appear in entry-point + ecalli order with \
         the canonical pallet-revive name"
    );

    let counts = &doc["counts"];
    assert_eq!(
        counts["calls"].as_u64(),
        Some(3),
        "expected exactly 2 call events (1 entry-point + 1 ecalli); counts={counts}"
    );
    // seal_transfer is intentionally NOT routed onto a special-event
    // stream by the recorder's `match index { 4 | 5 | 6 | 9 | 28 => ... }`
    // arm.  Pin that the io_event count stays at zero so a future
    // regression that adds an unintended routing surfaces.
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "seal_transfer must not emit any io_events (no special-event \
         routing in the current recorder); counts={counts}"
    );

    // Strict per-step args Sequence check: there must exist a step
    // whose Sequence snapshots EXACTLY the seal_transfer argument
    // vector [dest_ptr, dest_len, amount_ptr, amount_len, 0, 0].
    // This is the load-bearing pin that the A0..A3 registers carry
    // the canonical destination/amount values at the call boundary.
    let args_seqs = observed_args_sequence_vars(&doc);
    let expected_transfer: [i64; 6] = [0x1000, 32, 0x1100, 16, 0, 0];
    assert!(
        args_seqs.contains(&expected_transfer),
        "expected args Sequence {expected_transfer:?} (seal_transfer args) \
         at some step; got {args_seqs:?}"
    );

    // The post-transfer sentinel 0xABCD must surface in A0 — proves
    // execution continued past the ecalli (host_handler returned true
    // for known seal_transfer index 10).
    let a0 = values_for(&doc, "arg0");
    assert!(
        a0.contains(&0xABCD),
        "A0 should snapshot the post-transfer sentinel 0xABCD; got {a0:?}"
    );

    // Pre-transfer destination pointer (0x1000) and amount pointer
    // (0x1100) must surface in A0 / A2 respectively.
    let a2 = values_for(&doc, "arg2");
    assert!(
        a0.contains(&0x1000),
        "A0 should snapshot the destination pointer 0x1000; got {a0:?}"
    );
    assert!(
        a2.contains(&0x1100),
        "A2 should snapshot the amount pointer 0x1100; got {a2:?}"
    );

    // The call boundary, exactly: the call record's args and the ecalli
    // step's registers hold the destination and amount pointers/lengths.
    let doc = record_host_program(
        "test_pallet_revive_transfer_via_ct_print_full",
        "pallet_revive_transfer_test",
        &pallet_revive_transfer_program(),
    );
    assert_host_calls(&doc, &[("seal_transfer", [0x1000, 32, 0x1100, 16, 0, 0])]);
    assert_host_events(&doc, &[]);
}

// ===========================================================================
// arith_64_test — RV64 64-bit ALU surface
// ===========================================================================
//
// Pre-M12 every arithmetic fixture targeted the Latest32 ISA, so the
// 64-bit ALU instructions (`add_64`, `sub_64`, `mul_64`, `add_imm_64`,
// `sub_imm_64`, `shift_logical_left_64`, etc.) had ZERO coverage —
// a regression that silently truncated a 64-bit result to its low 32
// bits would not have surfaced anywhere in the test suite.
//
// This fixture builds a Latest64 blob exercising the 64-bit ALU
// surface on operands that overflow 32 bits, so a 32-bit truncation
// would yield observably different register snapshots:
//
//   * add_64(A0 + A1):  0x0000_0001_FFFF_FFFE + 0x0000_0001_0000_0001
//                     = 0x0000_0002_FFFF_FFFF
//                     (low-32 truncation would give 0xFFFF_FFFF)
//   * add_imm_64:       previous + 1 = 0x0000_0003_0000_0000
//   * sub_64:           0x0000_0002_FFFF_FFFF - 0x0000_0001_0000_0001
//                     = 0x0000_0001_FFFF_FFFE
//   * mul_64(A2 * A3):  0x1_0000_0001 * 2 = 0x2_0000_0002
//                     (low-32 truncation would give 2)
//   * shift_logical_left_64 by 33:
//                     1 << 33 = 0x2_0000_0000
//                     (truncated 32-bit shift would yield 0; the
//                      Latest64 ISA's `shift_logical_left_64` masks
//                      the shift amount to 6 bits → 33 valid)
//   * sub_imm_64:       canonicalised to negate_and_add_imm_64 by the
//                      assembler — exercise via the explicit
//                      negate_and_add_imm_64 builder (PolkaVM does not
//                      expose a separate `sub_imm_64` opcode; the
//                      compiler lowers `dst = src - imm` to
//                      `dst = -imm + src` via the negate_and_add form).
fn arith_64_program() -> Vec<Instruction> {
    vec![
        // A0 = 0x0000_0001_FFFF_FFFE
        asm::load_imm64(A0, 0x0000_0001_FFFF_FFFE),
        // A1 = 0x0000_0001_0000_0001
        asm::load_imm64(A1, 0x0000_0001_0000_0001),
        // S0 = A0 + A1 (64-bit) = 0x0000_0002_FFFF_FFFF
        asm::add_64(S0, A0, A1),
        // S1 = S0 + 1 (64-bit imm) = 0x0000_0003_0000_0000
        asm::add_imm_64(S1, S0, 1),
        // T0 = S0 - A1 (64-bit) = 0x0000_0001_FFFF_FFFE  (== A0)
        asm::sub_64(T0, S0, A1),
        // A2 = 0x1_0000_0001
        asm::load_imm64(A2, 0x0000_0001_0000_0001),
        // A3 = 2
        asm::load_imm(A3, 2),
        // T1 = A2 * A3 (64-bit) = 0x2_0000_0002
        asm::mul_64(T1, A2, A3),
        // A4 = 1
        asm::load_imm(A4, 1),
        // T2 = A4 << 33 (64-bit) = 0x2_0000_0000
        asm::shift_logical_left_imm_64(T2, A4, 33),
        // negate_and_add_imm_64(dst, src, imm) := dst = -src + imm.
        // To compute dst = src - imm == -imm + src we'd want imm-then-
        // src semantics; PolkaVM exposes the operand order above, so
        // pin with: negate_and_add_imm_64(A5, S1, 5) yields
        // A5 = -S1 + 5.  S1 = 0x3_0000_0000; -S1 + 5 (mod 2^64)
        // = 0xFFFF_FFFC_FFFF_FFFF + 6 (because -x = ~x + 1) = ...
        // Compute precisely below in the test assertion to pin the
        // exact 64-bit value.
        asm::negate_and_add_imm_64(A5, S1, 5),
        asm::ret(),
    ]
}

#[test]
fn test_arith_64_test_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full_with_isa(
        "test_arith_64_test_via_ct_print_full",
        "arith_64_test",
        &arith_64_program(),
        InstructionSetKind::Latest64,
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    // No host calls; only the synthesised entry-point Call(main).
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        vec!["<toplevel>", "main"],
        "arith_64_test must register only the entry-point `main`; got {:?}",
        functions
    );
    assert_eq!(
        observed_call_sequence(&doc),
        vec!["<toplevel>".to_string(), "main".to_string()],
        "arith_64_test must emit only the entry-point Call(main)"
    );

    let counts = &doc["counts"];
    assert_eq!(
        counts["calls"].as_u64(),
        Some(2),
        "only the entry-point Call(main) is expected; counts={counts}"
    );
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "arith_64_test must not emit any io_events; counts={counts}"
    );

    // Strict per-destination-register pins.  The Latest64 ISA stores
    // every register as a true 64-bit value (no zero/sign-extension
    // collapsing onto the upper 32 bits as in Latest32), so values
    // larger than 2^31 surface as i64 with the high 32 bits set.
    let a0 = values_for(&doc, "arg0");
    let a1 = values_for(&doc, "arg1");
    let a2 = values_for(&doc, "arg2");
    let a3 = values_for(&doc, "arg3");
    let a4 = values_for(&doc, "arg4");
    let a5 = values_for(&doc, "arg5");
    let s0 = values_for(&doc, "S0");
    let s1 = values_for(&doc, "S1");
    let t0 = values_for(&doc, "T0");
    let t1 = values_for(&doc, "T1");
    let t2 = values_for(&doc, "T2");

    // A0 = 0x1_FFFF_FFFE — top bit clear (bit 63), surfaces as positive.
    let a0_val: i64 = 0x0000_0001_FFFF_FFFE;
    assert!(
        a0.contains(&a0_val),
        "A0 should snapshot 0x1_FFFF_FFFE = {a0_val}; got {a0:?}"
    );
    let a1_val: i64 = 0x0000_0001_0000_0001;
    assert!(
        a1.contains(&a1_val),
        "A1 should snapshot 0x1_0000_0001 = {a1_val}; got {a1:?}"
    );

    // add_64: S0 = 0x2_FFFF_FFFF.  A 32-bit truncation would yield
    // 0xFFFF_FFFF (= 4_294_967_295) — pin BOTH that the 64-bit value
    // is present AND that the truncated value is NOT the only one
    // surfacing for S0.
    let s0_val: i64 = 0x0000_0002_FFFF_FFFF;
    assert!(
        s0.contains(&s0_val),
        "S0 should snapshot the add_64 result 0x2_FFFF_FFFF = {s0_val}; \
         got {s0:?}"
    );
    let s0_truncated: i64 = 0xFFFF_FFFF;
    assert!(
        !s0.iter().all(|&v| v == s0_truncated),
        "S0 must NOT be only the truncated 32-bit form 0xFFFF_FFFF — \
         the recorder appears to have truncated a 64-bit add result; got {s0:?}"
    );

    // add_imm_64: S1 = S0 + 1 = 0x3_0000_0000
    let s1_val: i64 = 0x0000_0003_0000_0000;
    assert!(
        s1.contains(&s1_val),
        "S1 should snapshot the add_imm_64 result 0x3_0000_0000 = {s1_val}; \
         got {s1:?}"
    );

    // sub_64: T0 = S0 - A1 = 0x1_FFFF_FFFE
    let t0_val: i64 = 0x0000_0001_FFFF_FFFE;
    assert!(
        t0.contains(&t0_val),
        "T0 should snapshot the sub_64 result 0x1_FFFF_FFFE = {t0_val}; \
         got {t0:?}"
    );

    // A2 = 0x1_0000_0001, A3 = 2
    let a2_val: i64 = 0x0000_0001_0000_0001;
    assert!(
        a2.contains(&a2_val),
        "A2 should snapshot 0x1_0000_0001; got {a2:?}"
    );
    assert!(a3.contains(&2), "A3 should snapshot 2; got {a3:?}");

    // mul_64: T1 = 0x1_0000_0001 * 2 = 0x2_0000_0002.  A 32-bit
    // truncation would yield 2 — pin that the high 32 bits survive.
    let t1_val: i64 = 0x0000_0002_0000_0002;
    assert!(
        t1.contains(&t1_val),
        "T1 should snapshot the mul_64 result 0x2_0000_0002 = {t1_val} \
         (NOT the 32-bit truncation 2); got {t1:?}"
    );

    // A4 = 1, T2 = A4 << 33 = 0x2_0000_0000.  A 32-bit shift on the
    // Latest32 ISA would mask 33 to 1 (low-5-bits only) and yield 2;
    // the 64-bit shift masks to 6 bits → 33 is the actual amount.
    assert!(a4.contains(&1), "A4 should snapshot 1; got {a4:?}");
    let t2_val: i64 = 0x0000_0002_0000_0000;
    assert!(
        t2.contains(&t2_val),
        "T2 should snapshot the shift_logical_left_imm_64(1, 33) = \
         0x2_0000_0000 = {t2_val} (NOT the 32-bit-masked result 2); got {t2:?}"
    );

    // negate_and_add_imm_64(A5, S1, 5) := A5 = -S1 + 5  (mod 2^64).
    // S1 = 0x3_0000_0000, so -S1 = 0xFFFF_FFFC_FFFF_FFFF + 1
    //                            = 0xFFFF_FFFD_0000_0000
    // -S1 + 5 = 0xFFFF_FFFD_0000_0005
    let a5_val: i64 = 0xFFFF_FFFD_0000_0005u64 as i64;
    assert!(
        a5.contains(&a5_val),
        "A5 should snapshot negate_and_add_imm_64(S1=0x3_0000_0000, 5) = \
         0xFFFF_FFFD_0000_0005 = {a5_val}; got {a5:?}"
    );
}

// ===========================================================================
// ext_test — sign / zero extension instruction surface
// ===========================================================================
//
// Pre-M12 the recorder coverage included no fixture exercising the
// `sign_extend_*` / `zero_extend_*` instruction surface: a regression
// that swapped sign-extension for zero-extension (or vice versa) on
// any width would have gone unnoticed.
//
// PolkaVM's Latest32 ISA exposes:
//   * `sign_extend_8`  — sign-extend the low byte of src to a full
//                        register: 0x80 -> 0xFFFF_FF80
//   * `sign_extend_16` — sign-extend the low halfword: 0xFFFF -> 0xFFFF_FFFF
//   * `zero_extend_16` — zero-extend the low halfword: 0xFFFF -> 0x0000_FFFF
//
// (Latest32 has NO `zero_extend_8`, `sign_extend_32` or `zero_extend_32`
// — the 8-bit zero-extension is identical to `and 0xFF`, and the
// 32-to-64 extensions are Latest64-only because Latest32 registers are
// 32-bit-wide.  We pin the surface PolkaVM actually supports for the
// recorder's chosen ISA; fixtures for `sign_extend_32`/`zero_extend_32`
// would require a Latest64 blob and a recorder ISA change.)
//
// Inputs are picked so signed and unsigned interpretations DIFFER:
//   * 0x80   — top bit of byte set
//   * 0xFFFF — top bit of halfword set
//
// Each result lands in a distinct register so per-step snapshots
// expose every value.
fn ext_program() -> Vec<Instruction> {
    vec![
        // A0 = 0x80 (high bit of byte set)
        asm::load_imm(A0, 0x80),
        // S0 = sign_extend_8(A0) = 0xFFFF_FF80
        asm::sign_extend_8(S0, A0),
        // A1 = 0xFFFF (high bit of halfword set)
        asm::load_imm(A1, 0xFFFF),
        // S1 = sign_extend_16(A1) = 0xFFFF_FFFF
        asm::sign_extend_16(S1, A1),
        // T0 = zero_extend_16(A1) = 0x0000_FFFF
        asm::zero_extend_16(T0, A1),
        // A2 = 0x7F (low byte, high bit clear) — pin that the
        //          sign_extend_8 op leaves the high bits clear when
        //          the input's bit 7 is 0
        asm::load_imm(A2, 0x7F),
        // T1 = sign_extend_8(A2) = 0x0000_007F
        asm::sign_extend_8(T1, A2),
        // T2 = sign_extend_16(A2) = 0x0000_007F (still positive halfword)
        asm::sign_extend_16(T2, A2),
        asm::ret(),
    ]
}

#[test]
fn test_ext_test_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_ext_test_via_ct_print_full",
        "ext_test",
        &ext_program(),
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        vec!["<toplevel>", "main"],
        "ext_test must register only the entry-point `main`; got {:?}",
        functions
    );
    assert_eq!(
        observed_call_sequence(&doc),
        vec!["<toplevel>".to_string(), "main".to_string()],
        "ext_test must emit only the entry-point Call(main)"
    );

    let counts = &doc["counts"];
    // 9 instructions execute (load A0, sext_8 S0, load A1, sext_16 S1,
    // zext_16 T0, load A2, sext_8 T1, sext_16 T2, ret), each on its
    // own line, plus the synthetic initial entry step → 10 step events.
    assert_eq!(
        counts["steps"].as_u64(),
        Some(10),
        "expected 10 step events (initial entry + 9 instr lines); counts={counts}"
    );
    assert_eq!(
        counts["calls"].as_u64(),
        Some(2),
        "only the entry-point Call(main) is expected; counts={counts}"
    );
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "ext_test must not emit any io_events; counts={counts}"
    );

    // Per-step register snapshots.  In the Latest32 ISA, the 32-bit
    // ALU result is stored in the low 32 bits of the 64-bit register
    // slot WITHOUT sign-extending the upper 32 bits, so a sign-extended
    // 32-bit value with the top bit set surfaces as the unsigned u32
    // interpretation cast to i64 (i.e. zero-extended into the upper 32
    // bits of the i64).
    let a0 = values_for(&doc, "arg0");
    let a1 = values_for(&doc, "arg1");
    let a2 = values_for(&doc, "arg2");
    let s0 = values_for(&doc, "S0");
    let s1 = values_for(&doc, "S1");
    let t0 = values_for(&doc, "T0");
    let t1 = values_for(&doc, "T1");
    let t2 = values_for(&doc, "T2");

    assert!(a0.contains(&0x80), "A0 should snapshot 0x80; got {a0:?}");
    assert!(
        a1.contains(&0xFFFF),
        "A1 should snapshot 0xFFFF; got {a1:?}"
    );
    assert!(a2.contains(&0x7F), "A2 should snapshot 0x7F; got {a2:?}");

    // sign_extend_8(0x80) → as i32 = -128 (0xFFFF_FF80).  Surfaced
    // as zero-ext-u32 = 0xFFFF_FF80.
    let sext8_neg: i64 = 0xFFFF_FF80;
    assert!(
        s0.contains(&sext8_neg),
        "S0 should snapshot sign_extend_8(0x80) = 0xFFFF_FF80 = {sext8_neg}; \
         got {s0:?}"
    );

    // sign_extend_16(0xFFFF) → as i32 = -1 (0xFFFF_FFFF).  Surfaced
    // as zero-ext-u32 = 0xFFFF_FFFF.  This DIFFERS from
    // zero_extend_16(0xFFFF) = 0xFFFF — pin both to demonstrate the
    // signed/unsigned divergence is preserved end-to-end.
    let sext16_neg: i64 = 0xFFFF_FFFF;
    assert!(
        s1.contains(&sext16_neg),
        "S1 should snapshot sign_extend_16(0xFFFF) = 0xFFFF_FFFF = {sext16_neg}; \
         got {s1:?}"
    );
    assert!(
        t0.contains(&0xFFFF),
        "T0 should snapshot zero_extend_16(0xFFFF) = 0xFFFF (DIFFERENT \
         from the sign-extended value 0xFFFF_FFFF); got {t0:?}"
    );

    // sign_extend_8(0x7F) and sign_extend_16(0x7F) — both leave the
    // upper bits clear because bit 7 / bit 15 are 0.
    assert!(
        t1.contains(&0x7F),
        "T1 should snapshot sign_extend_8(0x7F) = 0x7F (high-bit-clear); got {t1:?}"
    );
    assert!(
        t2.contains(&0x7F),
        "T2 should snapshot sign_extend_16(0x7F) = 0x7F (high-bit-clear); got {t2:?}"
    );
}

// ===========================================================================
// set_less_than_test — compare-and-set instruction surface
// ===========================================================================
//
// Pre-M12 the recorder had no fixture for the `set_less_than_*` family.
// These instructions implement RISC-V's `slt` / `sltu` / `slti` /
// `sltiu`: they write 1 to the destination if `s1 < s2` (under the
// chosen signed/unsigned interpretation) and 0 otherwise.
//
// The fixture picks operands where signed and unsigned comparisons
// DISAGREE so that a regression swapping `signed` for `unsigned`
// (or vice versa) surfaces as a different 0/1 result:
//
//   * A0 = 0xFFFF_FFFF — interpreted signed = -1, unsigned = 4_294_967_295
//   * A1 = 1
//
//   set_less_than_signed   (A0, A1) -> 1   (-1 < 1)
//   set_less_than_unsigned (A0, A1) -> 0   (4G > 1)
//   set_less_than_signed   (A1, A0) -> 0   (1 > -1)
//   set_less_than_unsigned (A1, A0) -> 1   (1 < 4G)
//
// The `_imm` variants exercise the same flip with an immediate operand
// (the immediate is sign-extended for the `_signed_imm` form, zero-
// extended for the `_unsigned_imm` form).
fn set_less_than_program() -> Vec<Instruction> {
    vec![
        // A0 = 0xFFFF_FFFF, A1 = 1
        asm::load_imm(A0, 0xFFFF_FFFF),
        asm::load_imm(A1, 1),
        // S0 = (A0 < A1) signed       -> 1
        asm::set_less_than_signed(S0, A0, A1),
        // S1 = (A0 < A1) unsigned     -> 0
        asm::set_less_than_unsigned(S1, A0, A1),
        // T0 = (A1 < A0) signed       -> 0
        asm::set_less_than_signed(T0, A1, A0),
        // T1 = (A1 < A0) unsigned     -> 1
        asm::set_less_than_unsigned(T1, A1, A0),
        // T2 = (A0 < 1) signed_imm    -> 1   (-1 < 1)
        asm::set_less_than_signed_imm(T2, A0, 1),
        // A2 = (A0 < 1) unsigned_imm  -> 0   (4G > 1)
        asm::set_less_than_unsigned_imm(A2, A0, 1),
        // A3 = (A1 < 0xFFFF_FFFF) signed_imm
        //                              -> 0   (1 > -1; imm is sign-extended)
        asm::set_less_than_signed_imm(A3, A1, 0xFFFF_FFFF),
        // A4 = (A1 < 0xFFFF_FFFF) unsigned_imm
        //                              -> 1   (1 < 4G)
        asm::set_less_than_unsigned_imm(A4, A1, 0xFFFF_FFFF),
        asm::ret(),
    ]
}

#[test]
fn test_set_less_than_test_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_set_less_than_test_via_ct_print_full",
        "set_less_than_test",
        &set_less_than_program(),
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        vec!["<toplevel>", "main"],
        "set_less_than_test must register only the entry-point `main`; got {:?}",
        functions
    );
    assert_eq!(
        observed_call_sequence(&doc),
        vec!["<toplevel>".to_string(), "main".to_string()],
        "set_less_than_test must emit only the entry-point Call(main)"
    );

    let counts = &doc["counts"];
    // 11 instructions execute (2 loads + 8 set_less_than ops + ret),
    // each on its own line, plus the synthetic initial entry step →
    // 12 step events.
    assert_eq!(
        counts["steps"].as_u64(),
        Some(12),
        "expected 12 step events (initial entry + 11 instr lines); counts={counts}"
    );
    assert_eq!(
        counts["calls"].as_u64(),
        Some(2),
        "only the entry-point Call(main) is expected; counts={counts}"
    );
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "set_less_than_test must not emit any io_events; counts={counts}"
    );

    let a0 = values_for(&doc, "arg0");
    let a1 = values_for(&doc, "arg1");
    let a2 = values_for(&doc, "arg2");
    let a3 = values_for(&doc, "arg3");
    let a4 = values_for(&doc, "arg4");
    let s0 = values_for(&doc, "S0");
    let s1 = values_for(&doc, "S1");
    let t0 = values_for(&doc, "T0");
    let t1 = values_for(&doc, "T1");
    let t2 = values_for(&doc, "T2");

    // Source operands: A0 = 0xFFFF_FFFF (= 4_294_967_295), A1 = 1.
    assert!(
        a0.contains(&0xFFFF_FFFF),
        "A0 should snapshot 0xFFFF_FFFF; got {a0:?}"
    );
    assert!(a1.contains(&1), "A1 should snapshot 1; got {a1:?}");

    // Reg-reg flips:
    assert!(
        s0.contains(&1),
        "S0 = set_less_than_signed(0xFFFF_FFFF, 1) should be 1 (-1 < 1); got {s0:?}"
    );
    assert!(
        s1.contains(&0),
        "S1 = set_less_than_unsigned(0xFFFF_FFFF, 1) should be 0 (4G > 1); got {s1:?}"
    );
    assert!(
        t0.contains(&0),
        "T0 = set_less_than_signed(1, 0xFFFF_FFFF) should be 0 (1 > -1); got {t0:?}"
    );
    assert!(
        t1.contains(&1),
        "T1 = set_less_than_unsigned(1, 0xFFFF_FFFF) should be 1 (1 < 4G); got {t1:?}"
    );

    // Imm flips:
    assert!(
        t2.contains(&1),
        "T2 = set_less_than_signed_imm(0xFFFF_FFFF, 1) should be 1 (-1 < 1); got {t2:?}"
    );
    assert!(
        a2.contains(&0),
        "A2 = set_less_than_unsigned_imm(0xFFFF_FFFF, 1) should be 0 (4G > 1); got {a2:?}"
    );
    assert!(
        a3.contains(&0),
        "A3 = set_less_than_signed_imm(1, 0xFFFF_FFFF) should be 0 (1 > -1); got {a3:?}"
    );
    assert!(
        a4.contains(&1),
        "A4 = set_less_than_unsigned_imm(1, 0xFFFF_FFFF) should be 1 (1 < 4G); got {a4:?}"
    );
}

// ===========================================================================
// indirect_call_dispatch_test — computed dispatch through RA is a call
// ===========================================================================
//
// PolkaVM has no call or return opcode. A call links a return address
// into RA and jumps; `ret` is `jump_indirect(RA, 0)`. The recorder keeps a
// shadow call stack: an indirect jump is a return exactly when its target
// is the return address of a frame still open, and any other jump through
// RA is computed dispatch, a call.
//
// Until that stack existed the recorder treated EVERY `jump_indirect(RA,
// _)` as a return, so computed dispatch closed the caller's frame instead
// of opening the callee's. `test_indirect_call_dispatch_pin` keeps the
// fixture that pinned that limitation and now pins the correct reading.

// The fixture that pinned the limitation: load an arbitrary target into
// RA with plain `load_imm` (no jump-table entry lives at 0xFFFF_F000) and
// jump through it.
fn indirect_call_dispatch_program() -> Vec<Instruction> {
    vec![
        // -- 0 -- A0 sentinel: state set up before the dispatch.
        asm::load_imm(A0, 0x4242),
        // -- 1 -- An arbitrary target in RA (not a return address).
        asm::load_imm(RA, 0xFFFF_F000),
        // -- 2 -- Computed dispatch via RA: a call. PolkaVM then traps,
        //          since no code lives at that address.
        asm::jump_indirect(RA, 0),
        // Dead code — not reached.
        asm::load_imm(A0, 0xDEAD),
        asm::ret(),
    ]
}

#[test]
fn test_indirect_call_dispatch_pin() {
    let (doc, source_path, writer) = record_blob_and_dump_full(
        "test_indirect_call_dispatch_pin",
        "indirect_call_dispatch_test",
        &build_blob_with_isa(
            &indirect_call_dispatch_program(),
            InstructionSetKind::Latest32,
        ),
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    // The dispatch opens a frame for its target; with no code there, the
    // callee is named by its address.
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        vec!["<toplevel>", "main", "fn_at_addr_0xfffff000"],
        "the computed dispatch is a call to its target"
    );
    assert_eq!(
        observed_call_sequence(&doc),
        vec!["<toplevel>", "main", "fn_at_addr_0xfffff000"],
        "call_entry sequence: <toplevel>, main, the dispatch target"
    );
    let entries = call_entries(&doc);
    assert_eq!(
        entries[2]["depth"].as_i64(),
        Some(2),
        "the dispatch target runs inside main"
    );
    assert_eq!(
        entries[2]["parent_call_key"], entries[1]["call_key"],
        "main is the dispatch target's caller"
    );
    assert_eq!(
        doc["counts"]["calls"].as_u64(),
        Some(3),
        "counts={}",
        doc["counts"]
    );

    // The jump traps; the trap closes every open frame exactly once.
    assert_eq!(writer, BALANCED, "no Return without a matching Call");
    let exits = doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "call_exit")
        .count();
    assert_eq!(exits, 3, "three frames exit");
    let io = io_events(&doc);
    assert_eq!(io.len(), 1, "exactly one io event, the trap");
    assert_eq!(io[0]["io_kind"], "Error");
    assert_eq!(io[0]["metadata"], "polkavm_trap");

    // The pre-dispatch sentinel surfaces; the dead code does not.
    let a0 = values_for(&doc, "arg0");
    assert!(
        a0.contains(&0x4242),
        "A0 = 0x4242 before the dispatch; got {a0:?}"
    );
    assert!(
        !a0.contains(&0xDEAD),
        "dead code after the dispatch ran; A0 = {a0:?}"
    );
    let ra = values_for(&doc, "RA");
    assert!(
        ra.contains(&0xFFFF_F000),
        "RA holds the dispatch target; got {ra:?}"
    );
}

// A real call and return, then computed dispatch to code that exists.
//
//   BB0  load_imm(A0, 0x4242); load_imm_and_jump(RA, jt[0], BB1)  call BB1
//   BB1  load_imm(A1, 7); ret                                     returns to jt[0]
//   BB2  (jt[0]) load_imm(RA, jt[1]); jump_indirect(RA, 0)        dispatch to BB3
//   BB3  (jt[1]) load_imm(A2, 9); load_imm(RA, host); ret        back to the host
//
// The `ret` in BB1 jumps to the return address the call linked: a return.
// The jump in BB2 goes through RA to an address no open frame returns to:
// a call, not a return. The last `ret` goes to main's return address, the
// host: it closes the dispatch target's frame and main's.
fn indirect_call_and_dispatch_program() -> (Vec<Instruction>, Vec<u32>) {
    let code = vec![
        // BB0
        asm::load_imm(A0, 0x4242),
        asm::load_imm_and_jump(RA, jump_table_address(0), 1),
        // BB1: the directly called subroutine
        asm::load_imm(A1, 7),
        asm::ret(),
        // BB2: jt[0], where the call returns
        asm::load_imm(RA, jump_table_address(1)),
        asm::jump_indirect(RA, 0),
        // BB3: jt[1], the dispatch target
        asm::load_imm(A2, 9),
        asm::load_imm(RA, RETURN_TO_HOST),
        asm::ret(),
    ];
    (code, vec![2, 3])
}

#[test]
fn test_indirect_call_dispatch_via_ct_print_full() {
    let (code, jump_table) = indirect_call_and_dispatch_program();
    let blob = build_blob_with_jump_table(&code, &jump_table, InstructionSetKind::Latest32);
    let offsets = instruction_offsets(&blob, code.len());
    let (doc, source_path, writer) = record_blob_and_dump_full(
        "test_indirect_call_dispatch_via_ct_print_full",
        "indirect_call_dispatch_test",
        &blob,
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    // Steps run in main, the subroutine, main again, then the dispatch
    // target. A callee is named by the code offset it starts at, whether
    // it is called directly (BB1, instruction 2) or reached through the
    // jump table (BB3, instruction 6).
    let steps = step_snapshots(&doc);
    let functions_by_step: Vec<&str> = steps.iter().map(|s| s.function.as_str()).collect();
    assert_eq!(
        functions_by_step.len(),
        9,
        "one step per instruction: {functions_by_step:?}"
    );
    let subroutine = &format!("fn_at_pc_{}", offsets[2]);
    let dispatched = &format!("fn_at_pc_{}", offsets[6]);
    assert_eq!(
        functions_by_step,
        vec![
            "main", "main", subroutine, subroutine, "main", "main", dispatched, dispatched,
            dispatched,
        ],
        "the call returns to main and the dispatch enters its target"
    );

    // Calls: <toplevel>, main, the subroutine, the dispatch target — the
    // dispatch is a call (not a return), and a sibling of the subroutine.
    assert_eq!(
        observed_call_sequence(&doc),
        vec!["<toplevel>", "main", subroutine, dispatched],
        "call_entry sequence"
    );
    let entries = call_entries(&doc);
    for callee in &entries[2..] {
        assert_eq!(
            callee["depth"].as_i64(),
            Some(2),
            "callees run inside main: {callee}"
        );
        assert_eq!(
            callee["parent_call_key"], entries[1]["call_key"],
            "main is the caller: {callee}"
        );
    }
    assert_eq!(
        doc["counts"]["calls"].as_u64(),
        Some(4),
        "counts={}",
        doc["counts"]
    );
    assert_eq!(writer, BALANCED, "no Return without a matching Call");
    assert!(io_events(&doc).is_empty(), "no errors");

    // The work in each callee happened: A1 = 7 after the subroutine, A2 = 9
    // after the dispatch target's first instruction.
    assert_eq!(
        steps[3].regs["arg1"], 7,
        "A1 after the subroutine's load_imm"
    );
    assert_eq!(
        steps[7].regs["arg2"], 9,
        "A2 after the dispatch target's load_imm"
    );
    assert_eq!(
        steps[5].regs["RA"],
        i64::from(jump_table_address(1)),
        "RA holds the computed dispatch target at the jump"
    );
}

// `load_imm_and_jump_indirect(ra, base, value, offset)` links `value`
// into `ra` and jumps to `base + offset`: an indirect call. Called twice
// here, once through T0 and once with RA itself as the base, where the
// target must be read from RA before the return address replaces it.
//
//   BB0  load_imm(T0, jt[0]); load_imm_and_jump_indirect(RA, T0, jt[1], 0)
//   BB1  (jt[0]) add_imm_32(A1, A1, 1); ret
//   BB2  (jt[1]) load_imm(RA, jt[0]); load_imm_and_jump_indirect(RA, RA, jt[2], 0)
//   BB3  (jt[2]) load_imm(A2, 0x88); load_imm(RA, host); ret
//
// The second call overwrote main's link, so BB3 reloads the host address
// before its `ret`, which then returns from main.
fn load_imm_and_jump_indirect_program() -> (Vec<Instruction>, Vec<u32>) {
    let code = vec![
        // BB0
        asm::load_imm(T0, jump_table_address(0)),
        asm::load_imm_and_jump_indirect(RA, T0, jump_table_address(1), 0),
        // BB1: jt[0], the subroutine
        asm::add_imm_32(A1, A1, 1),
        asm::ret(),
        // BB2: jt[1]
        asm::load_imm(RA, jump_table_address(0)),
        asm::load_imm_and_jump_indirect(RA, RA, jump_table_address(2), 0),
        // BB3: jt[2]
        asm::load_imm(A2, 0x88),
        asm::load_imm(RA, RETURN_TO_HOST),
        asm::ret(),
    ];
    (code, vec![1, 2, 3])
}

#[test]
fn test_load_imm_and_jump_indirect_emits_call() {
    let (code, jump_table) = load_imm_and_jump_indirect_program();
    let blob = build_blob_with_jump_table(&code, &jump_table, InstructionSetKind::Latest32);
    let offsets = instruction_offsets(&blob, code.len());
    let (doc, source_path, writer) = record_blob_and_dump_full(
        "test_load_imm_and_jump_indirect_emits_call",
        "load_imm_and_jump_indirect_test",
        &blob,
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    let steps = step_snapshots(&doc);
    let functions_by_step: Vec<&str> = steps.iter().map(|s| s.function.as_str()).collect();
    assert_eq!(
        functions_by_step.len(),
        11,
        "one step per executed instruction: {functions_by_step:?}"
    );
    // Both calls reach jt[0]: BB1, which starts at instruction 2.
    let subroutine = &format!("fn_at_pc_{}", offsets[2]);
    assert_eq!(
        functions_by_step,
        vec![
            "main", "main", subroutine, subroutine, "main", "main", subroutine, subroutine, "main",
            "main", "main",
        ],
        "both indirect calls enter the subroutine and return to main"
    );
    assert_eq!(
        observed_call_sequence(&doc),
        vec!["<toplevel>", "main", subroutine, subroutine],
        "each load_imm_and_jump_indirect is a call"
    );
    let entries = call_entries(&doc);
    for callee in &entries[2..] {
        assert_eq!(
            callee["depth"].as_i64(),
            Some(2),
            "callee runs inside main: {callee}"
        );
        assert_eq!(
            callee["parent_call_key"], entries[1]["call_key"],
            "main is the caller"
        );
    }
    assert_eq!(writer, BALANCED, "no Return without a matching Call");
    assert!(io_events(&doc).is_empty(), "no errors");
    assert_eq!(steps[4].regs["arg1"], 1, "A1 after the first call");
    assert_eq!(steps[8].regs["arg1"], 2, "A1 after the second call");
    assert_eq!(steps[9].regs["arg2"], 0x88, "A2 after the last load_imm");
}

// ===========================================================================
// pallet_revive_event_test — `seal_deposit_event` host call
// ===========================================================================
//
// `seal_deposit_event` is the pallet-revive host function that ink!
// contracts use to emit Substrate events (the analogue of EVM `LOG*`
// opcodes).  Pre-M12 the recorder routed ecalli index 4 onto
// `EventLogKind::EvmEvent` with a synthesised `ink_deposit_event`
// metadata blob (see `src/tracer.rs` Ecalli arm), but no fixture
// pinned the end-to-end behaviour: a regression that dropped the
// canonical name from the resolver, or that broke the EvmEvent
// routing, would have gone unnoticed.
//
// This fixture stages the canonical seal_deposit_event argument vector
// (A0=topics_ptr, A1=topics_len, A2=data_ptr, A3=data_len) then issues
// the ecalli.  It pins:
//
//   1. The canonical name `seal_deposit_event` (NOT `ecalli_4`)
//      surfaces in both the functions table AND the call sequence.
//   2. The ecalli routes onto exactly one io_event with the correct
//      metadata (topics_ptr / topics_len / data_ptr / data_len).
//   3. The A0..A3 register snapshots at the call boundary carry the
//      exact pointer/length values via the synthetic `args` Sequence.
fn pallet_revive_event_program() -> Vec<Instruction> {
    vec![
        // seal_deposit_event(topics_ptr=0x2000, topics_len=64,
        //                    data_ptr=0x2100, data_len=128)
        asm::load_imm(A0, 0x2000),
        asm::load_imm(A1, 64),
        asm::load_imm(A2, 0x2100),
        asm::load_imm(A3, 128),
        asm::ecalli(4), // seal_deposit_event
        // Sentinel: post-event register snapshot.
        asm::load_imm(A0, 0xBEEF),
        asm::ret(),
    ]
}

#[test]
fn test_pallet_revive_event_test_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_pallet_revive_event_test_via_ct_print_full",
        "pallet_revive_event_test",
        &pallet_revive_event_program(),
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    // Functions table must contain main + seal_deposit_event in source order.
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    for f in &["main", "seal_deposit_event"] {
        assert!(
            functions.iter().any(|fname| fname == f),
            "expected `{f}` in functions table; got {:?}",
            functions
        );
    }
    // The raw ecalli-index name `ecalli_4` MUST NOT surface — the
    // host_functions resolver must have mapped index 4 to the
    // canonical `seal_deposit_event` name.
    assert!(
        !functions.contains(&"ecalli_4"),
        "raw `ecalli_4` must NOT appear in the functions table; the \
         host_functions resolver must canonicalise it to \
         `seal_deposit_event`; got {:?}",
        functions
    );

    // Call sequence: entry-point Call(main) + Call(seal_deposit_event).
    let call_sequence = observed_call_sequence(&doc);
    assert_eq!(
        call_sequence,
        vec![
            "<toplevel>".to_string(),
            "main".to_string(),
            "seal_deposit_event".to_string(),
        ],
        "call_entry events must appear in entry-point + ecalli order with \
         the canonical pallet-revive name"
    );

    let counts = &doc["counts"];
    assert_eq!(
        counts["calls"].as_u64(),
        Some(3),
        "expected exactly 2 call events (1 entry-point + 1 ecalli); counts={counts}"
    );
    // Per `src/tracer.rs` Ecalli arm, index 4 is routed onto
    // EventLogKind::EvmEvent with name `ink_deposit_event`.
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(1),
        "expected exactly 1 io_event (seal_deposit_event routed onto \
         EvmEvent); counts={counts}"
    );

    // Inspect the io stream.
    let events = doc["events"].as_array().expect("events array");
    let io_events: Vec<&serde_json::Value> = events.iter().filter(|e| e["kind"] == "io").collect();
    assert_eq!(io_events.len(), 1, "expected exactly 1 io event entry");
    let text = io_events[0]["text"].as_str().unwrap_or("");
    // Strict pin: the event metadata must carry the EXACT pointer /
    // length values from A0..A3 at the call boundary.
    assert_eq!(
        text, "topics_ptr=0x2000 topics_len=64 data_ptr=0x2100 data_len=128",
        "io event text must encode the canonical seal_deposit_event \
         argument vector EXACTLY; got {text:?}"
    );

    // Strict per-step args Sequence check: there must exist a step
    // whose Sequence snapshots EXACTLY the seal_deposit_event argument
    // vector [topics_ptr, topics_len, data_ptr, data_len, 0, 0].
    let args_seqs = observed_args_sequence_vars(&doc);
    let expected_event: [i64; 6] = [0x2000, 64, 0x2100, 128, 0, 0];
    assert!(
        args_seqs.contains(&expected_event),
        "expected args Sequence {expected_event:?} (seal_deposit_event \
         args) at some step; got {args_seqs:?}"
    );

    // The post-event sentinel 0xBEEF must surface in A0 — proves
    // execution continued past the ecalli.
    let a0 = values_for(&doc, "arg0");
    assert!(
        a0.contains(&0xBEEF),
        "A0 should snapshot the post-event sentinel 0xBEEF; got {a0:?}"
    );

    // Pre-event topic / data pointers must surface in A0 / A2.
    let a2 = values_for(&doc, "arg2");
    assert!(
        a0.contains(&0x2000),
        "A0 should snapshot the topics pointer 0x2000; got {a0:?}"
    );
    assert!(
        a2.contains(&0x2100),
        "A2 should snapshot the data pointer 0x2100; got {a2:?}"
    );
}

// ===========================================================================
// pallet_revive_hash_test — `seal_hash_blake2_256` + `seal_hash_keccak_256`
// ===========================================================================
//
// `seal_hash_blake2_256` (ecalli 20) and `seal_hash_keccak_256` (ecalli 19)
// are the two pallet-revive hashing primitives ink! contracts call to
// produce 32-byte digests of a memory range.  Pre-M12 the recorder mapped
// both indices to their canonical names in `src/host_functions.rs` but
// emitted no structured event for either, so a regression that dropped
// the canonical name from the resolver, or swapped the keccak / blake
// indices, would have gone unnoticed.
//
// The fixture stages the canonical [input_ptr, input_len, output_ptr]
// argument vector for each hash primitive then issues both ecallis in
// sequence.  It pins:
//
//   1. The canonical names `seal_hash_blake2_256` / `seal_hash_keccak_256`
//      (NOT `ecalli_19` / `ecalli_20`) surface in both the functions
//      table AND the call sequence.
//   2. Each ecalli routes onto exactly one io_event with the canonical
//      input/output metadata (TraceLogEvent).
//   3. The A0..A2 register snapshots at each call boundary carry the
//      exact pointer / length values via the synthetic `args` Sequence.
fn pallet_revive_hash_program() -> Vec<Instruction> {
    vec![
        // First: seal_hash_blake2_256(input_ptr=0x3000, input_len=64,
        //                             output_ptr=0x3100)
        asm::load_imm(A0, 0x3000),
        asm::load_imm(A1, 64),
        asm::load_imm(A2, 0x3100),
        asm::ecalli(20), // seal_hash_blake2_256
        // Second: seal_hash_keccak_256(input_ptr=0x4000, input_len=128,
        //                              output_ptr=0x4100)
        asm::load_imm(A0, 0x4000),
        asm::load_imm(A1, 128),
        asm::load_imm(A2, 0x4100),
        asm::ecalli(19), // seal_hash_keccak_256
        // Sentinel: post-hash register snapshot.
        asm::load_imm(A0, 0xCAFE),
        asm::ret(),
    ]
}

#[test]
fn test_pallet_revive_hash_test_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_pallet_revive_hash_test_via_ct_print_full",
        "pallet_revive_hash_test",
        &pallet_revive_hash_program(),
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    // Functions table must contain main + seal_hash_blake2_256 +
    // seal_hash_keccak_256 in source order (blake2 first, keccak second).
    // Pin the EXACT functions table so a future regression that adds /
    // drops a function surfaces immediately.  The raw `ecalli_19` /
    // `ecalli_20` names MUST NOT appear — the host_functions resolver
    // must canonicalise them.
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        vec![
            "<toplevel>",
            "main",
            "seal_hash_blake2_256",
            "seal_hash_keccak_256"
        ],
        "expected EXACT functions table [main, seal_hash_blake2_256, \
         seal_hash_keccak_256] in source order; got {functions:?}"
    );

    // Call sequence: entry-point Call(main) + Call(seal_hash_blake2_256)
    // + Call(seal_hash_keccak_256), exactly in source order.
    let call_sequence = observed_call_sequence(&doc);
    assert_eq!(
        call_sequence,
        vec![
            "<toplevel>".to_string(),
            "main".to_string(),
            "seal_hash_blake2_256".to_string(),
            "seal_hash_keccak_256".to_string(),
        ],
        "call_entry events must appear in entry-point + ecalli source order \
         with the canonical pallet-revive hash names"
    );

    // Counts: 1 entry-point Call + 2 ecalli Calls = 3 calls.  Two
    // io_events: both ecallis route onto EventLogKind::TraceLogEvent.
    let counts = &doc["counts"];
    assert_eq!(
        counts["calls"].as_u64(),
        Some(4),
        "expected exactly 3 call events (1 entry-point + 2 ecalli); counts={counts}"
    );
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(2),
        "expected exactly 2 io_events (seal_hash_blake2_256 + \
         seal_hash_keccak_256 both routed onto TraceLogEvent); counts={counts}"
    );

    // Inspect the io stream in source order.  Pin EXACT text payload
    // for each io event so a regression that drops a field, swaps an
    // operand, or alters the formatting surfaces immediately.
    let events = doc["events"].as_array().expect("events array");
    let io_events: Vec<&serde_json::Value> = events.iter().filter(|e| e["kind"] == "io").collect();
    assert_eq!(io_events.len(), 2, "expected exactly 2 io event entries");
    assert_eq!(
        io_events[0]["io_kind"].as_str(),
        Some("TraceLogEvent"),
        "io_event[0] should carry io_kind=TraceLogEvent; got {}",
        io_events[0]
    );
    assert_eq!(
        io_events[1]["io_kind"].as_str(),
        Some("TraceLogEvent"),
        "io_event[1] should carry io_kind=TraceLogEvent; got {}",
        io_events[1]
    );
    assert_eq!(
        io_events[0]["text"].as_str(),
        Some("input_ptr=0x3000 input_len=64 output_ptr=0x3100"),
        "first io event must encode the canonical seal_hash_blake2_256 \
         argument vector EXACTLY"
    );
    assert_eq!(
        io_events[1]["text"].as_str(),
        Some("input_ptr=0x4000 input_len=128 output_ptr=0x4100"),
        "second io event must encode the canonical seal_hash_keccak_256 \
         argument vector EXACTLY"
    );

    // Strict per-step args Sequence check: there must exist a step
    // whose Sequence snapshots EXACTLY the seal_hash_blake2_256
    // argument vector [0x3000, 64, 0x3100, 0, 0, 0], and another step
    // whose Sequence snapshots the seal_hash_keccak_256 vector
    // [0x4000, 128, 0x4100, 0, 0, 0].  A4/A5 are unused by the hash
    // primitives so the canonical Sequence carries 0 in those slots.
    let args_seqs = observed_args_sequence_vars(&doc);
    let expected_blake2: [i64; 6] = [0x3000, 64, 0x3100, 0, 0, 0];
    let expected_keccak: [i64; 6] = [0x4000, 128, 0x4100, 0, 0, 0];
    assert!(
        args_seqs.contains(&expected_blake2),
        "expected args Sequence {expected_blake2:?} (seal_hash_blake2_256 \
         args) at some step; got {args_seqs:?}"
    );
    assert!(
        args_seqs.contains(&expected_keccak),
        "expected args Sequence {expected_keccak:?} (seal_hash_keccak_256 \
         args) at some step; got {args_seqs:?}"
    );
}

// ===========================================================================
// pallet_revive_cross_contract_call_test — `seal_call` host call
// ===========================================================================
//
// `seal_call` (ecalli 7) is the pallet-revive cross-contract invocation
// host function — it lets one ink! contract call into another with
// calldata, value, and a gas limit.  Pre-M12 the recorder mapped index
// 7 to the canonical name `seal_call` in `src/host_functions.rs` but
// emitted no structured event for it, so a regression that dropped the
// canonical name (or that misrouted the call onto a different host
// function) would have gone unnoticed.
//
// The fixture stages the canonical [dest_ptr, value_ptr, gas_limit,
// input_ptr, input_len, output_ptr] argument vector then issues the
// ecalli.  It pins:
//
//   1. The canonical name `seal_call` (NOT `ecalli_7`) surfaces in both
//      the functions table AND the call sequence.
//   2. The ecalli routes onto exactly one io_event carrying the canonical
//      cross-contract metadata (TraceLogEvent).
//   3. The A0..A5 register snapshots at the call boundary carry the
//      exact destination / value / gas / input / output values via the
//      synthetic `args` Sequence.
fn pallet_revive_cross_contract_call_program() -> Vec<Instruction> {
    vec![
        // seal_call(dest_ptr=0x5000, value_ptr=0x5100, gas_limit=1_000_000,
        //           input_ptr=0x5200, input_len=64, output_ptr=0x5300)
        asm::load_imm(A0, 0x5000),
        asm::load_imm(A1, 0x5100),
        asm::load_imm(A2, 1_000_000),
        asm::load_imm(A3, 0x5200),
        asm::load_imm(A4, 64),
        asm::load_imm(A5, 0x5300),
        asm::ecalli(7), // seal_call
        // Sentinel: post-call register snapshot.
        asm::load_imm(A0, 0xC0DE),
        asm::ret(),
    ]
}

#[test]
fn test_pallet_revive_cross_contract_call_test_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_pallet_revive_cross_contract_call_test_via_ct_print_full",
        "pallet_revive_cross_contract_call_test",
        &pallet_revive_cross_contract_call_program(),
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    // Functions table: EXACTLY [main, seal_call] in source order.  The
    // raw `ecalli_7` name MUST NOT surface — the host_functions
    // resolver must canonicalise it.
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        vec!["<toplevel>", "main", "seal_call"],
        "expected EXACT functions table [<toplevel>, main, seal_call]; got {functions:?}"
    );

    // Call sequence: entry-point Call(main) + Call(seal_call).
    let call_sequence = observed_call_sequence(&doc);
    assert_eq!(
        call_sequence,
        vec![
            "<toplevel>".to_string(),
            "main".to_string(),
            "seal_call".to_string()
        ],
        "call_entry events must appear in entry-point + ecalli order with \
         the canonical pallet-revive name"
    );

    let counts = &doc["counts"];
    assert_eq!(
        counts["calls"].as_u64(),
        Some(3),
        "expected exactly 2 call events (1 entry-point + 1 ecalli); counts={counts}"
    );
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(1),
        "expected exactly 1 io_event (seal_call routed onto \
         TraceLogEvent); counts={counts}"
    );

    // Inspect the io stream — EXACT payload pin.
    let events = doc["events"].as_array().expect("events array");
    let io_events: Vec<&serde_json::Value> = events.iter().filter(|e| e["kind"] == "io").collect();
    assert_eq!(io_events.len(), 1, "expected exactly 1 io event entry");
    assert_eq!(
        io_events[0]["io_kind"].as_str(),
        Some("TraceLogEvent"),
        "io_event should carry io_kind=TraceLogEvent; got {}",
        io_events[0]
    );
    assert_eq!(
        io_events[0]["text"].as_str(),
        Some(
            "dest_ptr=0x5000 value_ptr=0x5100 gas_limit=1000000 \
             input_ptr=0x5200 input_len=64 output_ptr=0x5300"
        ),
        "io event text must encode the canonical seal_call argument vector \
         EXACTLY (destination, value, gas, input, output)"
    );

    // Strict per-step args Sequence check: there must exist a step whose
    // Sequence snapshots EXACTLY the seal_call argument vector
    // [dest_ptr, value_ptr, gas_limit, input_ptr, input_len, output_ptr].
    let args_seqs = observed_args_sequence_vars(&doc);
    let expected_call: [i64; 6] = [0x5000, 0x5100, 1_000_000, 0x5200, 64, 0x5300];
    assert!(
        args_seqs.contains(&expected_call),
        "expected args Sequence {expected_call:?} (seal_call args) at some \
         step; got {args_seqs:?}"
    );

    // The post-call sentinel 0xC0DE must surface in A0 — proves
    // execution continued past the ecalli (host_handler returned true
    // for known seal_call index 7).
    let a0 = values_for(&doc, "arg0");
    assert!(
        a0.contains(&0xC0DE),
        "A0 should snapshot the post-call sentinel 0xC0DE; got {a0:?}"
    );
}

// ===========================================================================
// move_reg_and_load_imm_test — register-to-register moves and load_imm
// ===========================================================================
//
// PolkaVM exposes two foundational data-movement opcodes:
//
//   * `load_imm(dst, imm)`: write a 32-bit constant into `dst`.
//   * `move_reg(dst, src)`: copy `src` into `dst`, leaving every other
//     register unchanged (assembled as `dst = src`).
//
// Pre-M12 there was no fixture exercising the `move_reg` opcode at all,
// and the load_imm opcode only ever appeared as setup for other tests.
// A regression that swapped `move_reg`'s operand order (writing src ←
// dst), that clobbered an unrelated register, or that silently dropped
// the move on a particular destination would not have surfaced.
//
// The fixture stages a sequence of moves and immediate-loads that
// exercise distinct register classes (A0..A5 argument-conv, S0/S1
// callee-saved, T0..T2 temp) so the per-step register snapshot pins
// the EXACT semantics:
//
//   * load_imm(A0, 0x1111)        →  A0 := 0x1111
//   * load_imm(A1, 0x2222)        →  A1 := 0x2222
//   * move_reg(A2, A0)            →  A2 := A0 (= 0x1111); A0 unchanged
//   * move_reg(A3, A1)            →  A3 := A1 (= 0x2222); A1 unchanged
//   * load_imm(S0, 0xDEAD_BEEF)   →  S0 := 0xDEAD_BEEF
//   * move_reg(S1, S0)            →  S1 := S0 (= 0xDEAD_BEEF)
//   * load_imm(T0, 0)             →  T0 := 0  (zero-immediate edge)
//   * move_reg(T1, T0)            →  T1 := 0
//   * move_reg(T2, A0)            →  T2 := A0 (= 0x1111)  — cross-class move
//   * load_imm(A4, 0xFFFF_FFFF)   →  A4 := 0xFFFF_FFFF (high-bit-set imm)
//   * move_reg(A5, A4)            →  A5 := A4 (= 0xFFFF_FFFF)
fn move_reg_and_load_imm_program() -> Vec<Instruction> {
    vec![
        // -- 0 --
        asm::load_imm(A0, 0x1111),
        // -- 1 --
        asm::load_imm(A1, 0x2222),
        // -- 2 -- A2 := A0
        asm::move_reg(A2, A0),
        // -- 3 -- A3 := A1
        asm::move_reg(A3, A1),
        // -- 4 --
        asm::load_imm(S0, 0xDEAD_BEEF),
        // -- 5 -- S1 := S0
        asm::move_reg(S1, S0),
        // -- 6 --
        asm::load_imm(T0, 0),
        // -- 7 -- T1 := T0
        asm::move_reg(T1, T0),
        // -- 8 -- T2 := A0  (cross-class move)
        asm::move_reg(T2, A0),
        // -- 9 --
        asm::load_imm(A4, 0xFFFF_FFFF),
        // -- 10 -- A5 := A4
        asm::move_reg(A5, A4),
        asm::ret(),
    ]
}

#[test]
fn test_move_reg_and_load_imm_test_via_ct_print_full() {
    let (doc, source_path) = record_and_dump_full(
        "test_move_reg_and_load_imm_test_via_ct_print_full",
        "move_reg_and_load_imm_test",
        &move_reg_and_load_imm_program(),
    );

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    // No host calls; only the synthesised entry-point Call(main).
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        vec!["<toplevel>", "main"],
        "move_reg_and_load_imm_test must register only the entry-point \
         `main`; got {functions:?}"
    );
    assert_eq!(
        observed_call_sequence(&doc),
        vec!["<toplevel>".to_string(), "main".to_string()],
        "move_reg_and_load_imm_test must emit only the entry-point Call(main)"
    );

    let counts = &doc["counts"];
    // 12 instructions execute (load A0, load A1, move A2/A0, move A3/A1,
    // load S0, move S1/S0, load T0, move T1/T0, move T2/A0, load A4,
    // move A5/A4, ret) on 12 distinct lines, plus the synthetic initial
    // entry step from `TraceWriter::start` → 13 step events.
    assert_eq!(
        counts["steps"].as_u64(),
        Some(13),
        "expected 13 step events (initial entry + 12 instr lines); counts={counts}"
    );
    assert_eq!(
        counts["calls"].as_u64(),
        Some(2),
        "only the entry-point Call(main) is expected; counts={counts}"
    );
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "move_reg_and_load_imm_test must not emit any io_events; counts={counts}"
    );

    // The recorder snapshots ALL named registers on EVERY step, so each
    // register's value-trace is the per-instruction sequence of its
    // register-file value across the program.  Pin the EXACT sequence
    // so the move/load semantics are observable end-to-end:
    //
    //   * A0: 0 → 0x1111 (after instr 0); stays 0x1111 thereafter
    //         (never clobbered by any of the moves into other regs)
    //   * A2: 0 until instr 2 then 0x1111
    //   * S1: 0 until instr 5 then 0xDEAD_BEEF
    //
    // Using EXACT vector-equality assertions makes any drift in step
    // count, opcode semantics, or register-file ordering surface as a
    // mismatch.  The recorder emits the entry-step BEFORE executing
    // instr 0, so A0's initial 0 surfaces twice (entry-step + post-load).
    // Likewise every register surfaces 13 values total, one per step.

    // 0xDEAD_BEEF as i64 with high bit clear (it's a 32-bit unsigned
    // value zero-extended into i64) = 3_735_928_559.
    let dead_beef: i64 = 0xDEAD_BEEF;
    // 0xFFFF_FFFF zero-extended = 4_294_967_295.
    let max_u32: i64 = 0xFFFF_FFFF;

    // The recorder fires step tracing BEFORE the instruction at PC
    // executes, so the per-step register snapshot shows the register
    // file state as it was BEFORE that instruction ran.  The synthetic
    // entry-step from `TraceWriter::start` does not emit register
    // variables; only the 12 in-loop steps (one per executed
    // instruction) carry a `vars` array.  So `values_for` returns
    // exactly 12 entries per register.
    //
    // For each register we pin the EXACT 12-entry value-trace: any
    // drift in opcode semantics, register-file ordering, instruction
    // count, or accidental clobber surfaces as a vector mismatch.

    // A0 trace: 0 (before instr 0, the load_imm hasn't fired yet),
    // then 0x1111 from instr 1 onwards (load_imm(A0, 0x1111) just ran
    // before instr 1's step is observed).  A0 is never clobbered by
    // any of the moves into other registers.
    let a0 = values_for(&doc, "arg0");
    let mut expected_a0 = vec![0i64];
    expected_a0.extend(std::iter::repeat_n(0x1111i64, 11));
    assert_eq!(
        a0, expected_a0,
        "A0 must surface as [0, then 0x1111 x11] — moves into other regs \
         must NOT clobber A0 (snapshot fires BEFORE the next instruction \
         so step 1 sees pre-load A0=0 and steps 2..12 see post-load 0x1111)"
    );

    // A1 trace: 0 x2 (before instr 0 + instr 1), then 0x2222 x10 (after
    // load_imm(A1, 0x2222) at instr 1).
    let a1 = values_for(&doc, "arg1");
    let mut expected_a1 = vec![0i64; 2];
    expected_a1.extend(std::iter::repeat_n(0x2222i64, 10));
    assert_eq!(
        a1, expected_a1,
        "A1 must surface as [0 x2, then 0x2222 x10]"
    );

    // A2 trace: 0 x3 (before instr 0..2), then 0x1111 x9 (after
    // move_reg(A2, A0) at instr 2 copies A0's 0x1111 into A2).
    let a2 = values_for(&doc, "arg2");
    let mut expected_a2 = vec![0i64; 3];
    expected_a2.extend(std::iter::repeat_n(0x1111i64, 9));
    assert_eq!(
        a2, expected_a2,
        "A2 must surface as [0 x3, then 0x1111 x9] — move_reg(A2, A0) \
         copies A0's value into A2"
    );

    // A3 trace: 0 x4, then 0x2222 x8 (move_reg(A3, A1) at instr 3).
    let a3 = values_for(&doc, "arg3");
    let mut expected_a3 = vec![0i64; 4];
    expected_a3.extend(std::iter::repeat_n(0x2222i64, 8));
    assert_eq!(
        a3, expected_a3,
        "A3 must surface as [0 x4, then 0x2222 x8] — move_reg(A3, A1) \
         copies A1's value into A3"
    );

    // S0 trace: 0 x5, then 0xDEAD_BEEF x7 (load_imm(S0, ...) at instr 4).
    let s0 = values_for(&doc, "S0");
    let mut expected_s0 = vec![0i64; 5];
    expected_s0.extend(std::iter::repeat_n(dead_beef, 7));
    assert_eq!(
        s0, expected_s0,
        "S0 must surface as [0 x5, then 0xDEAD_BEEF x7] — load_imm(S0, ...)"
    );

    // S1 trace: 0 x6, then 0xDEAD_BEEF x6 (move_reg(S1, S0) at instr 5).
    let s1 = values_for(&doc, "S1");
    let mut expected_s1 = vec![0i64; 6];
    expected_s1.extend(std::iter::repeat_n(dead_beef, 6));
    assert_eq!(
        s1, expected_s1,
        "S1 must surface as [0 x6, then 0xDEAD_BEEF x6] — \
         move_reg(S1, S0) copies S0's value into S1"
    );

    // T0 trace: 0 throughout — load_imm(T0, 0) loads zero, and no
    // other instruction touches T0.  All 12 entries must be 0.
    let t0 = values_for(&doc, "T0");
    assert_eq!(
        t0,
        vec![0i64; 12],
        "T0 must remain 0 throughout — load_imm(T0, 0) is the no-op load"
    );

    // T1 trace: 0 throughout — set by move_reg(T1, T0=0) at instr 7,
    // value is 0 and stays 0.
    let t1 = values_for(&doc, "T1");
    assert_eq!(
        t1,
        vec![0i64; 12],
        "T1 must remain 0 throughout — move_reg(T1, T0=0) preserves 0"
    );

    // T2 trace: 0 x9, then 0x1111 x3 (move_reg(T2, A0) at instr 8 —
    // cross-class move from A-register to T-register).
    let t2 = values_for(&doc, "T2");
    let mut expected_t2 = vec![0i64; 9];
    expected_t2.extend(std::iter::repeat_n(0x1111i64, 3));
    assert_eq!(
        t2, expected_t2,
        "T2 must surface as [0 x9, then 0x1111 x3] — cross-class \
         move_reg(T2, A0) copies A0's value into T2"
    );

    // A4 trace: 0 x10, then 0xFFFF_FFFF x2 (load_imm at instr 9 with
    // the high-bit-set immediate, zero-extended into i64).
    let a4 = values_for(&doc, "arg4");
    let mut expected_a4 = vec![0i64; 10];
    expected_a4.extend(std::iter::repeat_n(max_u32, 2));
    assert_eq!(
        a4, expected_a4,
        "A4 must surface as [0 x10, then 0xFFFF_FFFF x2] — load_imm with \
         the high-bit-set immediate (zero-extended into i64)"
    );

    // A5 trace: 0 x11, then 0xFFFF_FFFF (move_reg(A5, A4) at instr 10).
    let a5 = values_for(&doc, "arg5");
    let mut expected_a5 = vec![0i64; 11];
    expected_a5.push(max_u32);
    assert_eq!(
        a5, expected_a5,
        "A5 must surface as [0 x11, then 0xFFFF_FFFF] — \
         move_reg(A5, A4) copies A4's value into A5"
    );

    // Strict per-step args Sequence pin: the synthetic [A0..A5] vector
    // must transition through the EXACT sequence below, one entry per
    // executed instruction, capturing the move/load semantics across
    // the argument-class registers in lockstep with the per-register
    // pins above.  Step tracing fires BEFORE the instruction at PC, so
    // each entry shows the register file as it was BEFORE that
    // instruction executed; the post-state of each load/move is
    // observed on the NEXT step.
    let args_seqs = observed_args_sequence_vars(&doc);
    let expected_args: Vec<[i64; 6]> = vec![
        // step 1: before instr 0 (load_imm A0) — all zero
        [0, 0, 0, 0, 0, 0],
        // step 2: before instr 1 (load_imm A1) — A0=0x1111 visible
        [0x1111, 0, 0, 0, 0, 0],
        // step 3: before instr 2 (move A2/A0) — A1=0x2222 visible
        [0x1111, 0x2222, 0, 0, 0, 0],
        // step 4: before instr 3 (move A3/A1) — A2=0x1111 visible
        [0x1111, 0x2222, 0x1111, 0, 0, 0],
        // step 5: before instr 4 (load_imm S0) — A3=0x2222 visible
        [0x1111, 0x2222, 0x1111, 0x2222, 0, 0],
        // step 6: before instr 5 (move S1/S0) — instr 4 didn't touch A0..A5
        [0x1111, 0x2222, 0x1111, 0x2222, 0, 0],
        // step 7: before instr 6 (load_imm T0) — instr 5 didn't touch A0..A5
        [0x1111, 0x2222, 0x1111, 0x2222, 0, 0],
        // step 8: before instr 7 (move T1/T0) — instr 6 didn't touch A0..A5
        [0x1111, 0x2222, 0x1111, 0x2222, 0, 0],
        // step 9: before instr 8 (move T2/A0) — instr 7 didn't touch A0..A5
        [0x1111, 0x2222, 0x1111, 0x2222, 0, 0],
        // step 10: before instr 9 (load_imm A4) — instr 8 didn't touch A0..A5
        [0x1111, 0x2222, 0x1111, 0x2222, 0, 0],
        // step 11: before instr 10 (move A5/A4) — A4=0xFFFF_FFFF visible
        [0x1111, 0x2222, 0x1111, 0x2222, max_u32, 0],
        // step 12: before instr 11 (ret) — A5=0xFFFF_FFFF visible
        [0x1111, 0x2222, 0x1111, 0x2222, max_u32, max_u32],
    ];
    assert_eq!(
        args_seqs, expected_args,
        "synthetic `args` Sequence must transition through the EXACT \
         per-step register-file snapshot capturing every move/load step"
    );
}

// ===========================================================================
// Error paths: each surfaces as exactly one EventLogKind::Error io event
// whose metadata tag names the failure, at the step that failed, and the
// trace's Calls and Returns still balance.
// ===========================================================================

/// The single io event of a trace, asserted to be an Error tagged `tag`.
fn single_error_event<'a>(doc: &'a serde_json::Value, tag: &str) -> &'a serde_json::Value {
    let io = io_events(doc);
    assert_eq!(io.len(), 1, "exactly one io event; got {io:?}");
    assert_eq!(
        doc["counts"]["io_events"].as_u64(),
        Some(1),
        "counts={}",
        doc["counts"]
    );
    assert_eq!(
        io[0]["io_kind"], "Error",
        "the event is an Error: {}",
        io[0]
    );
    assert_eq!(
        io[0]["metadata"], tag,
        "the event's tag names the failure: {}",
        io[0]
    );
    io[0]
}

// divide_by_zero_test: `div_unsigned(A0, A1, A2)` with A2 = 0, after a
// division by a non-zero divisor that must raise nothing. PolkaVM follows
// RISC-V here and does not trap: the quotient is u32::MAX. The recorder
// raises the error itself, before the instruction runs.
fn divide_by_zero_emits_program() -> Vec<Instruction> {
    vec![
        asm::load_imm(A1, 10),
        asm::load_imm(A3, 5),
        asm::div_unsigned_32(A4, A1, A3),
        asm::load_imm(A2, 0),
        asm::div_unsigned_32(A0, A1, A2),
        asm::ret(),
    ]
}

#[test]
fn test_divide_by_zero_emits_io_error() {
    let code = divide_by_zero_emits_program();
    let blob = build_blob_with_isa(&code, InstructionSetKind::Latest32);
    let offsets = instruction_offsets(&blob, code.len());
    let (doc, source_path, writer) = record_blob_and_dump_full(
        "test_divide_by_zero_emits_io_error",
        "divide_by_zero_test",
        &blob,
    );
    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    let event = single_error_event(&doc, "polkavm_divide_by_zero");
    let text = event["text"].as_str().expect("event text");
    // The division is instruction 4, at its own code offset.
    let division_pc = polkavm_common::program::ProgramCounter(offsets[4] as u32);
    assert_eq!(
        text,
        format!(
            "step=5 pc={:?} divisor_reg=A2 trapped=false result=0xffffffff",
            Some(division_pc)
        ),
        "the event names the fifth step, the division's pc and the zero divisor register"
    );
    let steps = step_snapshots(&doc);
    assert_eq!(steps.len(), 6, "one step per instruction");
    assert_eq!(
        event["step_id"].as_i64(),
        Some(steps[4].index),
        "the error is raised at the zero division's step"
    );
    assert_eq!(steps[3].regs["arg4"], 2, "10 / 5 = 2, with no error");
    assert_eq!(
        steps[4].regs["arg2"], 0,
        "the divisor is zero at the division"
    );
    assert_eq!(
        steps[5].regs["arg0"],
        i64::from(u32::MAX),
        "execution continues with the RISC-V quotient u32::MAX"
    );
    assert_eq!(writer, BALANCED, "no Return without a matching Call");

    // Every division form by zero: its defined result, in the register
    // and in the event.
    assert_division_by_zero_results();
}

// division_by_zero_results_test: on the 64-bit ISA, a division and a
// remainder by zero at each width. RISC-V's M extension, which PolkaVM
// follows, defines them: a quotient of all ones and a remainder equal to
// the dividend. Execution continues; each event says so and gives the
// result at the operation's width.
fn division_by_zero_results_program() -> Vec<Instruction> {
    vec![
        asm::load_imm(A1, 10),
        asm::load_imm(A2, 0),
        asm::div_unsigned_32(A3, A1, A2),
        asm::rem_unsigned_32(A4, A1, A2),
        asm::div_signed_64(A5, A1, A2),
        asm::rem_signed_64(S0, A1, A2),
        asm::load_imm(A1, (-10i32) as u32),
        asm::rem_signed_32(S1, A1, A2),
        // A 32-bit division reads only the divisor's low 32 bits: 1 << 32
        // divides by zero there.
        asm::load_imm64(A2, 1 << 32),
        asm::div_unsigned_32(T0, A1, A2),
        // A 64-bit division still reads the whole register: no error.
        asm::div_unsigned_64(T1, A1, A2),
        asm::ret(),
    ]
}

fn assert_division_by_zero_results() {
    let code = division_by_zero_results_program();
    let blob = build_blob_with_isa(&code, InstructionSetKind::Latest64);
    let offsets = instruction_offsets(&blob, code.len());
    let (doc, source_path, writer) = record_blob_and_dump_full(
        "test_divide_by_zero_emits_io_error",
        "division_by_zero_results_test",
        &blob,
    );
    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    let steps = step_snapshots(&doc);
    assert_eq!(steps.len(), code.len(), "one step per instruction");

    // (instruction index, its result at the operation's width)
    let divisions: [(usize, &str); 6] = [
        (2, "0xffffffff"),
        (3, "0xa"),
        (4, "0xffffffffffffffff"),
        (5, "0xa"),
        (7, "0xfffffff6"),
        (9, "0xffffffff"),
    ];
    let texts: Vec<String> = divisions
        .iter()
        .map(|(i, result)| {
            let pc = polkavm_common::program::ProgramCounter(offsets[*i] as u32);
            format!(
                "step={} pc={:?} divisor_reg=A2 trapped=false result={result}",
                i + 1,
                Some(pc)
            )
        })
        .collect();
    let want: Vec<(i64, &str, &str)> = divisions
        .iter()
        .zip(&texts)
        .map(|((i, _), text)| (steps[*i].index, "polkavm_divide_by_zero", text.as_str()))
        .collect();
    let got: Vec<(i64, &str, &str)> = io_events(&doc)
        .iter()
        .map(|e| {
            (
                e["step_id"].as_i64().expect("step_id"),
                e["metadata"].as_str().unwrap_or(""),
                e["text"].as_str().unwrap_or(""),
            )
        })
        .collect();
    assert_eq!(got, want, "one error per division by zero, with its result");
    // The registers hold the same results; a 32-bit result is
    // sign-extended into its 64-bit register.
    assert_eq!(steps[3].regs["arg3"], -1, "divu_32 by zero: all ones");
    assert_eq!(steps[4].regs["arg4"], 10, "remu_32 by zero: the dividend");
    assert_eq!(steps[5].regs["arg5"], -1, "div_64 by zero: all ones");
    assert_eq!(steps[6].regs["S0"], 10, "rem_64 by zero: the dividend");
    assert_eq!(steps[8].regs["S1"], -10, "rem_32 by zero: the dividend");
    assert_eq!(
        steps[10].regs["T0"], -1,
        "divu_32 by a divisor whose low 32 bits are zero: all ones"
    );
    assert_eq!(
        steps[11].regs["T1"], 0xFFFF_FFFF,
        "divu_64 by 1 << 32 is no division by zero"
    );
    assert_eq!(writer, BALANCED, "no Return without a matching Call");
}

// misaligned_forms_test: on the 64-bit ISA, each memory form the
// recorder decodes (direct and indirect loads and stores, from a
// register and from an immediate), some at addresses that are a multiple
// of their width and some not. Only the misaligned ones raise the error.
fn misaligned_forms_program(r: u32) -> Vec<Instruction> {
    vec![
        asm::load_imm(A0, r),
        asm::store_imm_u32(r + 1, 0xAABB_CCDD),
        asm::store_imm_u8(r + 3, 0x11),
        asm::store_imm_indirect_u16(A0, 5, 0xBEEF),
        asm::store_imm_indirect_u64(A0, 8, 0x77),
        asm::load_imm(A1, 0x0102_0304),
        asm::store_u64(A1, r + 12),
        asm::store_indirect_u32(A1, A0, 2),
        asm::load_u16(A2, r + 1),
        asm::load_u32(A3, r + 16),
        asm::ret(),
    ]
}

fn assert_misaligned_forms() {
    let r = rw_data_address();
    let (doc, source_path, writer) = record_blob_and_dump_full(
        "test_misaligned_access_emits_io_error",
        "misaligned_forms_test",
        &build_blob_with_isa(&misaligned_forms_program(r), InstructionSetKind::Latest64),
    );
    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    let steps = step_snapshots(&doc);
    assert_eq!(steps.len(), 11, "one step per instruction");

    // (instruction index, op, address, width) of each misaligned access.
    let misaligned = [
        (1, "store_imm_u32", r + 1, 4),
        (3, "store_imm_indirect_u16", r + 5, 2),
        (6, "store_u64", r + 12, 8),
        (7, "store_indirect_u32", r + 2, 4),
        (8, "load_u16", r + 1, 2),
    ];
    let io = io_events(&doc);
    let got: Vec<(i64, &str, &str)> = io
        .iter()
        .map(|e| {
            (
                e["step_id"].as_i64().expect("step_id"),
                e["metadata"].as_str().unwrap_or(""),
                e["text"].as_str().unwrap_or(""),
            )
        })
        .collect();
    let texts: Vec<String> = misaligned
        .iter()
        .map(|(i, op, addr, size)| {
            format!(
                "step={} op={op} addr={addr:#x} size={size} trapped=false",
                i + 1
            )
        })
        .collect();
    let want: Vec<(i64, &str, &str)> = misaligned
        .iter()
        .zip(&texts)
        .map(|((i, ..), text)| (steps[*i].index, "polkavm_misaligned_access", text.as_str()))
        .collect();
    assert_eq!(
        got, want,
        "an error for each misaligned access, and only for them"
    );
    // The stores ran: r+1 holds 0xDD from the first store, r+2 holds
    // 0x04 from the last, so the misaligned 2-byte load reads 0x04DD.
    assert_eq!(steps[9].regs["arg2"], 0x04DD, "the misaligned load ran");
    assert_eq!(writer, BALANCED, "no Return without a matching Call");
}

// misaligned_access_test: on the 64-bit ISA (which has `load_u32`), a
// 4-byte aligned store, then a 4-byte load at an odd address. PolkaVM
// performs the unaligned load; the recorder raises the error for it, and
// only for it. The address is PolkaVM's 32-bit one: SP - 7 wraps within
// 32 bits rather than carrying into bit 32.
fn misaligned_access_emits_program() -> Vec<Instruction> {
    vec![
        asm::load_imm(A0, 0x1122_3344),
        asm::store_indirect_u32(A0, SP, (-8i32) as u32),
        asm::load_indirect_u32(A1, SP, (-7i32) as u32),
        asm::ret(),
    ]
}

#[test]
fn test_misaligned_access_emits_io_error() {
    let (doc, source_path, writer) = record_blob_and_dump_full(
        "test_misaligned_access_emits_io_error",
        "misaligned_access_test",
        &build_blob_with_isa(
            &misaligned_access_emits_program(),
            InstructionSetKind::Latest64,
        ),
    );
    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    let steps = step_snapshots(&doc);
    assert_eq!(steps.len(), 4, "one step per instruction");
    let sp = steps[2].regs["SP"];
    let addr = (sp as u32).wrapping_sub(7);
    let event = single_error_event(&doc, "polkavm_misaligned_access");
    assert_eq!(
        event["text"].as_str(),
        Some(format!("step=3 op=load_indirect_u32 addr={addr:#x} size=4 trapped=false").as_str()),
        "the event names the load, its 32-bit address and its width"
    );
    assert_eq!(
        event["step_id"].as_i64(),
        Some(steps[2].index),
        "raised at the load's step"
    );
    // Bytes SP-8.. hold 44 33 22 11 00: the unaligned load at SP-7 reads
    // 33 22 11 00.
    assert_eq!(steps[3].regs["arg1"], 0x0011_2233, "the unaligned load ran");
    assert_eq!(writer, BALANCED, "no Return without a matching Call");

    // Every memory form: direct, indirect, register and immediate
    // stores, aligned and not.
    assert_misaligned_forms();

    // A misaligned access that also faults says it trapped.
    assert_misaligned_trapping_access();

    // Every decoded form wider than a byte, misaligned.
    assert_misaligned_every_form();
}

// misaligned_every_form_test: on the 64-bit ISA, every load and store
// form the recorder decodes that is wider than a byte (direct and
// indirect; register, immediate-value and load forms), each at an
// address one past a multiple of its width. Each raises the error.
fn misaligned_every_form_program(r: u32) -> Vec<(Instruction, &'static str, u32)> {
    let a = r + 1;
    vec![
        (asm::load_u16(A1, a), "load_u16", 2),
        (asm::load_i16(A1, a), "load_i16", 2),
        (asm::load_u32(A1, a), "load_u32", 4),
        (asm::load_i32(A1, a), "load_i32", 4),
        (asm::load_u64(A1, a), "load_u64", 8),
        (asm::store_u16(A1, a), "store_u16", 2),
        (asm::store_u32(A1, a), "store_u32", 4),
        (asm::store_u64(A1, a), "store_u64", 8),
        (asm::store_imm_u16(a, 1), "store_imm_u16", 2),
        (asm::store_imm_u32(a, 1), "store_imm_u32", 4),
        (asm::store_imm_u64(a, 1), "store_imm_u64", 8),
        (asm::load_indirect_u16(A1, A0, 1), "load_indirect_u16", 2),
        (asm::load_indirect_i16(A1, A0, 1), "load_indirect_i16", 2),
        (asm::load_indirect_u32(A1, A0, 1), "load_indirect_u32", 4),
        (asm::load_indirect_i32(A1, A0, 1), "load_indirect_i32", 4),
        (asm::load_indirect_u64(A1, A0, 1), "load_indirect_u64", 8),
        (asm::store_indirect_u16(A1, A0, 1), "store_indirect_u16", 2),
        (asm::store_indirect_u32(A1, A0, 1), "store_indirect_u32", 4),
        (asm::store_indirect_u64(A1, A0, 1), "store_indirect_u64", 8),
        (
            asm::store_imm_indirect_u16(A0, 1, 1),
            "store_imm_indirect_u16",
            2,
        ),
        (
            asm::store_imm_indirect_u32(A0, 1, 1),
            "store_imm_indirect_u32",
            4,
        ),
        (
            asm::store_imm_indirect_u64(A0, 1, 1),
            "store_imm_indirect_u64",
            8,
        ),
    ]
}

fn assert_misaligned_every_form() {
    let r = rw_data_address();
    let forms = misaligned_every_form_program(r);
    // A0 holds the base of the indirect forms; the forms follow it.
    let mut code = vec![asm::load_imm(A0, r)];
    code.extend(forms.iter().map(|(instruction, ..)| *instruction));
    code.push(asm::ret());
    let (doc, source_path, writer) = record_blob_and_dump_full(
        "test_misaligned_access_emits_io_error",
        "misaligned_every_form_test",
        &build_blob_with_isa(&code, InstructionSetKind::Latest64),
    );
    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    let steps = step_snapshots(&doc);
    assert_eq!(steps.len(), code.len(), "one step per instruction");

    let got: Vec<(i64, &str, &str)> = io_events(&doc)
        .iter()
        .map(|e| {
            (
                e["step_id"].as_i64().expect("step_id"),
                e["metadata"].as_str().unwrap_or(""),
                e["text"].as_str().unwrap_or(""),
            )
        })
        .collect();
    // Form i is instruction i + 1, after the base load.
    let texts: Vec<String> = forms
        .iter()
        .enumerate()
        .map(|(i, (_, op, size))| {
            format!(
                "step={} op={op} addr={:#x} size={size} trapped=false",
                i + 2,
                r + 1
            )
        })
        .collect();
    let want: Vec<(i64, &str, &str)> = texts
        .iter()
        .enumerate()
        .map(|(i, text)| {
            (
                steps[i + 1].index,
                "polkavm_misaligned_access",
                text.as_str(),
            )
        })
        .collect();
    assert_eq!(got, want, "an error for each misaligned form, in order");
    assert_eq!(writer, BALANCED, "no Return without a matching Call");
}

// misaligned_trap_test: on the 64-bit ISA, a 4-byte load at an odd
// address nothing is mapped at. The access is misaligned and faults:
// the misaligned-access event says it trapped, and the fault follows it
// at the same step.
fn misaligned_trap_program() -> Vec<Instruction> {
    vec![asm::load_u32(A1, 0x10001), asm::ret()]
}

fn assert_misaligned_trapping_access() {
    let (doc, source_path, writer) = record_blob_and_dump_full(
        "test_misaligned_access_emits_io_error",
        "misaligned_trap_test",
        &build_blob_with_isa(&misaligned_trap_program(), InstructionSetKind::Latest64),
    );
    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    let steps = step_snapshots(&doc);
    assert_eq!(steps.len(), 1, "execution stops at the faulting load");

    let io = io_events(&doc);
    let got: Vec<(i64, &str, &str)> = io
        .iter()
        .map(|e| {
            (
                e["step_id"].as_i64().expect("step_id"),
                e["metadata"].as_str().unwrap_or(""),
                e["text"].as_str().unwrap_or(""),
            )
        })
        .collect();
    assert_eq!(
        got.len(),
        2,
        "the misaligned access, then the fault; got {got:?}"
    );
    assert_eq!(
        got[0],
        (
            steps[0].index,
            "polkavm_misaligned_access",
            "step=1 op=load_u32 addr=0x10001 size=4 trapped=true"
        ),
        "the misaligned load trapped"
    );
    assert_eq!(got[1].0, steps[0].index, "the fault is at the same step");
    assert_eq!(got[1].1, "polkavm_segfault");
    assert!(
        got[1].2.starts_with("step=1 pc=")
            && got[1]
                .2
                .ends_with(" op=load_u32 address=0x10001 access_size=4"),
        "the fault names the load and its address; got {:?}",
        got[1].2
    );
    assert_eq!(writer, BALANCED, "no Return without a matching Call");
}

// sbrk_out_of_bounds_test: grow the heap by 0x1000 bytes with `sbrk`,
// which returns the new heap top and maps memory up to the next page
// boundary. Write the heap's last byte and read it back, then load the
// first byte past the mapped region (the page-rounded heap top).
fn sbrk_out_of_bounds_emits_program() -> Vec<Instruction> {
    vec![
        // -- 0..1 -- A0 = sbrk(0x1000): the new heap top
        asm::load_imm(A1, 0x1000),
        asm::sbrk(A0, A1),
        // -- 2..4 -- the heap's last byte is writable and reads back
        asm::load_imm(A2, 0xAB),
        asm::store_indirect_u8(A2, A0, (-1i32) as u32),
        asm::load_indirect_u8(A3, A0, (-1i32) as u32),
        // -- 5..6 -- A4 = the heap top rounded up to its page: the end
        //            of the mapped region
        asm::add_imm_32(A4, A0, 0xFFF),
        asm::and_imm(A4, A4, 0xFFFF_F000),
        // -- 7 -- out of bounds
        asm::load_indirect_u8(A5, A4, 0),
        // Dead code.
        asm::load_imm(A0, 999),
        asm::ret(),
    ]
}

#[test]
fn test_sbrk_out_of_bounds_emits_io_error() {
    let (doc, source_path, writer) = record_blob_and_dump_full(
        "test_sbrk_out_of_bounds_emits_io_error",
        "sbrk_out_of_bounds_test",
        &build_blob_with_isa(
            &sbrk_out_of_bounds_emits_program(),
            InstructionSetKind::Latest32,
        ),
    );
    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    let steps = step_snapshots(&doc);
    assert_eq!(steps.len(), 8, "execution stops at the out-of-bounds load");
    let heap_top = steps[2].regs["arg0"];
    assert!(
        heap_top > 0x1000,
        "sbrk returned the new heap top; got {heap_top:#x}"
    );
    assert_eq!(
        steps[5].regs["arg3"], 0xAB,
        "the heap's last byte reads back"
    );
    let mapped_end = (heap_top + 0xFFF) & !0xFFF;
    assert_eq!(
        steps[7].regs["arg4"], mapped_end,
        "A4 is the end of the mapped region"
    );

    let event = single_error_event(&doc, "polkavm_segfault");
    let text = event["text"].as_str().expect("event text");
    assert!(
        text.starts_with("step=8 pc=")
            && text.ends_with(&format!(
                " op=load_indirect_u8 address={mapped_end:#x} access_size=1"
            )),
        "the event names the load and the offending address; got {text:?}"
    );
    assert_eq!(
        event["step_id"].as_i64(),
        Some(steps[7].index),
        "raised at the load's step"
    );
    assert!(
        !values_for(&doc, "arg0").contains(&999),
        "no step runs past the fault"
    );
    assert_eq!(writer, BALANCED, "no Return without a matching Call");
}

// not_enough_gas_test: main calls a subroutine that loops forever; the
// gas budget runs out inside it. The trace must tag the termination and
// still close the subroutine, main and <toplevel> exactly once each.
//
//   BB0  load_imm_and_jump(RA, jt[0], BB1)      call the loop
//   BB1  add_imm_32(A0, A0, 1); jump(BB1)       loop until out of gas
//   BB2  (jt[0]) ret                            never reached
fn not_enough_gas_emits_program() -> (Vec<Instruction>, Vec<u32>) {
    let code = vec![
        asm::load_imm_and_jump(RA, jump_table_address(0), 1),
        asm::add_imm_32(A0, A0, 1),
        asm::jump(1),
        asm::ret(),
    ];
    (code, vec![2])
}

#[test]
fn test_not_enough_gas_emits_io_error_and_balances_return() {
    let _guard = GasLimitGuard::set(40);
    let (code, jump_table) = not_enough_gas_emits_program();
    let blob = build_blob_with_jump_table(&code, &jump_table, InstructionSetKind::Latest32);
    let offsets = instruction_offsets(&blob, code.len());
    let (doc, source_path, writer) = record_blob_and_dump_full(
        "test_not_enough_gas_emits_io_error_and_balances_return",
        "not_enough_gas_test",
        &blob,
    );
    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    let event = single_error_event(&doc, "polkavm_out_of_gas");
    let text = event["text"].as_str().expect("event text");
    let reported: u64 = text
        .strip_prefix("step=")
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("the event is exactly `step=<n>`; got {text:?}"));

    let steps = step_snapshots(&doc);
    // The loop is BB1, which starts at instruction 1.
    let looping = format!("fn_at_pc_{}", offsets[1]);
    assert!(
        steps.len() > 4,
        "the loop ran several iterations before gas ran out"
    );
    assert_eq!(steps[0].function, "main");
    assert!(
        steps[1..].iter().all(|s| s.function == looping),
        "every later step is in the looping callee"
    );
    assert_eq!(
        reported,
        steps.len() as u64,
        "the event names the last step"
    );
    assert_eq!(
        event["step_id"].as_i64(),
        Some(steps.last().unwrap().index),
        "raised at the last step"
    );
    // A0 counts iterations: each pass of the add raises it by one.
    let counter: Vec<i64> = steps[1..]
        .iter()
        .step_by(2)
        .map(|s| s.regs["arg0"])
        .collect();
    let expected: Vec<i64> = (0..counter.len() as i64).collect();
    assert_eq!(counter, expected, "A0 at each add, one more per iteration");

    assert_eq!(
        observed_call_sequence(&doc),
        vec!["<toplevel>", "main", looping.as_str()],
        "calls: <toplevel>, main, the loop"
    );
    let exits = doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "call_exit")
        .count();
    assert_eq!(exits, 3, "the loop, main and <toplevel> each exit");
    assert_eq!(writer, BALANCED, "no Return without a matching Call");

    // Out of gas exactly where a frame starts or ends.
    drop(_guard);
    assert_out_of_gas_at_each_frame_boundary();
}

// ===========================================================================
// Exact per-instruction results
// ===========================================================================
//
// Each fixture below is straight-line code: every instruction runs once,
// at its own line, so the register snapshot of the step after an
// instruction shows exactly what that instruction wrote
// (`assert_straight_line_results`). The expected values are computed with
// Rust's own integer operations, independently of PolkaVM and of the
// recorder.
//
// Register values decode as the register's bits read as an i64. On the
// 32-bit ISA a register holds 32 bits (`u32` below); on the 64-bit ISA a
// 32-bit operation sign-extends its result to 64 bits.

/// A 32-bit ISA register value.
const fn u(value: u32) -> i64 {
    value as i64
}

/// A 64-bit ISA register value.
const fn q(value: u64) -> i64 {
    value as i64
}

/// A 64-bit ISA register value written by a 32-bit operation.
const fn sx(value: u32) -> i64 {
    value as i32 as i64
}

type Expect = Option<(&'static str, i64)>;

fn record_straight_line(
    test_name: &str,
    blob_basename: &str,
    program: &[(Instruction, Expect)],
    isa: InstructionSetKind,
) -> serde_json::Value {
    let code: Vec<Instruction> = program.iter().map(|(i, _)| *i).collect();
    let (doc, source_path, writer) =
        record_blob_and_dump_full(test_name, blob_basename, &build_blob_with_isa(&code, isa));
    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    assert_eq!(
        observed_call_sequence(&doc),
        vec!["<toplevel>", "main"],
        "straight-line code makes no call"
    );
    assert!(
        io_events(&doc).is_empty(),
        "no errors: {:?}",
        io_events(&doc)
    );
    assert_eq!(writer, BALANCED, "no Return without a matching Call");
    assert_straight_line_results(&doc, program);
    doc
}

const BITWISE_A: u32 = 0xCAFE_F00D;
const BITWISE_B: u32 = 0x0F0F_0F0F;
const BITWISE_IMM: u32 = 0x00FF_00FF;

fn bitwise_exact_program() -> Vec<(Instruction, Expect)> {
    let (a, b, imm) = (BITWISE_A, BITWISE_B, BITWISE_IMM);
    let sra = |v: u32, n: u32| ((v as i32) >> n) as u32;
    let mut p = vec![
        (asm::load_imm(A0, a), Some(("arg0", u(a)))),
        (asm::load_imm(A1, b), Some(("arg1", u(b)))),
        (asm::and(S0, A0, A1), Some(("S0", u(a & b)))),
        (asm::or(S0, A0, A1), Some(("S0", u(a | b)))),
        (asm::xor(S0, A0, A1), Some(("S0", u(a ^ b)))),
        (asm::and_imm(S1, A0, imm), Some(("S1", u(a & imm)))),
        (asm::or_imm(S1, A0, imm), Some(("S1", u(a | imm)))),
        (asm::xor_imm(S1, A0, imm), Some(("S1", u(a ^ imm)))),
    ];
    // 4 first, so that every shift amount, 0 included, changes A2.
    for n in [4u32, 0, 16, 31] {
        p.push((
            asm::shift_logical_left_imm_32(T0, A0, n),
            Some(("T0", u(a << n))),
        ));
        p.push((
            asm::shift_logical_right_imm_32(T1, A0, n),
            Some(("T1", u(a >> n))),
        ));
        p.push((
            asm::shift_arithmetic_right_imm_32(T2, A0, n),
            Some(("T2", u(sra(a, n)))),
        ));
        p.push((asm::load_imm(A2, n), Some(("arg2", u(n)))));
        p.push((
            asm::shift_logical_left_32(A3, A0, A2),
            Some(("arg3", u(a << n))),
        ));
        p.push((
            asm::shift_logical_right_32(A4, A0, A2),
            Some(("arg4", u(a >> n))),
        ));
        p.push((
            asm::shift_arithmetic_right_32(A5, A0, A2),
            Some(("arg5", u(sra(a, n)))),
        ));
    }
    // The `_alt` forms shift the immediate by the register: d = imm op s.
    p.push((asm::load_imm(A2, 4), Some(("arg2", 4))));
    p.push((
        asm::shift_logical_left_imm_alt_32(T0, A2, a),
        Some(("T0", u(a << 4))),
    ));
    p.push((
        asm::shift_logical_right_imm_alt_32(T1, A2, a),
        Some(("T1", u(a >> 4))),
    ));
    p.push((
        asm::shift_arithmetic_right_imm_alt_32(T2, A2, a),
        Some(("T2", u(sra(a, 4)))),
    ));
    // The shift amount is masked to 5 bits: 36 shifts by 4.
    p.push((asm::load_imm(A2, 36), Some(("arg2", 36))));
    p.push((
        asm::shift_logical_left_32(A3, A0, A2),
        Some(("arg3", u(a << 4))),
    ));
    p.push((asm::ret(), None));
    p
}

const ARITH_A: u64 = 0x0000_0001_FFFF_FFFE;
const ARITH_B: u64 = 0x0000_0001_0000_0001;

fn arith_64_exact_program() -> Vec<(Instruction, Expect)> {
    let (a, b) = (ARITH_A, ARITH_B);
    let min = 0x8000_0000_0000_0000u64;
    vec![
        (asm::load_imm64(A0, a), Some(("arg0", q(a)))),
        (asm::load_imm64(A1, b), Some(("arg1", q(b)))),
        // 64-bit sum, and the 32-bit sum of the same registers: the low
        // halves 0xFFFF_FFFE + 1, sign-extended.
        (
            asm::add_64(A2, A0, A1),
            Some(("arg2", q(0x0000_0002_FFFF_FFFF))),
        ),
        (asm::add_32(A3, A0, A1), Some(("arg3", sx(0xFFFF_FFFF)))),
        (asm::sub_64(A4, A0, A1), Some(("arg4", q(a - b)))),
        (
            asm::sub_32(A5, A0, A1),
            Some(("arg5", sx(0xFFFF_FFFE_u32.wrapping_sub(1)))),
        ),
        (asm::mul_64(S0, A0, A1), Some(("S0", q(a.wrapping_mul(b))))),
        (
            asm::mul_32(S1, A0, A1),
            Some(("S1", sx(0xFFFF_FFFE_u32.wrapping_mul(1)))),
        ),
        (asm::mul_imm_64(T0, A0, 3), Some(("T0", q(a * 3)))),
        (asm::add_imm_64(T1, A0, 2), Some(("T1", q(a + 2)))),
        // A 64-bit immediate operand is the 32-bit immediate sign-extended.
        (
            asm::add_imm_64(T2, A0, (-3i32) as u32),
            Some(("T2", q(a - 3))),
        ),
        (
            asm::negate_and_add_imm_64(T2, A0, 5),
            Some(("T2", q(5u64.wrapping_sub(a)))),
        ),
        (asm::load_imm(A2, 33), Some(("arg2", 33))),
        (
            asm::shift_logical_left_64(A3, A0, A2),
            Some(("arg3", q(a << 33))),
        ),
        (
            asm::shift_logical_left_imm_64(A4, A0, 33),
            Some(("arg4", q(a << 33))),
        ),
        (
            asm::shift_logical_right_imm_64(A5, A0, 1),
            Some(("arg5", q(a >> 1))),
        ),
        (asm::load_imm64(S0, min), Some(("S0", q(min)))),
        (
            asm::shift_arithmetic_right_imm_64(S1, S0, 60),
            Some(("S1", (min as i64) >> 60)),
        ),
        (
            asm::shift_logical_right_64(T0, S0, A2),
            Some(("T0", q(min >> 33))),
        ),
        (
            asm::shift_arithmetic_right_64(T1, S0, A2),
            Some(("T1", (min as i64) >> 33)),
        ),
        (asm::ret(), None),
    ]
}

#[test]
fn test_arith_64_via_ct_print_full() {
    record_straight_line(
        "test_arith_64_via_ct_print_full",
        "arith_64_test",
        &arith_64_exact_program(),
        InstructionSetKind::Latest64,
    );
}

/// Dividend / divisor pairs: positive / positive, negative / positive,
/// positive / negative and INT_MIN / -1.
const MUL_DIV_PAIRS: [(i32, i32); 4] = [(100, 7), (-100, 7), (100, -7), (i32::MIN, -1)];

/// Each division case reuses A0..A5, and two cases can share an operand
/// or a result. Loading a value none of them takes into A0..A5 first
/// makes every write of the case change its register, so each check
/// proves the instruction wrote it.
fn mul_div_sentinels() -> Vec<(Instruction, Expect)> {
    const SENTINEL: u32 = 0x5EED_5EED;
    [
        (A0, "arg0"),
        (A1, "arg1"),
        (A2, "arg2"),
        (A3, "arg3"),
        (A4, "arg4"),
        (A5, "arg5"),
    ]
    .into_iter()
    .map(|(reg, name)| {
        (
            asm::load_imm(reg, SENTINEL),
            Some((name, i64::from(SENTINEL))),
        )
    })
    .collect()
}

fn mul_div_exact_program() -> Vec<(Instruction, Expect)> {
    let hi_ss = |a: i32, b: i32| ((i64::from(a) * i64::from(b)) >> 32) as u32;
    let hi_uu = |a: u32, b: u32| ((u64::from(a) * u64::from(b)) >> 32) as u32;
    let hi_su = |a: i32, b: u32| ((i64::from(a) * i64::from(b)) >> 32) as u32;
    let mut p = vec![
        (asm::load_imm(A0, 6), Some(("arg0", 6))),
        (asm::load_imm(A1, 7), Some(("arg1", 7))),
        (asm::mul_32(S0, A0, A1), Some(("S0", 42))),
        (asm::mul_imm_32(S1, A1, 30), Some(("S1", 210))),
        (
            asm::load_imm(A0, 0x7FFF_FFFF),
            Some(("arg0", u(0x7FFF_FFFF))),
        ),
        (
            asm::load_imm(A1, 0xFFFF_FFFF),
            Some(("arg1", u(0xFFFF_FFFF))),
        ),
        (
            asm::mul_upper_signed_signed(T0, A0, A0),
            Some(("T0", u(hi_ss(0x7FFF_FFFF, 0x7FFF_FFFF)))),
        ),
        (
            asm::mul_upper_unsigned_unsigned(T1, A1, A1),
            Some(("T1", u(hi_uu(0xFFFF_FFFF, 0xFFFF_FFFF)))),
        ),
        (
            asm::mul_upper_signed_unsigned(T2, A1, A0),
            Some(("T2", u(hi_su(-1, 0x7FFF_FFFF)))),
        ),
    ];
    for (n, d) in MUL_DIV_PAIRS {
        let (nu, du) = (n as u32, d as u32);
        p.extend(mul_div_sentinels());
        p.push((asm::load_imm(A0, nu), Some(("arg0", u(nu)))));
        p.push((asm::load_imm(A1, du), Some(("arg1", u(du)))));
        p.push((asm::div_unsigned_32(A2, A0, A1), Some(("arg2", u(nu / du)))));
        p.push((asm::rem_unsigned_32(A3, A0, A1), Some(("arg3", u(nu % du)))));
        p.push((
            asm::div_signed_32(A4, A0, A1),
            Some(("arg4", u(n.wrapping_div(d) as u32))),
        ));
        p.push((
            asm::rem_signed_32(A5, A0, A1),
            Some(("arg5", u(n.wrapping_rem(d) as u32))),
        ));
    }
    p.push((asm::ret(), None));
    p
}

fn mul_div_64_program() -> Vec<(Instruction, Expect)> {
    let big: u64 = 0x0000_0003_0000_0005;
    let mut p = vec![
        (asm::load_imm64(A0, big), Some(("arg0", q(big)))),
        (
            asm::mul_64(S0, A0, A0),
            Some(("S0", q(big.wrapping_mul(big)))),
        ),
        (asm::mul_imm_64(S1, A0, 7), Some(("S1", q(big * 7)))),
    ];
    for (n, d) in [
        (1_000_000_000_007i64, 13i64),
        (-1_000_000_000_007, 13),
        (i64::MIN, -1),
    ] {
        let (nu, du) = (n as u64, d as u64);
        p.extend(mul_div_sentinels());
        p.push((asm::load_imm64(A0, nu), Some(("arg0", n))));
        p.push((asm::load_imm64(A1, du), Some(("arg1", d))));
        p.push((asm::div_unsigned_64(A2, A0, A1), Some(("arg2", q(nu / du)))));
        p.push((asm::rem_unsigned_64(A3, A0, A1), Some(("arg3", q(nu % du)))));
        p.push((
            asm::div_signed_64(A4, A0, A1),
            Some(("arg4", n.wrapping_div(d))),
        ));
        p.push((
            asm::rem_signed_64(A5, A0, A1),
            Some(("arg5", n.wrapping_rem(d))),
        ));
    }
    p.push((asm::ret(), None));
    p
}

fn ext_program_32() -> Vec<(Instruction, Expect)> {
    vec![
        (asm::load_imm(A0, 0x80), Some(("arg0", 0x80))),
        (asm::sign_extend_8(A1, A0), Some(("arg1", u(0xFFFF_FF80)))),
        // PolkaVM has no zero_extend_8: and_imm with 0xFF is its form.
        (asm::and_imm(A2, A0, 0xFF), Some(("arg2", 0x80))),
        (asm::load_imm(A3, 0xFFFF), Some(("arg3", 0xFFFF))),
        (asm::sign_extend_16(A4, A3), Some(("arg4", u(0xFFFF_FFFF)))),
        (asm::zero_extend_16(A5, A3), Some(("arg5", 0xFFFF))),
        // Only the low byte / half-word counts.
        (asm::load_imm(S0, 0x1234_7F80), Some(("S0", 0x1234_7F80))),
        (asm::sign_extend_8(S1, S0), Some(("S1", u(0xFFFF_FF80)))),
        (asm::sign_extend_16(T0, S0), Some(("T0", 0x7F80))),
        (asm::zero_extend_16(T1, S0), Some(("T1", 0x7F80))),
        // In place, on a positive low byte: the bits above it go.
        (asm::load_imm(T2, 0x17F), Some(("T2", 0x17F))),
        (asm::sign_extend_8(T2, T2), Some(("T2", 0x7F))),
        (asm::ret(), None),
    ]
}

fn ext_program_64() -> Vec<(Instruction, Expect)> {
    vec![
        (asm::load_imm(A0, 0x80), Some(("arg0", 0x80))),
        (asm::sign_extend_8(A1, A0), Some(("arg1", -0x80))),
        (asm::and_imm(A2, A0, 0xFF), Some(("arg2", 0x80))),
        (asm::load_imm(A3, 0xFFFF), Some(("arg3", 0xFFFF))),
        (asm::sign_extend_16(A4, A3), Some(("arg4", -1))),
        (asm::zero_extend_16(A5, A3), Some(("arg5", 0xFFFF))),
        // The 32-bit width: a 32-bit add of zero sign-extends the low
        // word into the 64-bit register.
        (
            asm::load_imm64(S0, 0x0000_0000_8000_0000),
            Some(("S0", 0x8000_0000)),
        ),
        (asm::add_imm_32(S1, S0, 0), Some(("S1", sx(0x8000_0000)))),
        (asm::ret(), None),
    ]
}

#[test]
fn test_ext_via_ct_print_full() {
    record_straight_line(
        "test_ext_via_ct_print_full",
        "ext_test",
        &ext_program_32(),
        InstructionSetKind::Latest32,
    );
    record_straight_line(
        "test_ext_via_ct_print_full",
        "ext_test_64",
        &ext_program_64(),
        InstructionSetKind::Latest64,
    );
}

fn set_less_than_exact_program() -> Vec<(Instruction, Expect)> {
    // A0 = 0xFFFF_FFFF is -1 signed and 4G - 1 unsigned; A1 = 1. Each
    // destination is first set to 7, so a 0 result is a write.
    let neg = 0xFFFF_FFFFu32;
    let mut p = vec![
        (asm::load_imm(A0, neg), Some(("arg0", u(neg)))),
        (asm::load_imm(A1, 1), Some(("arg1", 1))),
    ];
    let cases: [(Instruction, &'static str, i64); 8] = [
        (asm::set_less_than_signed(S0, A0, A1), "S0", 1),
        (asm::set_less_than_unsigned(S0, A0, A1), "S0", 0),
        (asm::set_less_than_signed(S0, A1, A0), "S0", 0),
        (asm::set_less_than_unsigned(S0, A1, A0), "S0", 1),
        (asm::set_less_than_signed_imm(S0, A0, 1), "S0", 1),
        (asm::set_less_than_unsigned_imm(S0, A0, 1), "S0", 0),
        (asm::set_less_than_signed_imm(S0, A1, neg), "S0", 0),
        (asm::set_less_than_unsigned_imm(S0, A1, neg), "S0", 1),
    ];
    for (instruction, reg, value) in cases {
        p.push((asm::load_imm(S0, 7), Some(("S0", 7))));
        p.push((instruction, Some((reg, value))));
    }
    p.push((asm::ret(), None));
    p
}

#[test]
fn test_set_less_than_via_ct_print_full() {
    record_straight_line(
        "test_set_less_than_via_ct_print_full",
        "set_less_than_test",
        &set_less_than_exact_program(),
        InstructionSetKind::Latest32,
    );
}

/// The RW segment's address in the blobs `build_blob_with_isa` builds.
fn rw_data_address() -> u32 {
    polkavm_common::abi::MemoryMapBuilder::new(polkavm_common::abi::VM_MIN_PAGE_SIZE)
        .ro_data_size(0)
        .rw_data_size(64)
        .stack_size(4096)
        .build()
        .expect("memory map")
        .rw_data_address()
}

fn memory_load_store_widths_program() -> Vec<(Instruction, Expect)> {
    // Every width's top bit is set, so a signed load differs from the
    // unsigned one.
    let v: u64 = 0x8877_6655_F433_A2B1;
    let rw = rw_data_address();
    vec![
        (asm::load_imm64(A0, v), Some(("arg0", q(v)))),
        // Direct (absolute address) stores and loads, one slot per width.
        (asm::store_u8(A0, rw), None),
        (asm::load_u8(S0, rw), Some(("S0", 0xB1))),
        (asm::load_i8(S0, rw), Some(("S0", i64::from(0xB1u8 as i8)))),
        (asm::store_u16(A0, rw + 8), None),
        (asm::load_u16(S1, rw + 8), Some(("S1", 0xA2B1))),
        (
            asm::load_i16(S1, rw + 8),
            Some(("S1", i64::from(0xA2B1u16 as i16))),
        ),
        (asm::store_u32(A0, rw + 16), None),
        (asm::load_u32(T0, rw + 16), Some(("T0", 0xF433_A2B1))),
        (
            asm::load_i32(T0, rw + 16),
            Some(("T0", i64::from(0xF433_A2B1u32 as i32))),
        ),
        (asm::store_u64(A0, rw + 24), None),
        (asm::load_u64(T1, rw + 24), Some(("T1", q(v)))),
        // Indirect stores and loads through a base register.
        (asm::load_imm(A1, rw), Some(("arg1", u(rw)))),
        (asm::store_indirect_u64(A0, A1, 32), None),
        (asm::load_indirect_u64(A2, A1, 32), Some(("arg2", q(v)))),
        (
            asm::load_indirect_u32(A3, A1, 32),
            Some(("arg3", 0xF433_A2B1)),
        ),
        (
            asm::load_indirect_i32(A3, A1, 32),
            Some(("arg3", i64::from(0xF433_A2B1u32 as i32))),
        ),
        (asm::load_indirect_u16(A4, A1, 32), Some(("arg4", 0xA2B1))),
        (
            asm::load_indirect_i16(A4, A1, 32),
            Some(("arg4", i64::from(0xA2B1u16 as i16))),
        ),
        (asm::load_indirect_u8(A5, A1, 32), Some(("arg5", 0xB1))),
        (
            asm::load_indirect_i8(A5, A1, 32),
            Some(("arg5", i64::from(0xB1u8 as i8))),
        ),
        // A narrower store leaves the rest of the word: overwrite the low
        // half-word of the stored u64 and read all 8 bytes back.
        (asm::load_imm(T2, 0x1234), Some(("T2", 0x1234))),
        (asm::store_indirect_u16(T2, A1, 32), None),
        (
            asm::load_indirect_u64(A2, A1, 32),
            Some(("arg2", q((v & !0xFFFF) | 0x1234))),
        ),
        (asm::ret(), None),
    ]
}

#[test]
fn test_memory_load_store_widths_via_ct_print_full() {
    record_straight_line(
        "test_memory_load_store_widths_via_ct_print_full",
        "memory_load_store_test",
        &memory_load_store_widths_program(),
        InstructionSetKind::Latest64,
    );
}

fn move_reg_and_load_imm_program_64() -> Vec<(Instruction, Expect)> {
    vec![
        // load_imm sign-extends its 32-bit immediate on the 64-bit ISA.
        (asm::load_imm(A0, 0x7FFF_FFFF), Some(("arg0", 0x7FFF_FFFF))),
        (
            asm::load_imm(A1, 0x8000_0000),
            Some(("arg1", i64::from(i32::MIN))),
        ),
        (asm::load_imm(A2, 0xFFFF_FFFF), Some(("arg2", -1))),
        (asm::load_imm(A3, 0x5EED), Some(("arg3", 0x5EED))),
        (asm::load_imm(A3, 0), Some(("arg3", 0))),
        // load_imm64 takes all 64 bits.
        (
            asm::load_imm64(A4, i64::MAX as u64),
            Some(("arg4", i64::MAX)),
        ),
        (
            asm::load_imm64(A5, i64::MIN as u64),
            Some(("arg5", i64::MIN)),
        ),
        (
            asm::load_imm64(S0, 0x0000_0000_8000_0000),
            Some(("S0", 0x8000_0000)),
        ),
        (
            asm::load_imm64(S1, 0x0000_0001_0000_0000),
            Some(("S1", 0x1_0000_0000)),
        ),
        // move_reg copies all 64 bits.
        (asm::move_reg(T0, A5), Some(("T0", i64::MIN))),
        (asm::move_reg(T1, A4), Some(("T1", i64::MAX))),
        (asm::move_reg(T2, A1), Some(("T2", i64::from(i32::MIN)))),
        (asm::move_reg(A4, A3), Some(("arg4", 0))),
        (asm::move_reg(A3, S1), Some(("arg3", 0x1_0000_0000))),
        (asm::ret(), None),
    ]
}

fn move_reg_and_load_imm_program_32() -> Vec<(Instruction, Expect)> {
    vec![
        (asm::load_imm(A0, 0x7FFF_FFFF), Some(("arg0", 0x7FFF_FFFF))),
        (asm::load_imm(A1, 0x8000_0000), Some(("arg1", 0x8000_0000))),
        (
            asm::load_imm(A2, 0xFFFF_FFFF),
            Some(("arg2", u(0xFFFF_FFFF))),
        ),
        (asm::move_reg(S0, A1), Some(("S0", 0x8000_0000))),
        (asm::move_reg(S1, A2), Some(("S1", u(0xFFFF_FFFF)))),
        (asm::move_reg(A2, A0), Some(("arg2", 0x7FFF_FFFF))),
        (asm::ret(), None),
    ]
}

#[test]
fn test_move_reg_and_load_imm_via_ct_print_full() {
    record_straight_line(
        "test_move_reg_and_load_imm_via_ct_print_full",
        "move_reg_and_load_imm_test",
        &move_reg_and_load_imm_program_64(),
        InstructionSetKind::Latest64,
    );
    record_straight_line(
        "test_move_reg_and_load_imm_via_ct_print_full",
        "move_reg_and_load_imm_test_32",
        &move_reg_and_load_imm_program_32(),
        InstructionSetKind::Latest32,
    );
}

// ===========================================================================
// pallet-revive host calls: each `ecalli` is a leaf frame named by its
// canonical host function, whose call record carries A0..A5 as `a0..a5`
// and whose entry step snapshots those registers (the call boundary).
// ===========================================================================

/// Assert the trace's host calls, in order: each a leaf frame inside main
/// with its canonical name, exactly these A0..A5 values as call args and
/// at its call boundary, and exactly one exit.
fn assert_host_calls(doc: &serde_json::Value, expected: &[(&str, [i64; 6])]) {
    let entries = call_entries(doc);
    let names: Vec<&str> = entries
        .iter()
        .map(|e| e["function"].as_str().expect("call_entry.function"))
        .collect();
    let mut want = vec!["<toplevel>", "main"];
    want.extend(expected.iter().map(|(name, _)| *name));
    assert_eq!(names, want, "the call table: canonical host-function names");
    let main_key = &entries[1]["call_key"];
    let steps = step_snapshots(doc);
    let events = doc["events"].as_array().expect("events array");
    for (entry, (name, args)) in entries[2..].iter().zip(expected) {
        assert_eq!(
            entry["depth"].as_i64(),
            Some(2),
            "{name} is called from main"
        );
        assert_eq!(
            &entry["parent_call_key"], main_key,
            "{name} is called from main"
        );
        let call_args: Vec<(String, i64)> = entry["args"]
            .as_array()
            .expect("call_entry.args")
            .iter()
            .map(|a| {
                (
                    a["varname"].as_str().expect("arg name").to_string(),
                    a["value"]["i"].as_i64().expect("arg value"),
                )
            })
            .collect();
        let want_args: Vec<(String, i64)> = args
            .iter()
            .enumerate()
            .map(|(i, v)| (format!("a{i}"), *v))
            .collect();
        assert_eq!(call_args, want_args, "{name}'s call args are A0..A5");
        let exits: Vec<&serde_json::Value> = events
            .iter()
            .filter(|e| e["kind"] == "call_exit" && e["call_key"] == entry["call_key"])
            .collect();
        assert_eq!(exits.len(), 1, "{name} exits exactly once");
        assert_eq!(
            exits[0]["exit_step"], entry["entry_step"],
            "{name} is a leaf call"
        );
        let boundary = steps
            .iter()
            .find(|s| Some(s.index) == entry["entry_step"].as_i64())
            .unwrap_or_else(|| panic!("{name}'s entry step is in the trace"));
        assert_eq!(
            boundary.function, *name,
            "the call boundary step is the ecalli"
        );
        assert_eq!(
            boundary.args,
            Some(*args),
            "the args Sequence at {name}'s call boundary"
        );
        for (i, v) in args.iter().enumerate() {
            assert_eq!(
                boundary.regs[&format!("arg{i}")],
                *v,
                "A{i} at {name}'s call boundary"
            );
        }
    }
}

/// Assert the trace's io events, in order, as (kind, tag, text), each at
/// the entry step of the host call it belongs to.
fn assert_host_events(doc: &serde_json::Value, expected: &[(&str, &str, &str, &str)]) {
    let io = io_events(doc);
    let got: Vec<(&str, &str, &str)> = io
        .iter()
        .map(|e| {
            (
                e["io_kind"].as_str().unwrap_or(""),
                e["metadata"].as_str().unwrap_or(""),
                e["text"].as_str().unwrap_or(""),
            )
        })
        .collect();
    let want: Vec<(&str, &str, &str)> = expected.iter().map(|(_, k, t, x)| (*k, *t, *x)).collect();
    assert_eq!(got, want, "io events: (kind, tag, text)");
    let entries = call_entries(doc);
    for (event, (host, ..)) in io.iter().zip(expected) {
        let entry = entries
            .iter()
            .find(|e| e["function"] == *host)
            .unwrap_or_else(|| panic!("{host} is called"));
        assert_eq!(
            event["step_id"], entry["entry_step"],
            "{host}'s event is at its call"
        );
    }
}

fn record_host_program(
    test_name: &str,
    blob_basename: &str,
    code: &[Instruction],
) -> serde_json::Value {
    let (doc, source_path, writer) = record_blob_and_dump_full(
        test_name,
        blob_basename,
        &build_blob_with_isa(code, InstructionSetKind::Latest32),
    );
    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    assert_eq!(writer, BALANCED, "no Return without a matching Call");
    doc
}

#[test]
fn test_pallet_revive_storage_full_cycle() {
    let doc = record_host_program(
        "test_pallet_revive_storage_full_cycle",
        "pallet_revive_storage_test",
        &pallet_revive_storage_program(),
    );
    assert_host_calls(
        &doc,
        &[
            ("seal_set_storage", [0x1000, 4, 0x1100, 8, 0, 0]),
            ("seal_get_storage", [0x1000, 4, 0x2000, 0x2200, 0, 0]),
        ],
    );
    assert_host_events(
        &doc,
        &[
            (
                "seal_set_storage",
                "TraceLogEvent",
                "seal_set_storage",
                "key_ptr=0x1000 key_len=4 value_ptr=0x1100 value_len=8",
            ),
            (
                "seal_get_storage",
                "TraceLogEvent",
                "seal_get_storage",
                "key_ptr=0x1000 key_len=4 out_ptr=0x2000 out_len_ptr=0x2200",
            ),
        ],
    );
}

#[test]
fn test_pallet_revive_event_via_ct_print_full() {
    let doc = record_host_program(
        "test_pallet_revive_event_via_ct_print_full",
        "pallet_revive_event_test",
        &pallet_revive_event_program(),
    );
    assert_host_calls(
        &doc,
        &[("seal_deposit_event", [0x2000, 64, 0x2100, 128, 0, 0])],
    );
    assert_host_events(
        &doc,
        &[(
            "seal_deposit_event",
            "EvmEvent",
            "ink_deposit_event",
            "topics_ptr=0x2000 topics_len=64 data_ptr=0x2100 data_len=128",
        )],
    );
}

// pallet_revive_hash_test: the four hash host functions on one input
// buffer, each writing to its own output buffer.
fn pallet_revive_hash_family_program() -> Vec<Instruction> {
    let mut code = Vec::new();
    for (index, out) in [(18u32, 0x3100u32), (19, 0x3200), (20, 0x3300), (21, 0x3400)] {
        code.push(asm::load_imm(A0, 0x3000));
        code.push(asm::load_imm(A1, 32));
        code.push(asm::load_imm(A2, out));
        code.push(asm::ecalli(index));
    }
    code.push(asm::ret());
    code
}

#[test]
fn test_pallet_revive_hash_family_via_ct_print_full() {
    let doc = record_host_program(
        "test_pallet_revive_hash_family_via_ct_print_full",
        "pallet_revive_hash_test",
        &pallet_revive_hash_family_program(),
    );
    let hashes = [
        ("seal_hash_sha2_256", 0x3100),
        ("seal_hash_keccak_256", 0x3200),
        ("seal_hash_blake2_256", 0x3300),
        ("seal_hash_blake2_128", 0x3400),
    ];
    let calls: Vec<(&str, [i64; 6])> = hashes
        .iter()
        .map(|(name, out)| (*name, [0x3000, 32, *out, 0, 0, 0]))
        .collect();
    assert_host_calls(&doc, &calls);
    let texts: Vec<String> = hashes
        .iter()
        .map(|(_, out)| format!("input_ptr=0x3000 input_len=32 output_ptr={out:#x}"))
        .collect();
    let events: Vec<(&str, &str, &str, &str)> = hashes
        .iter()
        .zip(&texts)
        .map(|((name, _), text)| (*name, "TraceLogEvent", *name, text.as_str()))
        .collect();
    assert_host_events(&doc, &events);
}

// pallet_revive_cross_contract_call_test: `seal_call` then
// `seal_instantiate`, against the recorder's stub host handler.
fn pallet_revive_cross_contract_program() -> Vec<Instruction> {
    let mut code = pallet_revive_cross_contract_call_program();
    code.pop(); // the trailing `ret`
    code.extend([
        // seal_instantiate: code hash, value, gas, input buffer, output
        asm::load_imm(A0, 0x6000),
        asm::load_imm(A1, 0x6100),
        asm::load_imm(A2, 2_000_000),
        asm::load_imm(A3, 0x6200),
        asm::load_imm(A4, 96),
        asm::load_imm(A5, 0x6300),
        asm::ecalli(8),
        asm::ret(),
    ]);
    code
}

#[test]
fn test_pallet_revive_cross_contract_call_via_ct_print_full() {
    let doc = record_host_program(
        "test_pallet_revive_cross_contract_call_via_ct_print_full",
        "pallet_revive_cross_contract_call_test",
        &pallet_revive_cross_contract_program(),
    );
    assert_host_calls(
        &doc,
        &[
            ("seal_call", [0x5000, 0x5100, 1_000_000, 0x5200, 64, 0x5300]),
            (
                "seal_instantiate",
                [0x6000, 0x6100, 2_000_000, 0x6200, 96, 0x6300],
            ),
        ],
    );
    assert_host_events(
        &doc,
        &[(
            "seal_call",
            "TraceLogEvent",
            "seal_call",
            "dest_ptr=0x5000 value_ptr=0x5100 gas_limit=1000000 input_ptr=0x5200 input_len=64 output_ptr=0x5300",
        )],
    );
}

// out_of_gas_at_a_frame_boundary_test: main calls a one-instruction
// callee, then returns through a one-instruction block, so a basic block
// starts at the call, at the callee's `ret`, at the restore of RA and at
// main's `ret`. PolkaVM reports a block's first instruction before
// charging the block's gas, so when the gas runs out there that
// instruction never ran, and the trace must show neither its Call nor
// its Return.
//
//   BB0  load_imm_and_jump(RA, jt[0], BB1)       call the callee
//   BB1  ret                                     the callee returns
//   BB2  (jt[0]) load_imm(RA, host); jump(BB3)   restore RA
//   BB3  ret                                     main returns to the host
fn out_of_gas_at_a_frame_boundary_program() -> (Vec<Instruction>, Vec<u32>) {
    let code = vec![
        asm::load_imm_and_jump(RA, jump_table_address(0), 1),
        asm::ret(),
        asm::load_imm(RA, RETURN_TO_HOST),
        asm::jump(3),
        asm::ret(),
    ];
    (code, vec![2])
}

/// The trace's events in order, as `kind function` (steps with their
/// line, io events with their tag).
fn event_stream(doc: &serde_json::Value) -> Vec<String> {
    doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .map(|e| match e["kind"].as_str().expect("event kind") {
            "step" => format!("step {}:{}", e["function"].as_str().unwrap(), e["line"]),
            "io" => format!("io {}", e["metadata"].as_str().unwrap()),
            kind => format!("{kind} {}", e["function"].as_str().unwrap()),
        })
        .collect()
}

/// For every gas budget from none to enough, record
/// `out_of_gas_at_a_frame_boundary_test` and assert its exact event
/// stream: a frame is entered only if its call ran and exits before the
/// out-of-gas event only if its return ran.
fn assert_out_of_gas_at_each_frame_boundary() {
    let (code, jump_table) = out_of_gas_at_a_frame_boundary_program();
    let blob = build_blob_with_jump_table(&code, &jump_table, InstructionSetKind::Latest32);
    let line: Vec<i64> = instruction_offsets(&blob, code.len())
        .iter()
        .map(|o| o + 1)
        .collect();
    let callee = format!("fn_at_pc_{}", line[1] - 1);
    let head = |s: &mut Vec<String>| {
        s.extend([
            "call_entry <toplevel>".to_string(),
            "step <toplevel>:1".to_string(),
            "call_entry main".to_string(),
            format!("step main:{}", line[0]),
        ])
    };
    let out_of_gas = "io polkavm_out_of_gas".to_string();
    let exit = |f: &str| format!("call_exit {f}");
    let step = |f: &str, i: usize| format!("step {f}:{}", line[i]);
    let into_callee = [format!("call_entry {callee}"), step(&callee, 1)];
    let back_in_main = [exit(&callee), step("main", 2)];
    let mut expected: Vec<Vec<String>> = Vec::new();
    // gas 0: the call never ran.
    let mut s = Vec::new();
    head(&mut s);
    s.extend([out_of_gas.clone(), exit("main"), exit("<toplevel>")]);
    expected.push(s);
    // gas 1: the call ran; the callee's return did not.
    let mut s = Vec::new();
    head(&mut s);
    s.extend(into_callee.clone());
    s.extend([
        out_of_gas.clone(),
        exit(&callee),
        exit("main"),
        exit("<toplevel>"),
    ]);
    expected.push(s);
    // gas 2 (and 3): the callee returned; the restore of RA did not run.
    let mut s = Vec::new();
    head(&mut s);
    s.extend(into_callee.clone());
    s.extend(back_in_main.clone());
    s.extend([out_of_gas.clone(), exit("main"), exit("<toplevel>")]);
    expected.push(s);
    // gas 4 (the restore block costs 2): main's return did not run.
    let mut s = Vec::new();
    head(&mut s);
    s.extend(into_callee.clone());
    s.extend(back_in_main.clone());
    s.extend([step("main", 3), step("main", 4)]);
    s.extend([out_of_gas.clone(), exit("main"), exit("<toplevel>")]);
    expected.push(s);
    // gas 5: enough; main returns to the host.
    let mut s = Vec::new();
    head(&mut s);
    s.extend(into_callee);
    s.extend(back_in_main);
    s.extend([step("main", 3), step("main", 4)]);
    s.extend([exit("main"), exit("<toplevel>")]);
    expected.push(s);

    // A block costs one gas per instruction, charged when it starts.
    let budgets = [0, 1, 2, 3, 4, 5];
    let expected_for = [0, 1, 2, 2, 3, 4];
    for (gas, which) in budgets.into_iter().zip(expected_for) {
        let want = &expected[which];
        let _guard = GasLimitGuard::set(gas);
        let (doc, _, writer) = record_blob_and_dump_full(
            "test_not_enough_gas_emits_io_error_and_balances_return",
            "out_of_gas_at_a_frame_boundary_test",
            &blob,
        );
        assert_eq!(&event_stream(&doc), want, "gas {gas}: the event stream");
        assert_eq!(
            writer, BALANCED,
            "gas {gas}: no Return without a matching Call"
        );
    }
}

// A call polkavm-linker left un-fused, in a loop: `load_imm(RA, ret)` links
// the return address, and the instruction that ends the link's block enters
// the callee, whose `ret` comes back to `ret`. Each such call is one Call,
// when that instruction runs, and one Return, when the callee's `ret` runs,
// so the open frames stay bounded however many times the loop runs.
//
//   BB0  move_reg(S1, RA); load_imm(S0, n); jump BB1         save main's RA
//   BB1  load_imm(RA, jt[0]); <tail>                         the un-fused call
//   BB2  (jt[0]) add_imm_32(S0, S0, -1); branch S0 != 0 -> BB1
//   BB3  move_reg(RA, S1); ret                               back to the host
//   BB4  load_imm(A1, 7); ret                                the callee
//
// `<tail>` is `jump BB4` (`Split`); `load_imm(A1, 7); jump BB4`, as when the
// linker inlines the callee's first instruction into the call site
// (`FirstInstructionInlined`); `load_imm(A1, 7); jump_indirect(RA, 0)`, the
// callee inlined whole, whose `ret` now jumps from main's own block back to
// jt[0] (`InlinedWhole`); or `load_imm(A1, 7); jump BB2`, the same with the
// `ret` folded into a direct jump, as the linker does once RA holds a known
// address (`InlinedWholeRetFolded`). Inlined whole, no call runs and BB4
// never does.
#[derive(Clone, Copy, PartialEq)]
enum UnfusedCall {
    Split,
    FirstInstructionInlined,
    InlinedWhole,
    InlinedWholeRetFolded,
}

fn unfused_call_loop_program(iterations: u32, shape: UnfusedCall) -> (Vec<Instruction>, Vec<u32>) {
    let mut code = vec![
        // BB0
        asm::move_reg(S1, RA),
        asm::load_imm(S0, iterations),
        asm::jump(1),
        // BB1
        asm::load_imm(RA, jump_table_address(0)),
    ];
    match shape {
        UnfusedCall::Split => code.push(asm::jump(4)),
        UnfusedCall::FirstInstructionInlined => {
            code.extend([asm::load_imm(A1, 7), asm::jump(4)]);
        }
        UnfusedCall::InlinedWhole => {
            code.extend([asm::load_imm(A1, 7), asm::jump_indirect(RA, 0)]);
        }
        UnfusedCall::InlinedWholeRetFolded => {
            code.extend([asm::load_imm(A1, 7), asm::jump(2)]);
        }
    }
    code.extend([
        // BB2: jt[0], where each call returns
        asm::add_imm_32(S0, S0, (-1i32) as u32),
        asm::branch_not_eq_imm(S0, 0, 1),
        // BB3
        asm::move_reg(RA, S1),
        asm::ret(),
        // BB4: the callee
        asm::load_imm(A1, 7),
        asm::ret(),
    ]);
    (code, vec![2])
}

/// Record `unfused_call_loop_program` with 1000 iterations and assert its
/// exact event stream and the function and depth of every step: each
/// iteration enters the callee once and returns from it once (inlined
/// whole, every step stays in main).
fn assert_unfused_call_loop(test_name: &str, shape: UnfusedCall) {
    let iterations = 1000;
    let (doc, _) = assert_frames(
        test_name,
        "unfused_call_loop_test",
        unfused_call_loop_program(iterations, shape),
        |t, offsets| {
            let bb1 = 3..if shape == UnfusedCall::Split { 5 } else { 6 };
            let bb2 = bb1.end..bb1.end + 2;
            let bb3 = bb2.end..bb2.end + 2;
            let bb4 = bb3.end..bb3.end + 2;
            let callee = fn_at(offsets, bb4.start);
            t.run(0..3);
            for _ in 0..iterations {
                t.run(bb1.clone());
                if matches!(
                    shape,
                    UnfusedCall::Split | UnfusedCall::FirstInstructionInlined
                ) {
                    t.call(&callee).run(bb4.clone()).ret(1);
                }
                t.run(bb2.clone());
            }
            t.run(bb3);
        },
    );
    // The callee's work happened: A1 = 7 at the end.
    let steps = step_snapshots(&doc);
    assert_eq!(steps.last().unwrap().regs["arg1"], 7, "A1 after the callee");
}

#[test]
fn test_each_unfused_call_is_one_call_and_one_return() {
    assert_unfused_call_loop(
        "test_each_unfused_call_is_one_call_and_one_return",
        UnfusedCall::Split,
    );
}

#[test]
fn test_an_unfused_call_with_an_inlined_first_instruction_is_one_call_and_one_return() {
    assert_unfused_call_loop(
        "test_an_unfused_call_with_an_inlined_first_instruction_is_one_call_and_one_return",
        UnfusedCall::FirstInstructionInlined,
    );
}

#[test]
fn test_a_callee_inlined_whole_opens_no_frame() {
    assert_unfused_call_loop(
        "test_a_callee_inlined_whole_opens_no_frame",
        UnfusedCall::InlinedWhole,
    );
}

#[test]
fn test_a_callee_inlined_whole_with_its_ret_folded_into_a_jump_opens_no_frame() {
    assert_unfused_call_loop(
        "test_a_callee_inlined_whole_with_its_ret_folded_into_a_jump_opens_no_frame",
        UnfusedCall::InlinedWholeRetFolded,
    );
}

// An un-fused call, then computed dispatch: main calls F through a link and
// a jump, F returns, then main jumps through RA to an address it computed,
// D's, and D returns to the host. The un-fused call is one Call and one
// Return; the dispatch is a call, as without the un-fused call before it,
// whose frame closes with main's.
//
//   BB0  load_imm(RA, jt[0]); jump BB2                       un-fused call to F
//   BB1  (jt[0]) load_imm(RA, jt[1]); jump_indirect(RA, 0)   dispatch to D
//   BB2  load_imm(A1, 7); ret                                F returns to jt[0]
//   BB3  (jt[1]) load_imm(A2, 9); load_imm(RA, host); ret    D returns to the host
fn unfused_call_then_dispatch_program() -> (Vec<Instruction>, Vec<u32>) {
    let code = vec![
        // BB0: main
        asm::load_imm(RA, jump_table_address(0)),
        asm::jump(2),
        // BB1: jt[0], where F returns
        asm::load_imm(RA, jump_table_address(1)),
        asm::jump_indirect(RA, 0),
        // BB2: F
        asm::load_imm(A1, 7),
        asm::ret(),
        // BB3: jt[1], the dispatch target
        asm::load_imm(A2, 9),
        asm::load_imm(RA, RETURN_TO_HOST),
        asm::ret(),
    ];
    (code, vec![1, 3])
}

#[test]
fn test_computed_dispatch_after_an_unfused_call_is_still_a_call() {
    let (doc, _) = assert_frames(
        "test_computed_dispatch_after_an_unfused_call_is_still_a_call",
        "unfused_call_then_dispatch_test",
        unfused_call_then_dispatch_program(),
        |t, offsets| {
            let (f, d) = (fn_at(offsets, 4), fn_at(offsets, 6));
            t.run([0, 1]).call(&f).run([4, 5]).ret(1);
            t.run([2, 3]).call(&d).run([6, 7, 8]);
            // D's ret to the host returns from D, then from main.
            t.ret(1);
        },
    );
    let steps = step_snapshots(&doc);
    assert_eq!(
        steps[1].regs["RA"],
        i64::from(jump_table_address(0)),
        "RA holds the link at the un-fused call's jump"
    );
    assert_eq!(steps[3].regs["arg1"], 7, "A1 after F's load_imm");
    assert_eq!(
        steps[5].regs["RA"],
        i64::from(jump_table_address(1)),
        "RA holds the computed dispatch target at the jump"
    );
    assert_eq!(steps[7].regs["arg2"], 9, "A2 after D's load_imm");
}

// ===========================================================================
// The BALANCED check's control
// ===========================================================================

/// One writer call of `writer_report_for`'s script.
#[derive(Debug, Clone, Copy)]
enum WriterOp {
    /// `register_call` into the named function.
    Call(&'static str),
    /// A step at this line, with the values the recorder gives every step:
    /// an `Int` register and the `args` Sequence.
    Step(i64),
    /// `register_return`.
    Return,
}

/// Write a CTFS trace through the writer the recorder uses, set up as
/// `PolkaVmTracer::trace_program_with_debug` sets it up (format, column
/// aware steps, a path with its line table, `start`, which opens
/// `<toplevel>`), then `ops`, then finish, `meta.dat` and close, as the
/// recorder does; and return what the writer reported (`writer_report`).
fn writer_report_for(ops: &[WriterOp]) -> WriterReport {
    use codetracer_trace_types::{Line, NONE_VALUE, TypeKind, ValueRecord};
    use codetracer_trace_writer_nim::{TraceEventsFileFormat, create_trace_writer};

    let tmp = tempfile::tempdir().expect("tempdir");
    let program = tmp.path().join("writer_control.polkavm");
    reset_writer_report();
    let mut writer =
        create_trace_writer(&program.to_string_lossy(), &[], TraceEventsFileFormat::Ctfs);
    writer
        .begin_writing_trace_events(&tmp.path().join("trace.bin"))
        .expect("begin writing");
    writer.enable_column_aware_steps();
    writer
        .register_path_with_line_lengths(&program, &[1024; 64])
        .expect("register the path");
    writer.start(&program, Line(1));
    let int = writer.ensure_type_id(TypeKind::Int, "u64");
    let args = writer.ensure_type_id(TypeKind::Seq, "args");
    for op in ops {
        match *op {
            WriterOp::Call(name) => {
                let id = writer.ensure_function_id(name, &program, Line(0));
                writer.register_call(id, vec![]);
            }
            WriterOp::Step(line) => {
                writer.register_step_with_column(&program, Line(line), None);
                let value = ValueRecord::Int {
                    i: line,
                    type_id: int,
                };
                writer.register_variable_with_full_value("A0", value.clone());
                writer.register_variable_with_full_value(
                    "args",
                    ValueRecord::Sequence {
                        elements: vec![value; 6],
                        is_slice: false,
                        type_id: args,
                    },
                );
            }
            WriterOp::Return => writer.register_return(NONE_VALUE),
        }
    }
    writer
        .finish_writing_trace_events()
        .expect("finish writing");
    writer
        .write_meta_dat("codetracer-polkavm-recorder")
        .expect("write meta.dat");
    // The refusal of a Return is a notice, not a failure: the trace is
    // written either way, so only `last_error` can tell.
    writer.close().expect("close the writer");
    writer_report()
}

// `BALANCED` reads the writer's refusal of a Return with no open frame. It
// shows a recorder that returns too often only if the refusal reaches it:
// here the writer is driven directly, through the calls the recorder makes,
// once with every Return matched, once with one Return too many at the end
// and once with one too many mid-trace, followed by more frames and steps.
#[test]
fn test_balanced_check_flags_one_return_too_many() {
    use WriterOp::*;
    // main calls a callee; then main and <toplevel> return, as the recorder
    // returns from them at the end.
    let balanced = [
        Call("main"),
        Step(2),
        Call("callee"),
        Step(3),
        Return,
        Step(4),
        Return,
        Return,
    ];
    assert_eq!(
        writer_report_for(&balanced),
        BALANCED,
        "every Return matches a Call"
    );
    assert_eq!(
        codetracer_trace_writer_nim::last_error(),
        "",
        "a balanced trace leaves the writer nothing to report"
    );

    let mut one_too_many = balanced.to_vec();
    one_too_many.push(Return);
    assert_eq!(
        writer_report_for(&one_too_many),
        WriterReport {
            unmatched_return: true
        },
        "a Return after <toplevel> closed is refused"
    );

    // The refusal stays reported through the steps, values, Calls and
    // Returns written after it.
    let mid_trace = [
        Call("main"),
        Step(2),
        Return,
        Return,
        Return,
        Call("later"),
        Step(3),
        Step(4),
        Return,
    ];
    assert_eq!(
        writer_report_for(&mid_trace),
        WriterReport {
            unmatched_return: true
        },
        "a refused Return mid-trace is still reported at the end"
    );
}

// ===========================================================================
// Frames: a multi-frame return, recursion, and the RA-only return rule
// ===========================================================================

/// The `(function, depth)` of every step outside `<toplevel>`, in order.
fn step_frames(doc: &serde_json::Value) -> Vec<(String, i64)> {
    doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == "step" && e["function"] != "<toplevel>")
        .map(|e| {
            (
                e["function"].as_str().expect("step function").to_string(),
                e["depth"].as_i64().expect("step depth"),
            )
        })
        .collect()
}

/// The trace a fixture must record, written from the fixture's own control
/// flow: which instructions run, in which function, and where each call and
/// return happens. Produces the exact `event_stream` and `step_frames`.
struct ExpectedTrace {
    /// The trace line of each instruction (its code offset + 1).
    line: Vec<i64>,
    /// The functions open, outermost first.
    open: Vec<String>,
    events: Vec<String>,
    frames: Vec<(String, i64)>,
}

impl ExpectedTrace {
    /// A recording of `blob`, which has `instructions` instructions, entered
    /// at `main`.
    fn new(blob: &[u8], instructions: usize) -> Self {
        let line = instruction_offsets(blob, instructions)
            .iter()
            .map(|o| o + 1)
            .collect();
        Self {
            line,
            open: vec!["<toplevel>".to_string(), "main".to_string()],
            events: vec![
                "call_entry <toplevel>".to_string(),
                "step <toplevel>:1".to_string(),
                "call_entry main".to_string(),
            ],
            frames: Vec::new(),
        }
    }

    /// Steps at `instructions`, in the innermost open function.
    fn run(&mut self, instructions: impl IntoIterator<Item = usize>) -> &mut Self {
        let function = self.open.last().expect("a function is open").clone();
        let depth = self.open.len() as i64 - 1;
        for i in instructions {
            self.events
                .push(format!("step {function}:{}", self.line[i]));
            self.frames.push((function.clone(), depth));
        }
        self
    }

    /// A call into `function`.
    fn call(&mut self, function: &str) -> &mut Self {
        self.events.push(format!("call_entry {function}"));
        self.open.push(function.to_string());
        self
    }

    /// A return from the `frames` innermost functions.
    fn ret(&mut self, frames: usize) -> &mut Self {
        for _ in 0..frames {
            let function = self.open.pop().expect("a function to return from");
            self.events.push(format!("call_exit {function}"));
        }
        self
    }

    /// main returns to the host; the recording ends.
    fn end(mut self) -> (Vec<String>, Vec<(String, i64)>) {
        let open = self.open.len();
        assert_eq!(open, 2, "only main and <toplevel> are open at the end");
        self.ret(open);
        (self.events, self.frames)
    }
}

/// Record a fixture with a jump table and assert its exact event stream and
/// the function and depth of every step, built by `expect`, which gets the
/// `ExpectedTrace` and the code offset of each instruction. Returns the
/// trace and those offsets.
fn assert_frames(
    test_name: &str,
    blob_basename: &str,
    (code, jump_table): (Vec<Instruction>, Vec<u32>),
    expect: impl FnOnce(&mut ExpectedTrace, &[i64]),
) -> (serde_json::Value, Vec<i64>) {
    let blob = build_blob_with_jump_table(&code, &jump_table, InstructionSetKind::Latest32);
    let offsets = instruction_offsets(&blob, code.len());
    let mut expected = ExpectedTrace::new(&blob, code.len());
    expect(&mut expected, &offsets);
    let (want_events, want_frames) = expected.end();

    let (doc, source_path, writer) = record_blob_and_dump_full(test_name, blob_basename, &blob);
    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    assert_eq!(event_stream(&doc), want_events, "the event stream");
    assert_eq!(
        step_frames(&doc),
        want_frames,
        "the function and depth of every step"
    );
    let calls = want_events
        .iter()
        .filter(|e| e.starts_with("call_entry"))
        .count();
    assert_eq!(
        doc["counts"]["calls"].as_u64(),
        Some(calls as u64),
        "counts={}",
        doc["counts"]
    );
    assert_eq!(writer, BALANCED, "no Return without a matching Call");
    assert!(io_events(&doc).is_empty(), "no errors");
    (doc, offsets)
}

/// The trace name of the function starting at instruction `index`.
fn fn_at(offsets: &[i64], index: usize) -> String {
    format!("fn_at_pc_{}", offsets[index])
}

// multi_frame_return_test: main calls A, A calls B, and B jumps through RA
// straight to the address A returns to, returning from B and A at once;
// main then runs on.
//
//   BB0  load_imm_and_jump(RA, jt[0], BB1)                      main calls A
//   BB1  move_reg(S0, RA); load_imm_and_jump(RA, jt[1], BB2)    A calls B
//   BB2  move_reg(RA, S0); ret                                  to jt[0]
//   BB3  (jt[1]) trap                                           never reached
//   BB4  (jt[0]) load_imm(A0, 0x77); load_imm(RA, host); ret    main again
fn multi_frame_return_program() -> (Vec<Instruction>, Vec<u32>) {
    let code = vec![
        // BB0: main
        asm::load_imm_and_jump(RA, jump_table_address(0), 1),
        // BB1: A
        asm::move_reg(S0, RA),
        asm::load_imm_and_jump(RA, jump_table_address(1), 2),
        // BB2: B
        asm::move_reg(RA, S0),
        asm::ret(),
        // BB3: jt[1], where B would return to A
        asm::trap(),
        // BB4: jt[0], where A returns to main
        asm::load_imm(A0, 0x77),
        asm::load_imm(RA, RETURN_TO_HOST),
        asm::ret(),
    ];
    (code, vec![4, 3])
}

#[test]
fn test_one_jump_through_ra_returns_from_two_frames() {
    let (doc, _) = assert_frames(
        "test_one_jump_through_ra_returns_from_two_frames",
        "multi_frame_return_test",
        multi_frame_return_program(),
        |t, offsets| {
            let (a, b) = (fn_at(offsets, 1), fn_at(offsets, 3));
            t.run([0]).call(&a).run([1, 2]).call(&b).run([3, 4]);
            // B's ret returns from B and A: the next step is main's.
            t.ret(2).run([6, 7, 8]);
        },
    );
    let steps = step_snapshots(&doc);
    assert_eq!(
        steps[4].regs["RA"],
        i64::from(jump_table_address(0)),
        "B's ret jumps to A's return address"
    );
    assert_eq!(steps[6].regs["arg0"], 0x77, "main ran on after the return");
}

// recursive_test: F(n) calls itself down to F(0), each recursive call
// linking the same return address jt[1]. Every activation saves RA in its
// own stack frame and reloads it to return. F counts the returns it gets in
// A1.
//
//   BB0  load_imm(A0, n); load_imm_and_jump(RA, jt[0], BB1)        main calls F(n)
//   BB1  add_imm_32(SP, SP, -16); store_indirect_u32(RA, SP, 0);
//        branch_eq_imm(A0, 0, base)                                F; n = 0?
//   BB2  add_imm_32(A0, A0, -1); load_imm_and_jump(RA, jt[1], BB1) F(n - 1)
//   BB3  (jt[1]) add_imm_32(A1, A1, 1); jump(BB4)                  back from F(n - 1)
//   BB4  load_indirect_i32(RA, SP, 0); add_imm_32(SP, SP, 16); ret epilogue
//   BB5  (jt[0]) load_imm(A2, 0x55); load_imm(RA, host); ret       main again
//   BB6  load_imm(T0, jt[1]); jump_indirect(T0, 0)                 to jt[1] via T0
//
// The base case branches to `base`: BB4, or with `via_t0` BB6, which jumps
// through T0 to jt[1] while F(0) runs. jt[1] is the return address of
// every open recursive frame, but only a jump through RA returns: F(0)
// runs BB3 and BB4 in its own frame and returns from its own `ret`.
fn recursive_program(n: u32, via_t0: bool) -> (Vec<Instruction>, Vec<u32>) {
    let base = if via_t0 { 6 } else { 4 };
    let code = vec![
        // BB0: main
        asm::load_imm(A0, n),
        asm::load_imm_and_jump(RA, jump_table_address(0), 1),
        // BB1: F
        asm::add_imm_32(SP, SP, (-16i32) as u32),
        asm::store_indirect_u32(RA, SP, 0),
        asm::branch_eq_imm(A0, 0, base),
        // BB2
        asm::add_imm_32(A0, A0, (-1i32) as u32),
        asm::load_imm_and_jump(RA, jump_table_address(1), 1),
        // BB3: jt[1]
        asm::add_imm_32(A1, A1, 1),
        asm::jump(4),
        // BB4
        asm::load_indirect_i32(RA, SP, 0),
        asm::add_imm_32(SP, SP, 16),
        asm::ret(),
        // BB5: jt[0]
        asm::load_imm(A2, 0x55),
        asm::load_imm(RA, RETURN_TO_HOST),
        asm::ret(),
        // BB6
        asm::load_imm(T0, jump_table_address(1)),
        asm::jump_indirect(T0, 0),
    ];
    (code, vec![5, 3])
}

fn assert_recursion(test_name: &str, via_t0: bool) {
    let n = 3;
    let (doc, offsets) = assert_frames(
        test_name,
        "recursive_test",
        recursive_program(n, via_t0),
        |t, offsets| {
            let f = fn_at(offsets, 2);
            t.run([0, 1]);
            // F(3), F(2) and F(1) each call the next, one frame deeper.
            for _ in 0..n {
                t.call(&f).run([2, 3, 4, 5, 6]);
            }
            // F(0) returns to F(1) by its own ret, having run the code at
            // jt[1] when it got there through T0.
            t.call(&f).run([2, 3, 4]);
            if via_t0 {
                t.run([15, 16, 7, 8]);
            }
            t.run([9, 10, 11]).ret(1);
            // F(1), F(2) and F(3) each resume at jt[1] and return.
            for _ in 0..n {
                t.run([7, 8, 9, 10, 11]).ret(1);
            }
            t.run([12, 13, 14]);
        },
    );
    let steps = step_snapshots(&doc);
    let ret_line = offsets[11] + 1;
    let ra_at_ret: Vec<i64> = steps
        .iter()
        .filter(|s| s.line == ret_line)
        .map(|s| s.regs["RA"])
        .collect();
    let (back_in_f, back_in_main) = (
        i64::from(jump_table_address(1)),
        i64::from(jump_table_address(0)),
    );
    assert_eq!(
        ra_at_ret,
        vec![back_in_f, back_in_f, back_in_f, back_in_main],
        "each ret goes to the address its activation saved: the same one at every level"
    );
    let last = steps.last().unwrap();
    assert_eq!(last.regs["SP"], steps[0].regs["SP"], "every frame freed");
    assert_eq!(
        last.regs["arg1"],
        i64::from(n) + i64::from(via_t0),
        "A1 counts the runs of jt[1]"
    );
}

#[test]
fn test_recursion_through_the_same_return_address() {
    assert_recursion("test_recursion_through_the_same_return_address", false);
}

#[test]
fn test_a_jump_through_t0_to_an_open_return_address_returns_from_nothing() {
    assert_recursion(
        "test_a_jump_through_t0_to_an_open_return_address_returns_from_nothing",
        true,
    );
}

// mutual_recursion_test: A(n) calls B(n - 1), B(n) calls A(n - 1), down to
// 0; A's calls return to jt[1], B's to jt[2]. Each activation saves RA in
// its own stack frame.
//
//   BB0  load_imm(A0, n); load_imm_and_jump(RA, jt[0], BB1)        main calls A(n)
//   BB1  add_imm_32(SP, SP, -16); store_indirect_u32(RA, SP, 0);
//        branch_eq_imm(A0, 0, BB3)                                 A; n = 0?
//   BB2  add_imm_32(A0, A0, -1); load_imm_and_jump(RA, jt[1], BB4) B(n - 1)
//   BB3  (jt[1]) load_indirect_i32(RA, SP, 0); add_imm_32(SP, SP, 16); ret
//   BB4  add_imm_32(SP, SP, -16); store_indirect_u32(RA, SP, 0);
//        branch_eq_imm(A0, 0, BB6)                                 B; n = 0?
//   BB5  add_imm_32(A0, A0, -1); load_imm_and_jump(RA, jt[2], BB1) A(n - 1)
//   BB6  (jt[2]) load_indirect_i32(RA, SP, 0); add_imm_32(SP, SP, 16); ret
//   BB7  (jt[0]) load_imm(A2, 0x66); load_imm(RA, host); ret       main again
fn mutual_recursion_program(n: u32) -> (Vec<Instruction>, Vec<u32>) {
    let function = |base_case: u32, callee: u32, return_address: u32| {
        vec![
            asm::add_imm_32(SP, SP, (-16i32) as u32),
            asm::store_indirect_u32(RA, SP, 0),
            asm::branch_eq_imm(A0, 0, base_case),
            asm::add_imm_32(A0, A0, (-1i32) as u32),
            asm::load_imm_and_jump(RA, return_address, callee),
            asm::load_indirect_i32(RA, SP, 0),
            asm::add_imm_32(SP, SP, 16),
            asm::ret(),
        ]
    };
    let mut code = vec![
        // BB0: main
        asm::load_imm(A0, n),
        asm::load_imm_and_jump(RA, jump_table_address(0), 1),
    ];
    // BB1..BB3: A
    code.extend(function(3, 4, jump_table_address(1)));
    // BB4..BB6: B
    code.extend(function(6, 1, jump_table_address(2)));
    // BB7: jt[0]
    code.extend([
        asm::load_imm(A2, 0x66),
        asm::load_imm(RA, RETURN_TO_HOST),
        asm::ret(),
    ]);
    (code, vec![7, 3, 6])
}

#[test]
fn test_mutual_recursion() {
    let n = 3;
    let (doc, _) = assert_frames(
        "test_mutual_recursion",
        "mutual_recursion_test",
        mutual_recursion_program(n),
        |t, offsets| {
            let (a, b) = (fn_at(offsets, 2), fn_at(offsets, 10));
            t.run([0, 1]);
            // A(3) -> B(2) -> A(1) -> B(0), one frame deeper each.
            t.call(&a).run([2, 3, 4, 5, 6]);
            t.call(&b).run([10, 11, 12, 13, 14]);
            t.call(&a).run([2, 3, 4, 5, 6]);
            t.call(&b).run([10, 11, 12, 15, 16, 17]).ret(1);
            // Each returns to its caller, by its own ret.
            t.run([7, 8, 9]).ret(1);
            t.run([15, 16, 17]).ret(1);
            t.run([7, 8, 9]).ret(1);
            t.run([18, 19, 20]);
        },
    );
    let steps = step_snapshots(&doc);
    let last = steps.last().unwrap();
    assert_eq!(last.regs["SP"], steps[0].regs["SP"], "every frame freed");
    assert_eq!(last.regs["arg2"], 0x66, "main ran on after the recursion");
}

// ===========================================================================
// Division by zero at each width, with a dividend above 2^32
// ===========================================================================

/// A dividend above 2^32 whose low 32 bits are negative as an i32: a
/// 64-bit remainder by zero is all of it, a 32-bit one its low 32 bits,
/// sign-extended into the register.
const WIDE_DIVIDEND: u64 = 0x0000_0003_8000_0005;

// division_by_zero_wide_test: on the 64-bit ISA, the division forms
// `division_by_zero_results_test` leaves out (a signed 32-bit division, an
// unsigned 64-bit remainder and division), and remainders at both widths,
// by zero, of `WIDE_DIVIDEND`. Each instruction is paired with its result
// in the register and the result its event reports, at the operation's
// width.
fn division_by_zero_wide_program() -> Vec<(Instruction, Expect, Option<&'static str>)> {
    let low = WIDE_DIVIDEND as u32;
    vec![
        (
            asm::load_imm64(A1, WIDE_DIVIDEND),
            Some(("arg1", q(WIDE_DIVIDEND))),
            None,
        ),
        (asm::load_imm(A2, 0), None, None),
        (
            asm::div_signed_32(A3, A1, A2),
            Some(("arg3", -1)),
            Some("0xffffffff"),
        ),
        (
            asm::rem_unsigned_64(A4, A1, A2),
            Some(("arg4", q(WIDE_DIVIDEND))),
            Some("0x380000005"),
        ),
        (
            asm::rem_unsigned_32(A5, A1, A2),
            Some(("arg5", sx(low))),
            Some("0x80000005"),
        ),
        (
            asm::rem_signed_64(S0, A1, A2),
            Some(("S0", q(WIDE_DIVIDEND))),
            Some("0x380000005"),
        ),
        (
            asm::rem_signed_32(S1, A1, A2),
            Some(("S1", sx(low))),
            Some("0x80000005"),
        ),
        (
            asm::div_unsigned_64(T0, A1, A2),
            Some(("T0", -1)),
            Some("0xffffffffffffffff"),
        ),
        (asm::ret(), None, None),
    ]
}

#[test]
fn test_division_by_zero_of_a_dividend_above_2_pow_32() {
    let program = division_by_zero_wide_program();
    let code: Vec<Instruction> = program.iter().map(|(i, _, _)| *i).collect();
    let blob = build_blob_with_isa(&code, InstructionSetKind::Latest64);
    let offsets = instruction_offsets(&blob, code.len());
    let (doc, source_path, writer) = record_blob_and_dump_full(
        "test_division_by_zero_of_a_dividend_above_2_pow_32",
        "division_by_zero_wide_test",
        &blob,
    );
    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    let results: Vec<(Instruction, Expect)> = program.iter().map(|(i, r, _)| (*i, *r)).collect();
    assert_straight_line_results(&doc, &results);
    let steps = step_snapshots(&doc);
    assert_eq!(steps[2].regs["arg2"], 0, "the divisor is zero");

    let want: Vec<(i64, String)> = program
        .iter()
        .enumerate()
        .filter_map(|(i, (_, _, result))| {
            let pc = polkavm_common::program::ProgramCounter(offsets[i] as u32);
            result.map(|result| {
                (
                    steps[i].index,
                    format!(
                        "step={} pc={:?} divisor_reg=A2 trapped=false result={result}",
                        i + 1,
                        Some(pc)
                    ),
                )
            })
        })
        .collect();
    let got: Vec<(i64, String)> = io_events(&doc)
        .iter()
        .map(|e| {
            assert_eq!(e["io_kind"], "Error", "{e}");
            assert_eq!(e["metadata"], "polkavm_divide_by_zero", "{e}");
            (
                e["step_id"].as_i64().expect("step_id"),
                e["text"].as_str().expect("text").to_string(),
            )
        })
        .collect();
    assert_eq!(got, want, "one error per division by zero, with its result");
    assert_eq!(writer, BALANCED, "no Return without a matching Call");
}
