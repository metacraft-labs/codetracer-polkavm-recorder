//! A Rust guest recorded from its ELF steps through its source.
//!
//! `test-programs/rust-guest` builds `test-programs/rust/flow_test.rs` for
//! the PolkaVM target with `core` built from source. The recorder takes the
//! `.elf`, links it into a blob with its debug info kept, and records it.
//! Every step of `compute()` must land on `flow_test.rs`, at its own line, in
//! the order the compiled code runs it: `b` (17) before `a` (16), as the
//! compiler schedules the two stores, then `sum_val` (18), `doubled` (19) and
//! `final_result` (20).
//!
//! The linker is polkavm-linker 0.32 patched in `vendor/polkavm-linker`.
//! Unpatched, it filed every line-table row of a function at the function's
//! first instruction, so no instruction of the blob had a file or a line and
//! the recording stepped through blob offsets.
//!
//! Prerequisite: a Rust toolchain that can build `core` from source
//! (`-Zbuild-std`): `rust-src` in the sysroot, or `__CARGO_TESTS_ONLY_SRC_ROOT`
//! naming a Rust `library/` directory (the dev shell sets it). Without one the
//! test FAILS naming the prerequisite.

use std::path::{Path, PathBuf};
use std::process::Command;

use codetracer_trace_types::{EventLogKind, TraceLowLevelEvent};

fn guest_dir() -> PathBuf {
    guest_crate("rust-guest")
}

fn guest_crate(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("test-programs")
        .join(name)
}

/// Whether this cargo accepts a `.json` target spec only behind
/// `-Zjson-target-spec`. Newer cargo refuses the guest's JSON target without
/// the flag; older cargo has no such flag and rejects it as unknown, so the
/// flag is passed exactly when `cargo -Z help` lists it.
fn cargo_gates_json_target_specs() -> bool {
    let help = Command::new("cargo")
        .args(["-Z", "help"])
        .env("RUSTC_BOOTSTRAP", "1")
        .output()
        .expect("run cargo -Z help");
    assert!(
        help.status.success(),
        "cargo -Z help failed:\n{}",
        String::from_utf8_lossy(&help.stderr)
    );
    String::from_utf8_lossy(&help.stdout).contains("json-target-spec")
}

fn build_guest(target_dir: &Path) -> PathBuf {
    build_guest_crate("rust-guest", "flow_test", target_dir)
}

/// Build the guest crate `test-programs/<crate_name>` for PolkaVM with the
/// shared target spec and return the path of its `<elf_name>.elf`.
fn build_guest_crate(crate_name: &str, elf_name: &str, target_dir: &Path) -> PathBuf {
    let sysroot = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .expect("run rustc");
    let sysroot = PathBuf::from(String::from_utf8_lossy(&sysroot.stdout).trim());
    let has_src = sysroot.join("lib/rustlib/src/rust/library/core").is_dir()
        || std::env::var_os("__CARGO_TESTS_ONLY_SRC_ROOT").is_some();
    assert!(
        has_src,
        "missing prerequisite: building the guest needs Rust's library source (-Zbuild-std): \
         rust-src in {} or __CARGO_TESTS_ONLY_SRC_ROOT; run inside `nix develop`",
        sysroot.display()
    );
    let guest = guest_crate(crate_name);
    let mut cargo = Command::new("cargo");
    cargo
        .current_dir(&guest)
        .args(["build", "--release", "-Zbuild-std=core,alloc"]);
    if cargo_gates_json_target_specs() {
        cargo.arg("-Zjson-target-spec");
    }
    let build = cargo
        .arg("--target")
        .arg(guest_dir().join("riscv32emac-unknown-none-polkavm.json"))
        .env("RUSTC_BOOTSTRAP", "1")
        .env("CARGO_TARGET_DIR", target_dir)
        .output()
        .expect("run cargo");
    assert!(
        build.status.success(),
        "building the guest failed:\n{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let elf = target_dir
        .join("riscv32emac-unknown-none-polkavm")
        .join("release")
        .join(format!("{elf_name}.elf"));
    assert!(elf.is_file(), "no guest ELF at {}", elf.display());
    elf
}

#[test]
fn a_rust_guest_recorded_from_its_elf_steps_through_its_source() {
    let scratch = tempfile::tempdir().expect("scratch dir");
    let elf = build_guest(&scratch.path().join("target"));

    let out_dir = scratch.path().join("trace");
    let record = Command::new(env!("CARGO_BIN_EXE_codetracer-polkavm-recorder"))
        .arg("record")
        .arg(&elf)
        .arg("--out-dir")
        .arg(&out_dir)
        .output()
        .expect("run the recorder");
    assert!(
        record.status.success(),
        "recorder failed:\n{}",
        String::from_utf8_lossy(&record.stderr)
    );

    let ct = std::fs::read_dir(&out_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "ct"))
        .expect("a .ct container");
    let events = codetracer_trace_reader::ctfs_reader::read_trace_from_ctfs(&ct).expect("decode");
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut steps: Vec<(PathBuf, i64)> = Vec::new();
    let mut functions: Vec<String> = Vec::new();
    let mut variable_names: Vec<String> = Vec::new();
    for event in events {
        match event {
            TraceLowLevelEvent::Path(p) => paths.push(p),
            TraceLowLevelEvent::Step(s) => steps.push((paths[s.path_id.0].clone(), s.line.0)),
            TraceLowLevelEvent::Function(f) => functions.push(f.name),
            TraceLowLevelEvent::VariableName(name) => variable_names.push(name),
            _ => {}
        }
    }

    let source = guest_dir()
        .join("..")
        .join("rust")
        .join("flow_test.rs")
        .canonicalize()
        .unwrap();
    let source_lines: Vec<i64> = steps
        .iter()
        .filter(|(p, _)| p.canonicalize().ok().as_deref() == Some(source.as_path()))
        .map(|(_, line)| *line)
        .collect();
    assert!(
        !source_lines.is_empty(),
        "no step is in {}; step paths: {:?}",
        source.display(),
        {
            let mut p: Vec<&PathBuf> = steps.iter().map(|(p, _)| p).collect();
            p.dedup();
            p
        }
    );
    let compute: Vec<i64> = source_lines
        .iter()
        .copied()
        .filter(|l| (16..=20).contains(l))
        .collect();
    let mut first_visits = compute.clone();
    first_visits.dedup();
    assert_eq!(
        first_visits,
        vec![17, 16, 18, 19, 20],
        "compute()'s statements, in order, each at its own line; flow_test.rs steps: {source_lines:?}"
    );
    assert!(
        functions.iter().any(|name| name == "compute"),
        "expected DWARF function name `compute` in trace functions: {functions:?}"
    );
    for expected_var in ["a", "b", "sum_val", "doubled"] {
        assert!(
            variable_names.iter().any(|name| name == expected_var),
            "expected DWARF local variable `{expected_var}` in trace variables: {variable_names:?}"
        );
    }
}

