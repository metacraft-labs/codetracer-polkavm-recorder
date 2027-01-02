//! 64-bit programs: the code of polkavm-linker 0.38 is laid out in blocks of
//! 1024 bytes, and a program of an older one is refused.

use std::path::Path;
use std::process::{Command, Output};

use codetracer_trace_types::TraceLowLevelEvent;
use polkavm_common::program::{Instruction, InstructionSetKind, ProgramBlob, Reg, asm};
use polkavm_common::writer::ProgramBlobBuilder;

fn record(blob: &Path, out: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codetracer-polkavm-recorder"))
        .arg("record")
        .arg(blob)
        .arg("--out-dir")
        .arg(out)
        .output()
        .expect("run the recorder")
}

/// `test-programs/rust/arguments_test.rs`, built for 64 bits and linked with
/// polkavm-linker 0.32.0 for its newest instruction set, without debug info.
#[test]
fn a_64_bit_program_in_the_old_layout_is_refused() {
    let blob = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/latest64-0.32.polkavm");
    let out = tempfile::tempdir().unwrap();
    let output = record(&blob, &out.path().join("trace"));
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{errors}");
    assert!(errors.contains("link it again with 0.38"), "{errors}");
}

/// The instructions that fill a block up are no steps.
#[test]
fn the_filling_of_a_code_block_is_no_step() {
    let mut builder = ProgramBlobBuilder::new(InstructionSetKind::Latest64);
    builder.add_export_by_basic_block(0, b"main");
    let mut code = vec![asm::add_imm_64(Reg::A0, Reg::A0, 1000); 900];
    code.push(asm::ret());
    builder.set_code(&code, &[]);
    let bytes = builder.into_vec().unwrap();

    let blob = ProgramBlob::parse(bytes.clone().into()).unwrap();
    let all: Vec<_> = blob.instructions().collect();
    // Without line information a step's line is the instruction's place.
    let lines = |is_filling: bool| -> Vec<i64> {
        all.iter()
            .filter(|i| {
                matches!(i.kind, Instruction::unlikely | Instruction::fallthrough) == is_filling
            })
            .filter(|i| i.kind != Instruction::invalid)
            .map(|i| i64::from(i.offset.0) + 1)
            .collect()
    };
    assert!(lines(true).len() >= 2, "the code fills blocks up: {all:?}");

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("long.polkavm");
    std::fs::write(&file, bytes).unwrap();
    let out = dir.path().join("trace");
    let output = record(&file, &out);
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{errors}");
    let mut steps = Vec::new();
    let trace = codetracer_trace_reader::ctfs_reader::read_trace_from_ctfs(&out.join("long.ct"));
    for event in trace.expect("decode") {
        if let TraceLowLevelEvent::Step(step) = event {
            steps.push(step.line.0);
        }
    }
    // The start of the recording is a step at the first instruction or line.
    steps.dedup();
    let steps: Vec<_> = steps.into_iter().filter(|line| *line > 0).collect();
    for line in lines(true) {
        assert!(!steps.contains(&line), "a step at the filling {line}");
    }
    for line in lines(false) {
        assert!(steps.contains(&line), "no step at {line}");
    }
}
