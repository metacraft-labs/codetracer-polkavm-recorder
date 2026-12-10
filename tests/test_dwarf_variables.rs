//! Behaviour tests for the variable-name resolution in
//! `src/dwarf_variables.rs`, through its public API only.
//!
//! * Function boundaries come from the blob's exports: each export starts a
//!   function that ends where the next export (in address order) starts; the
//!   last one has no end.
//! * Function names prefer the debug line program's function name for the
//!   instruction, then the enclosing export.
//! * Inside a function, and wherever the line program names a function,
//!   the argument registers `A0`..`A5` display as `arg0`..`arg5`; every
//!   other register, and every register outside a function, keeps its name.
//!
//! The debug line programs are written into the blob's debug sections the
//! way `tests/test_path_tables_before_first_mention.rs` does, since
//! `ProgramBlobBuilder` has no higher-level entry point for them.

use polkavm::ProgramBlob;
use polkavm_common::program::{
    Instruction, InstructionSetKind, LineProgramOp, ProgramCounter, Reg::*,
    SECTION_OPT_DEBUG_LINE_PROGRAM_RANGES, SECTION_OPT_DEBUG_LINE_PROGRAMS,
    SECTION_OPT_DEBUG_STRINGS, VERSION_DEBUG_LINE_PROGRAM_V1, asm,
};
use polkavm_common::utils::ArcBytes;
use polkavm_common::varint::{MAX_VARINT_LENGTH, write_varint};
use polkavm_common::writer::ProgramBlobBuilder;

