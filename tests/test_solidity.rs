//! Behaviour tests for the Solidity-via-Revive support in `src/solidity.rs`,
//! through the crate's public API only.
//!
//! * Blob detection: a blob is Solidity when it exports `call` and/or
//!   `deploy` but not `main`, or when its debug line programs name a `.sol`
//!   file. A blob of the second kind that exports `main` and no `call` or
//!   `deploy` is recorded from `main`; one that exports none of the three is
//!   refused with an error that names each.
//! * `parse_resolc_debug_info`: the constructor (`deploy`) and runtime
//!   (`call`) regions run from their export to the next export, or to the end
//!   of the address space for the last one, and every instruction the debug
//!   line program maps to a non-zero line resolves to its `.sol` file and
//!   line.
//! * The pallet-revive to EVM host-function names shown for Solidity blobs.
//!
//! The debug line programs are written into the blob's debug sections the
//! way `tests/test_path_tables_before_first_mention.rs` does, since
//! `ProgramBlobBuilder` has no higher-level entry point for them.

use std::path::{Path, PathBuf};

use codetracer_trace_reader::ctfs_reader::read_trace_from_ctfs;
use codetracer_trace_types::TraceLowLevelEvent;
use polkavm::ProgramBlob;
use polkavm_common::program::{
    Instruction, InstructionSetKind, LineProgramOp, ProgramCounter, Reg::*,
    SECTION_OPT_DEBUG_LINE_PROGRAM_RANGES, SECTION_OPT_DEBUG_LINE_PROGRAMS,
    SECTION_OPT_DEBUG_STRINGS, VERSION_DEBUG_LINE_PROGRAM_V1, asm,
};
use polkavm_common::utils::ArcBytes;
use polkavm_common::varint::{MAX_VARINT_LENGTH, write_varint};
use polkavm_common::writer::ProgramBlobBuilder;

use codetracer_polkavm_recorder::recorder;
use codetracer_polkavm_recorder::solidity::{
    detect_solidity_blob, parse_resolc_debug_info, solidity_ecalli_display_name,
    solidity_host_function_alias,
};

// ---------------------------------------------------------------------------
// Blob construction
// ---------------------------------------------------------------------------

/// Three basic blocks of two instructions each: 0..2, 2..4 and 4..6.
fn code() -> Vec<Instruction> {
    vec![
        asm::load_imm(A0, 1),
        asm::ret(),
        asm::load_imm(A0, 2),
        asm::ret(),
        asm::load_imm(A0, 3),
        asm::ret(),
    ]
}

fn builder(exports: &[(u32, &str)]) -> ProgramBlobBuilder {
    let mut builder = ProgramBlobBuilder::new(InstructionSetKind::Latest32);
    builder.set_stack_size(4096);
    for &(basic_block, name) in exports {
        builder.add_export_by_basic_block(basic_block, name.as_bytes());
    }
    builder.set_code(&code(), &[]);
    builder
}

fn parse(bytes: Vec<u8>) -> ProgramBlob {
    ProgramBlob::parse(ArcBytes::from(bytes)).expect("parse blob")
}

/// A blob with the given `(basic block, name)` exports and no debug info.
fn blob(exports: &[(u32, &str)]) -> ProgramBlob {
    parse(builder(exports).into_vec().expect("build blob"))
}

/// The offset of every instruction of [`code`], plus the end of the code.
fn instruction_offsets() -> Vec<u32> {
    let parsed = blob(&[(0, "main")]);
    let mut offsets: Vec<u32> = parsed.instructions().map(|i| i.offset.0).collect();
    offsets.push(parsed.instructions().last().unwrap().next_offset.0);
    offsets
}

fn push_varint(out: &mut Vec<u8>, value: u32) {
    let mut buf = [0u8; MAX_VARINT_LENGTH];
    let n = write_varint(value, &mut buf);
    out.extend_from_slice(&buf[..n]);
}

fn append_debug_string(buf: &mut Vec<u8>, s: &str) -> u32 {
    let offset = buf.len() as u32;
    push_varint(buf, s.len() as u32);
    buf.extend_from_slice(s.as_bytes());
    offset
}

/// A blob with the given exports whose debug line program maps instruction
/// `i` to `source_path` at `lines[i]`, inside function `function`. The
/// instructions past `lines.len()` stay unmapped.
fn blob_with_lines(
    exports: &[(u32, &str)],
    function: &str,
    source_path: &str,
    lines: &[u32],
) -> ProgramBlob {
    parse(blob_bytes_with_lines(exports, function, source_path, lines))
}