/// Record `elf` with the recorder binary and decode the trace.
fn record_elf(elf: &Path, out_dir: &Path) -> Vec<TraceLowLevelEvent> {
    let record = Command::new(env!("CARGO_BIN_EXE_codetracer-polkavm-recorder"))
        .arg("record")
        .arg(elf)
        .arg("--out-dir")
        .arg(out_dir)
        .output()
        .expect("run the recorder");
    assert!(
        record.status.success(),
        "recorder failed:\n{}",
        String::from_utf8_lossy(&record.stderr)
    );
    let ct = std::fs::read_dir(out_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "ct"))
        .expect("a .ct container");
    codetracer_trace_reader::ctfs_reader::read_trace_from_ctfs(&ct).expect("decode")
}

// `calls_test.rs`: main calls `countdown(3)`, which calls itself through a
// function pointer until it reaches zero. Each recursive call is an
// indirect call (`load_imm_and_jump_indirect` in the blob), into a
// function already on the stack.
#[test]
fn a_rust_guest_calling_through_a_function_pointer_records_each_call() {
    let scratch = tempfile::tempdir().expect("scratch dir");
    let elf = build_guest_crate(
        "rust-guest-calls",
        "calls_test",
        &scratch.path().join("target"),
    );
    let events = record_elf(&elf, &scratch.path().join("trace"));

    let mut functions: Vec<String> = Vec::new();
    // The calltrace as (depth, function) per Call, depth counted from the
    // trace's own Call / Return nesting.
    let mut calls: Vec<(usize, String)> = Vec::new();
    let mut depth = 0usize;
    let mut returns = 0usize;
    for event in events {
        match event {
            TraceLowLevelEvent::Function(f) => functions.push(f.name),
            TraceLowLevelEvent::Call(c) => {
                calls.push((depth, functions[c.function_id.0].clone()));
                depth += 1;
            }
            TraceLowLevelEvent::Return(_) => {
                depth = depth.checked_sub(1).expect("no Return without a Call");
                returns += 1;
            }
            _ => {}
        }
    }
    let countdowns: Vec<usize> = calls
        .iter()
        .filter(|(_, name)| name == "countdown")
        .map(|(depth, _)| *depth)
        .collect();
    assert_eq!(
        countdowns.len(),
        4,
        "countdown(3) and its three calls through the pointer; calls: {calls:?}"
    );
    assert!(
        countdowns.windows(2).all(|w| w[1] == w[0] + 1),
        "each call through the pointer is nested in the one before; calls: {calls:?}"
    );
    assert_eq!(returns, calls.len(), "every call returns; calls: {calls:?}");
}