use codetracer_polkavm_recorder::dwarf_variables::DwarfVariableInfo;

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
fn pcs() -> Vec<u32> {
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

/// A blob with the given exports whose debug line program covers the
/// instructions from `first` on, one entry per instruction: instruction
/// `first + i` lies in function `functions[i]`, at line `i + 1` of
/// `/src/lib.rs`. The other instructions stay unmapped.
fn blob_with_functions(exports: &[(u32, &str)], first: usize, functions: &[&str]) -> ProgramBlob {
    let offsets = pcs();

    let mut strings: Vec<u8> = Vec::new();
    let ns_off = append_debug_string(&mut strings, "");
    let path_off = append_debug_string(&mut strings, "/src/lib.rs");

    let mut prog: Vec<u8> = vec![VERSION_DEBUG_LINE_PROGRAM_V1];
    let info_offset: u32 = 1;
    prog.push(LineProgramOp::SetStackDepth as u8);
    push_varint(&mut prog, 1);
    prog.push(LineProgramOp::SetMutationDepth as u8);
    push_varint(&mut prog, 0);
    prog.push(LineProgramOp::SetKindLine as u8);
    prog.push(LineProgramOp::SetNamespace as u8);
    push_varint(&mut prog, ns_off);
    prog.push(LineProgramOp::SetPath as u8);
    push_varint(&mut prog, path_off);
    for (i, function) in functions.iter().enumerate() {
        let fn_off = append_debug_string(&mut strings, function);
        let idx = first + i;
        prog.push(LineProgramOp::SetFunctionName as u8);
        push_varint(&mut prog, fn_off);
        prog.push(LineProgramOp::SetLine as u8);
        push_varint(&mut prog, i as u32 + 1);
        prog.push(LineProgramOp::FinishMultipleInstructions as u8);
        push_varint(&mut prog, offsets[idx + 1] - offsets[idx]);
    }
    prog.push(LineProgramOp::FinishProgram as u8);

    let mut ranges: Vec<u8> = Vec::new();
    ranges.extend_from_slice(&offsets[first].to_le_bytes());
    ranges.extend_from_slice(&offsets[first + functions.len()].to_le_bytes());
    ranges.extend_from_slice(&info_offset.to_le_bytes());

    let mut builder = builder(exports);
    builder.add_custom_section(SECTION_OPT_DEBUG_STRINGS, strings);
    builder.add_custom_section(SECTION_OPT_DEBUG_LINE_PROGRAMS, prog);
    builder.add_custom_section(SECTION_OPT_DEBUG_LINE_PROGRAM_RANGES, ranges);
    parse(builder.into_vec().expect("build blob with debug info"))
}

fn function_name(info: &DwarfVariableInfo, pc: u32) -> Option<&str> {
    info.function_name_at(ProgramCounter(pc))
}

/// `(name, start_pc, end_pc)` of the function containing `pc`.
fn function(info: &DwarfVariableInfo, pc: u32) -> Option<(&str, u32, Option<u32>)> {
    info.function_at(ProgramCounter(pc))
        .map(|f| (f.name.as_str(), f.start_pc, f.end_pc))
}

// ---------------------------------------------------------------------------
// Function boundaries from exports
// ---------------------------------------------------------------------------

#[test]
fn each_export_starts_a_function_that_ends_at_the_next() {
    // Registered out of address order: the functions follow the addresses.
    let info = DwarfVariableInfo::from_blob(&blob(&[(2, "third"), (0, "first"), (1, "second")]));
    let pc = pcs();
    let (b0, b1, b2) = (pc[0], pc[2], pc[4]);

    assert_eq!(info.function_count(), 3);
    assert_eq!(info.frame_function_count(), 0);
    for &p in &pc[0..2] {
        assert_eq!(function(&info, p), Some(("first", b0, Some(b1))), "pc {p}");
    }
    for &p in &pc[2..4] {
        assert_eq!(function(&info, p), Some(("second", b1, Some(b2))), "pc {p}");
    }
    // The last function has no known end: it covers every later address.
    for p in [pc[4], pc[5], pc[6], u32::MAX] {
        assert_eq!(function(&info, p), Some(("third", b2, None)), "pc {p}");
    }
    assert_eq!(function_name(&info, pc[3]), Some("second"));
}

#[test]
fn addresses_before_the_first_export_are_in_no_function() {
    let info = DwarfVariableInfo::from_blob(&blob(&[(1, "entry")]));
    let pc = pcs();

    assert_eq!(info.function_count(), 1);
    assert_eq!(function(&info, pc[0]), None);
    assert_eq!(function(&info, pc[1]), None);
    assert_eq!(function_name(&info, pc[1]), None);
    assert_eq!(function(&info, pc[2]), Some(("entry", pc[2], None)));
    assert_eq!(function_name(&info, pc[2]), Some("entry"));

    // No function, no argument names.
    assert_eq!(
        info.resolve_register_name(ProgramCounter(pc[0]), "A0"),
        None
    );
    assert_eq!(
        info.display_name_for_register(ProgramCounter(pc[0]), "A0"),
        "A0"
    );
    assert_eq!(
        info.display_name_for_register(ProgramCounter(pc[2]), "A0"),
        "arg0"
    );
}

// ---------------------------------------------------------------------------
// Function names from the debug line program
// ---------------------------------------------------------------------------

#[test]
fn the_line_program_names_the_function_of_each_instruction() {
    let names = ["alpha", "beta", "gamma", "delta"];
    let info = DwarfVariableInfo::from_blob(&blob_with_functions(&[(0, "main")], 0, &names));
    let pc = pcs();

    assert_eq!(info.function_count(), 1);
    assert_eq!(info.frame_function_count(), names.len());
    for (i, name) in names.iter().enumerate() {
        assert_eq!(function_name(&info, pc[i]), Some(*name), "instruction {i}");
    }
    // Unmapped instructions fall back to the export.
    assert_eq!(function_name(&info, pc[4]), Some("main"));
    assert_eq!(function_name(&info, pc[5]), Some("main"));
}

#[test]
fn a_line_program_function_gives_argument_names_outside_any_export() {
    // Instruction 0 lies before the only export, but the line program says
    // it is inside `prologue`; instruction 1 has neither.
    let info =
        DwarfVariableInfo::from_blob(&blob_with_functions(&[(1, "entry")], 0, &["prologue"]));
    let pc = pcs();

    assert_eq!(function(&info, pc[0]), None);
    assert_eq!(function_name(&info, pc[0]), Some("prologue"));
    assert_eq!(
        info.display_name_for_register(ProgramCounter(pc[0]), "A1"),
        "arg1"
    );
    assert_eq!(
        info.display_name_for_register(ProgramCounter(pc[1]), "A1"),
        "A1"
    );
}

// ---------------------------------------------------------------------------
// Register names
// ---------------------------------------------------------------------------

#[test]
fn argument_registers_are_named_by_position_inside_a_function() {
    let info = DwarfVariableInfo::from_blob(&blob(&[(0, "main")]));
    let at = ProgramCounter(pcs()[1]);

    for (i, reg) in ["A0", "A1", "A2", "A3", "A4", "A5"].iter().enumerate() {
        let expected = format!("arg{i}");
        assert_eq!(
            info.resolve_register_name(at, reg),
            Some(expected.clone()),
            "{reg}"
        );
        assert_eq!(info.display_name_for_register(at, reg), expected, "{reg}");
    }
    for reg in ["RA", "SP", "T0", "T1", "T2", "S0", "S1", "a0", "A6", ""] {
        assert_eq!(info.resolve_register_name(at, reg), None, "{reg:?}");
        assert_eq!(info.display_name_for_register(at, reg), reg, "{reg:?}");
    }
}

#[test]
fn without_exports_or_debug_info_registers_keep_their_names() {
    let info = DwarfVariableInfo::empty();
    for reg in ["A0", "A5", "SP"] {
        assert_eq!(info.resolve_register_name(ProgramCounter(0), reg), None);
        assert_eq!(info.display_name_for_register(ProgramCounter(0), reg), reg);
    }
}