/// The bytes of [`blob_with_lines`], as the recorder reads them from a file.
fn blob_bytes_with_lines(
    exports: &[(u32, &str)],
    function: &str,
    source_path: &str,
    lines: &[u32],
) -> Vec<u8> {
    let offsets = instruction_offsets();

    let mut strings: Vec<u8> = Vec::new();
    let ns_off = append_debug_string(&mut strings, "");
    let fn_off = append_debug_string(&mut strings, function);
    let path_off = append_debug_string(&mut strings, source_path);

    let mut prog: Vec<u8> = vec![VERSION_DEBUG_LINE_PROGRAM_V1];
    let info_offset: u32 = 1;
    prog.push(LineProgramOp::SetStackDepth as u8);
    push_varint(&mut prog, 1);
    prog.push(LineProgramOp::SetMutationDepth as u8);
    push_varint(&mut prog, 0);
    prog.push(LineProgramOp::SetKindLine as u8);
    prog.push(LineProgramOp::SetNamespace as u8);
    push_varint(&mut prog, ns_off);
    prog.push(LineProgramOp::SetFunctionName as u8);
    push_varint(&mut prog, fn_off);
    prog.push(LineProgramOp::SetPath as u8);
    push_varint(&mut prog, path_off);
    for (idx, &line) in lines.iter().enumerate() {
        prog.push(LineProgramOp::SetLine as u8);
        push_varint(&mut prog, line);
        prog.push(LineProgramOp::FinishMultipleInstructions as u8);
        push_varint(&mut prog, offsets[idx + 1] - offsets[idx]);
    }
    prog.push(LineProgramOp::FinishProgram as u8);

    let mut ranges: Vec<u8> = Vec::new();
    ranges.extend_from_slice(&0u32.to_le_bytes());
    ranges.extend_from_slice(&offsets[lines.len()].to_le_bytes());
    ranges.extend_from_slice(&info_offset.to_le_bytes());

    let mut builder = builder(exports);
    builder.add_custom_section(SECTION_OPT_DEBUG_STRINGS, strings);
    builder.add_custom_section(SECTION_OPT_DEBUG_LINE_PROGRAMS, prog);
    builder.add_custom_section(SECTION_OPT_DEBUG_LINE_PROGRAM_RANGES, ranges);
    builder.into_vec().expect("build blob with debug info")
}

/// The program counter of each export, by name.
fn export_pc(blob: &ProgramBlob, name: &str) -> u32 {
    blob.exports()
        .find(|e| e.symbol().as_bytes() == name.as_bytes())
        .map(|e| e.program_counter().0)
        .unwrap_or_else(|| panic!("no export {name}"))
}

// ---------------------------------------------------------------------------
// Blob detection
// ---------------------------------------------------------------------------

#[test]
fn revive_exports_without_main_mark_a_solidity_blob() {
    assert!(detect_solidity_blob(&blob(&[(0, "call")])));
    assert!(detect_solidity_blob(&blob(&[(0, "deploy")])));
    assert!(detect_solidity_blob(&blob(&[(0, "deploy"), (1, "call")])));
    assert!(detect_solidity_blob(&blob(&[(0, "deploy"), (1, "helper")])));
}

#[test]
fn blobs_without_revive_exports_or_sol_paths_are_not_solidity() {
    assert!(!detect_solidity_blob(&blob(&[(0, "main")])));
    assert!(!detect_solidity_blob(&blob(&[(0, "helper")])));
    assert!(!detect_solidity_blob(&blob(&[(0, "deploy"), (1, "main")])));
    assert!(!detect_solidity_blob(&blob(&[
        (0, "deploy"),
        (1, "call"),
        (2, "main")
    ])));
    let rust = blob_with_lines(&[(0, "main")], "compute", "/src/lib.rs", &[3, 4]);
    assert!(!detect_solidity_blob(&rust));
    assert!(parse_resolc_debug_info(&rust).is_none());
}

#[test]
fn a_sol_path_in_the_debug_info_marks_a_solidity_blob() {
    // Exports alone say Rust (`main`); the line program says Solidity.
    let sol = blob_with_lines(&[(0, "main")], "transfer", "/contracts/Token.sol", &[7]);
    assert!(detect_solidity_blob(&sol));
    assert!(parse_resolc_debug_info(&sol).is_some());
}