/// The line of `source` (1-based) that contains `needle`, which must occur
/// on exactly one line.
fn line_of(source: &Path, needle: &str) -> i64 {
    let text = std::fs::read_to_string(source).expect("read the guest source");
    let lines: Vec<usize> = text
        .lines()
        .enumerate()
        .filter(|(_, line)| line.contains(needle))
        .map(|(i, _)| i + 1)
        .collect();
    assert_eq!(
        lines.len(),
        1,
        "{needle:?} on one line of {}",
        source.display()
    );
    lines[0] as i64
}

/// The value of `key=` in an event payload of space-separated `key=value`
/// fields.
fn field<'a>(content: &'a str, key: &str) -> &'a str {
    content
        .split(' ')
        .find_map(|f| f.strip_prefix(key)?.strip_prefix('='))
        .unwrap_or_else(|| panic!("no {key}= in {content:?}"))
}

// `faults_test.rs`: main divides 7 by zero (`divu`, which RISC-V defines:
// the quotient is all ones), loads a word one byte into a static (PolkaVM
// does not enforce alignment) and then loads from 0x10, where nothing is
// mapped, so the load traps and execution ends. The ELF loop raises the
// error events the bytecode loop raises for each, at the step of the
// instruction: the division by zero, the misaligned load and the fault.
#[test]
fn a_rust_guest_that_faults_raises_each_error_event_at_its_step() {
    let scratch = tempfile::tempdir().expect("scratch dir");
    let elf = build_guest_crate(
        "rust-guest-faults",
        "faults_test",
        &scratch.path().join("target"),
    );
    let events = record_elf(&elf, &scratch.path().join("trace"));

    // Each Error event, with the (path, line) of the step it was raised
    // at: the last step before it.
    #[derive(Debug)]
    struct Raised {
        tag: String,
        content: String,
        at: Option<(PathBuf, i64)>,
    }
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut last_step: Option<(PathBuf, i64)> = None;
    let mut errors: Vec<Raised> = Vec::new();
    for event in events {
        match event {
            TraceLowLevelEvent::Path(p) => paths.push(p),
            TraceLowLevelEvent::Step(s) => {
                last_step = Some((
                    paths[s.path_id.0].canonicalize().unwrap_or_default(),
                    s.line.0,
                ))
            }
            TraceLowLevelEvent::Event(e) if e.kind == EventLogKind::Error => errors.push(Raised {
                tag: e.metadata,
                content: e.content,
                at: last_step.clone(),
            }),
            _ => {}
        }
    }

    let source = guest_crate("rust")
        .join("faults_test.rs")
        .canonicalize()
        .unwrap();
    let divide_line = line_of(&source, "divu {0}");
    let load_line = line_of(&source, "lw {0}");
    let tags: Vec<&str> = errors.iter().map(|e| e.tag.as_str()).collect();
    assert_eq!(
        tags,
        vec![
            "polkavm_divide_by_zero",
            "polkavm_misaligned_access",
            "polkavm_segfault"
        ],
        "one error per faulty instruction, in order; errors: {errors:?}"
    );

    let (division, at) = (&errors[0].content, &errors[0].at);
    assert!(
        division.starts_with("step=")
            && division.contains(" divisor_reg=")
            && division.ends_with(" trapped=false result=0xffffffff"),
        "the division continued with an all-ones quotient; got {division:?}"
    );
    assert_eq!(
        at,
        &Some((source.clone(), divide_line)),
        "raised at the division's step"
    );

    let (misaligned, at) = (&errors[1].content, &errors[1].at);
    let address = u32::from_str_radix(field(misaligned, "addr").trim_start_matches("0x"), 16)
        .expect("a hex address");
    assert!(
        misaligned.starts_with("step=")
            && field(misaligned, "op") == "load_indirect_i32"
            && address % 4 == 1
            && misaligned.ends_with(" size=4 trapped=false"),
        "a 4-byte load one byte into a word, which continued; got {misaligned:?}"
    );
    assert_eq!(
        at,
        &Some((source.clone(), load_line)),
        "raised at the load's step"
    );

    let (fault, at) = (&errors[2].content, &errors[2].at);
    assert!(
        fault.starts_with("step=")
            && field(fault, "pc").starts_with("Some(")
            && fault.ends_with(" op=load_indirect_i32 address=0x10 access_size=4"),
        "the fault names the load and its address; got {fault:?}"
    );
    assert_eq!(
        at,
        &Some((source.clone(), load_line)),
        "raised at the faulting load's step"
    );
}
