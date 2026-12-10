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

use codetracer_trace_types::TraceLowLevelEvent;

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