#[test]
fn a_blob_with_main_and_a_sol_path_is_recorded_from_main() {
    // The blob above, with no `call` or `deploy` export to start from: it is
    // recorded from `main`. `main` is the second basic block, whose two
    // instructions are lines 7 and 8 of the `.sol` file.
    let lines = [3, 4, 7, 8, 11, 12];
    let bytes = blob_bytes_with_lines(&[(1, "main")], "transfer", "/contracts/Token.sol", &lines);

    let tmp = tempfile::tempdir().expect("temp dir");
    let blob_path = tmp.path().join("Token.polkavm");
    std::fs::write(&blob_path, &bytes).expect("write the blob");
    let out_dir = tmp.path().join("trace");
    recorder::record(&blob_path, &out_dir).expect("record a blob that exports `main`");

    let ct = std::fs::read_dir(&out_dir)
        .expect("read the output directory")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "ct"))
        .expect("a .ct bundle");
    let events = read_trace_from_ctfs(&ct).expect("decode the recorded trace");

    let mut paths: Vec<PathBuf> = Vec::new();
    let mut functions: Vec<String> = Vec::new();
    let mut calls: Vec<String> = Vec::new();
    let mut sol_lines: Vec<i64> = Vec::new();
    for event in events {
        match event {
            TraceLowLevelEvent::Path(p) => paths.push(p),
            TraceLowLevelEvent::Function(f) => functions.push(f.name),
            TraceLowLevelEvent::Call(c) => calls.push(functions[c.function_id.0].clone()),
            TraceLowLevelEvent::Step(s)
                if paths[s.path_id.0] == Path::new("/contracts/Token.sol") =>
            {
                sol_lines.push(s.line.0)
            }
            _ => {}
        }
    }
    assert!(calls.iter().any(|name| name == "main"), "calls: {calls:?}");
    assert_eq!(sol_lines, [7, 8], "the steps in /contracts/Token.sol");
}

#[test]
fn a_solidity_blob_with_no_entry_point_names_every_one_it_accepts() {
    // A `.sol` path makes the blob Solidity, but it exports none of `call`,
    // `deploy` and `main`: there is nothing to record from, and the error
    // names each entry point the recorder would have run.
    let bytes = blob_bytes_with_lines(&[(0, "helper")], "transfer", "/contracts/Token.sol", &[7]);
    let tmp = tempfile::tempdir().expect("temp dir");
    let blob_path = tmp.path().join("Token.polkavm");
    std::fs::write(&blob_path, &bytes).expect("write the blob");

    let error = recorder::record(&blob_path, &tmp.path().join("trace"))
        .expect_err("a blob with no entry point is not recorded");
    let error = format!("{error:#}");
    for entry_point in ["'call'", "'deploy'", "'main'"] {
        assert!(
            error.contains(entry_point),
            "{entry_point} is not named in: {error}"
        );
    }
}

// ---------------------------------------------------------------------------
// Constructor and runtime regions
// ---------------------------------------------------------------------------

#[test]
fn deploy_and_call_regions_run_from_their_export_to_the_next() {
    // Exports registered out of address order: the regions follow the
    // addresses, not the registration order.
    let blob = blob(&[(2, "helper"), (1, "call"), (0, "deploy")]);
    let (deploy, call, helper) = (
        export_pc(&blob, "deploy"),
        export_pc(&blob, "call"),
        export_pc(&blob, "helper"),
    );
    assert!(deploy < call && call < helper);

    let map = parse_resolc_debug_info(&blob).expect("a Solidity blob");
    assert_eq!(map.deploy_range, Some((deploy, call)));
    assert_eq!(map.call_range, Some((call, helper)));

    assert!(map.is_constructor(ProgramCounter(deploy)));
    assert!(!map.is_constructor(ProgramCounter(call)));
    assert!(map.is_runtime(ProgramCounter(call)));
    assert!(!map.is_runtime(ProgramCounter(helper)));
}

#[test]
fn the_last_region_runs_to_the_end_of_the_address_space() {
    let blob = blob(&[(1, "call"), (0, "deploy")]);
    let (deploy, call) = (export_pc(&blob, "deploy"), export_pc(&blob, "call"));

    let map = parse_resolc_debug_info(&blob).expect("a Solidity blob");
    assert_eq!(map.deploy_range, Some((deploy, call)));
    assert_eq!(map.call_range, Some((call, u32::MAX)));
    assert!(map.is_runtime(ProgramCounter(u32::MAX - 1)));
    assert!(!map.is_constructor(ProgramCounter(call)));
}

#[test]
fn a_blob_with_only_one_entry_point_has_only_that_region() {
    let call_only = parse_resolc_debug_info(&blob(&[(0, "call")])).expect("Solidity");
    assert_eq!(call_only.deploy_range, None);
    assert!(call_only.call_range.is_some());
    assert!(!call_only.is_constructor(ProgramCounter(0)));

    let deploy_only = parse_resolc_debug_info(&blob(&[(0, "deploy")])).expect("Solidity");
    assert_eq!(deploy_only.call_range, None);
    assert!(deploy_only.deploy_range.is_some());
    assert!(!deploy_only.is_runtime(ProgramCounter(0)));
}

// ---------------------------------------------------------------------------
// Source locations
// ---------------------------------------------------------------------------

#[test]
fn every_mapped_instruction_resolves_to_its_sol_line() {
    let lines = [10, 11, 12, 20];
    let blob = blob_with_lines(
        &[(0, "deploy"), (1, "call")],
        "flip",
        "/contracts/Flipper.sol",
        &lines,
    );
    let offsets = instruction_offsets();

    let map = parse_resolc_debug_info(&blob).expect("a Solidity blob");
    assert_eq!(map.location_count(), lines.len());
    for (idx, &line) in lines.iter().enumerate() {
        assert_eq!(
            map.resolve(ProgramCounter(offsets[idx])),
            Some((Path::new("/contracts/Flipper.sol"), line)),
            "instruction {idx} at pc {}",
            offsets[idx]
        );
    }
    // Unmapped instructions resolve to nothing.
    for &pc in &offsets[lines.len()..offsets.len() - 1] {
        assert_eq!(map.resolve(ProgramCounter(pc)), None, "pc {pc}");
    }
}

#[test]
fn instructions_on_line_zero_are_not_mapped() {
    let blob = blob_with_lines(&[(0, "call")], "f", "/c/A.sol", &[0, 5, 0]);
    let offsets = instruction_offsets();

    let map = parse_resolc_debug_info(&blob).expect("a Solidity blob");
    assert_eq!(map.location_count(), 1);
    assert_eq!(map.resolve(ProgramCounter(offsets[0])), None);
    assert_eq!(
        map.resolve(ProgramCounter(offsets[1])),
        Some((Path::new("/c/A.sol"), 5))
    );
    assert_eq!(map.resolve(ProgramCounter(offsets[2])), None);
}

// ---------------------------------------------------------------------------
// Host function names
// ---------------------------------------------------------------------------

/// Every pallet-revive host function with an EVM counterpart, and that
/// counterpart (the table in the module's documentation).
const ALIASES: &[(&str, &str)] = &[
    ("seal_get_storage", "SLOAD"),
    ("seal_set_storage", "SSTORE"),
    ("seal_clear_storage", "SSTORE(0)"),
    ("seal_contains_storage", "SLOAD?"),
    ("seal_deposit_event", "LOG"),
    ("seal_call", "CALL"),
    ("seal_delegate_call", "DELEGATECALL"),
    ("seal_instantiate", "CREATE"),
    ("seal_terminate", "SELFDESTRUCT"),
    ("seal_transfer", "TRANSFER"),
    ("seal_balance", "BALANCE"),
    ("seal_address", "ADDRESS"),
    ("seal_caller", "CALLER"),
    ("seal_value_transferred", "CALLVALUE"),
    ("seal_gas_left", "GAS"),
    ("seal_block_number", "NUMBER"),
    ("seal_now", "TIMESTAMP"),
    ("seal_minimum_balance", "MINIMUM_BALANCE"),
    ("seal_input", "CALLDATALOAD"),
    ("seal_return", "RETURN"),
    ("seal_hash_sha2_256", "SHA256"),
    ("seal_hash_keccak_256", "KECCAK256"),
    ("seal_hash_blake2_256", "BLAKE2"),
    ("seal_hash_blake2_128", "BLAKE2_128"),
    ("seal_code_hash", "EXTCODEHASH"),
    ("seal_own_code_hash", "CODEHASH"),
    ("seal_caller_is_origin", "ORIGIN_CHECK"),
    ("seal_debug_message", "DEBUG"),
];

#[test]
fn every_host_function_with_an_evm_counterpart_is_aliased() {
    for &(seal, evm) in ALIASES {
        assert_eq!(solidity_host_function_alias(seal), Some(evm), "{seal}");
        assert_eq!(
            solidity_ecalli_display_name(seal),
            format!("{evm} ({seal})"),
            "{seal}"
        );
    }
}

#[test]
fn host_functions_without_an_evm_counterpart_keep_their_name() {
    for seal in [
        "seal_weight_to_fee",
        "seal_caller_is_root",
        "ecalli_99",
        "SLOAD",
        "",
    ] {
        assert_eq!(solidity_host_function_alias(seal), None, "{seal:?}");
        assert_eq!(solidity_ecalli_display_name(seal), seal);
    }
}
