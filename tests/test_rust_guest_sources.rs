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
//! The linker is polkavm-linker 0.38 with the additions in
//! `vendor/polkavm-linker`: the lines stand in a table beside the blob.
//!
//! Prerequisite: a Rust toolchain that can build `core` from source
//! (`-Zbuild-std`): `rust-src` in the sysroot, or `__CARGO_TESTS_ONLY_SRC_ROOT`
//! naming a Rust `library/` directory (the dev shell sets it). Without one the
//! test FAILS naming the prerequisite.

use std::path::{Path, PathBuf};
use std::process::Command;

use codetracer_trace_types::{TraceLowLevelEvent, ValueRecord};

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
    let target = guest_dir().join("riscv32emac-unknown-none-polkavm.json");
    build_guest_crate_with(crate_name, elf_name, target_dir, &target, &[])
}

/// [`build_guest_crate`] for the target `target_spec`, with more environment
/// variables for cargo.
fn build_guest_crate_with(
    crate_name: &str,
    elf_name: &str,
    target_dir: &Path,
    target_spec: &Path,
    environment: &[(&str, &str)],
) -> PathBuf {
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
        .arg(target_spec)
        .env("RUSTC_BOOTSTRAP", "1")
        .env("CARGO_TARGET_DIR", target_dir)
        .envs(environment.iter().copied())
        .output()
        .expect("run cargo");
    assert!(
        build.status.success(),
        "building the guest failed:\n{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let elf = target_dir
        .join(target_spec.file_stem().unwrap())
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

/// A value as text. An address is no more than that.
fn plain(value: &ValueRecord) -> String {
    match value {
        ValueRecord::Int { i, .. } => i.to_string(),
        ValueRecord::Bool { b, .. } => b.to_string(),
        ValueRecord::Struct { field_values, .. } => {
            let fields: Vec<String> = field_values.iter().map(plain).collect();
            format!("{{{}}}", fields.join(", "))
        }
        ValueRecord::Sequence { elements, .. } => {
            let elements: Vec<String> = elements.iter().map(plain).collect();
            format!("[{}]", elements.join(", "))
        }
        ValueRecord::Raw { r, .. } if r.starts_with("not available: ") => r.clone(),
        ValueRecord::None { .. } => "nothing".to_string(),
        other => panic!("a value of another kind: {other:?}"),
    }
}

/// Each value is the expected one, or not available for any reason if that is
/// expected.
fn assert_same(values: &[(String, String)], expected: &[(String, String)], case: &str) {
    for (value, expected) in values.iter().zip(expected) {
        let is_same = value == expected
            || expected.1 == "not available: "
                && value.0 == expected.0
                && value.1.starts_with(&expected.1);
        assert!(is_same, "{case}: {value:?} is not {expected:?}");
    }
    assert_eq!(values.len(), expected.len(), "{case}");
}

// `arguments_test.rs`: a parameter that the source names `_`, one that the
// compiler removes when it optimizes, and some of other sizes. An argument is
// shown with its value or as not available, never with another one's. So is
// what a function returns: a pair, an array, an enum with a value or a slice
// is returned in other registers by Rust's own functions than by `extern "C"`
// ones, and the debug info doesn't tell them apart.
#[test]
fn an_argument_is_shown_only_when_it_is_certain() {
    let options = [("0", "off"), ("3", "off"), ("0", "fat"), ("3", "fat")];
    let wide = options
        .iter()
        .map(|(opt_level, lto)| (64, *opt_level, *lto));
    let all = options
        .iter()
        .map(|(opt_level, lto)| (32, *opt_level, *lto));
    for (bits, opt_level, lto) in all.chain(wide) {
        let case = format!("{bits} bits, opt-level {opt_level}, lto {lto}");
        let scratch = tempfile::tempdir().expect("scratch dir");
        let elf = build_guest_crate_with(
            "rust-guest-arguments",
            "arguments_test",
            &scratch.path().join("target"),
            &Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
                "vendor/polkavm-linker/targets/1_91/riscv{bits}emac-unknown-none-polkavm.json"
            )),
            &[
                ("CARGO_PROFILE_RELEASE_OPT_LEVEL", opt_level),
                ("CARGO_PROFILE_RELEASE_LTO", lto),
            ],
        );
        let mut variables = Vec::new();
        let (mut names, mut functions) = (Vec::new(), Vec::new());
        let (mut arguments, mut returned) = (Vec::new(), Vec::new());
        let mut open = Vec::new();
        let (mut line, mut ends) = (0, Vec::new());
        for event in record_elf(&elf, &scratch.path().join("trace")) {
            match event {
                TraceLowLevelEvent::VariableName(name) => names.push(name),
                TraceLowLevelEvent::Function(f) => functions.push(f.name),
                TraceLowLevelEvent::Step(step) => line = step.line.0,
                TraceLowLevelEvent::Value(value) => {
                    variables.push((names[value.variable_id.0].clone(), value.value));
                }
                TraceLowLevelEvent::Return(r) => {
                    let name: String = open.pop().expect("a call");
                    if name == "scaled" || name == "mixed" {
                        ends.push((name.clone(), line));
                    }
                    returned.push((name, plain(&r.return_value)));
                }
                TraceLowLevelEvent::Call(call) => {
                    let function = &functions[call.function_id.0];
                    open.push(function.clone());
                    for argument in call.args {
                        let name = format!("{function}.{}", names[argument.variable_id.0]);
                        arguments.push((name, plain(&argument.value)));
                    }
                }
                _ => {}
            }
        }
        // An address, whatever it is. An optimized program can lack the function.
        let address = |of: &str| {
            let argument = arguments.iter().find(|(name, _)| name == of);
            assert!(argument.is_some() || opt_level != "0", "{case}: no {of}");
            argument.map_or(String::new(), |argument| argument.1.clone())
        };
        let (text, same, raw) = (
            address("text.all"),
            address("same.value"),
            address("raw.value"),
        );
        // With any reason.
        let unavailable = "not available: ";
        let expected = [
            ("scaled._spare", "7"),
            ("scaled.value", "1111"),
            ("scaled.factor", "3"),
            ("scaled._spare", "8"),
            ("scaled.value", "1111"),
            ("scaled.factor", "3"),
            ("second.value", "888"),
            ("mixed.flag", "true"),
            ("mixed.large", "4294967298"),
            ("mixed.small", "55"),
            ("mixed.last", "9"),
            ("unread.value", "41"),
            ("pair.value", "1111"),
            ("bytes.value", "5"),
            ("packed.value", "2222"),
            ("array.value", "6"),
            ("option.value", "3333"),
            ("result.value", "7"),
            ("text.all", text.as_str()),
            ("wrapped.value", "4444"),
            ("wrapped_in_c.value", "5555"),
            ("wide.value", "4294967298"),
            ("wrapped_wide.value", "4294967299"),
            ("packed_wide.value", "4294967300"),
            ("packed_by_2.value", "4294967301"),
            ("packed_by_4.value", "4294967302"),
            ("packed_word.value", "7777"),
            ("nested.value", "4294967304"),
            ("nested_in_c.value", "4294967305"),
            ("yes.value", "true"),
            ("letter.value", unavailable),
            ("half.value", unavailable),
            ("huge.value", unavailable),
            ("below.value", unavailable),
            ("same.value", &same),
            ("raw.value", &raw),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()));
        let other = "not available: it isn't one scalar, and the debug info doesn't say how \
                     others are returned";
        // A struct of two registers: in memory, if its fields are packed.
        let in_two = |value: &'static str| match bits {
            32 => "not available: a struct larger than a register can be returned in memory",
            _ => value,
        };
        let results = [
            ("scaled", "3333"),
            ("scaled", "3333"),
            ("second", "889"),
            ("mixed", "66"),
            ("unread", "42"),
            ("pair", other),
            ("bytes", other),
            ("packed", other),
            ("array", other),
            ("option", other),
            ("result", other),
            ("text", other),
            ("wrapped", "{4444}"),
            ("wrapped_in_c", "{5555}"),
            ("wide", "4294967299"),
            ("wrapped_wide", in_two("{4294967299}")),
            ("packed_wide", in_two("{4294967300}")),
            ("packed_by_2", in_two("{4294967301}")),
            ("packed_by_4", in_two("{4294967302}")),
            ("packed_word", "{7777}"),
            ("nested", in_two("{{4294967304}}")),
            ("nested_in_c", in_two("{{4294967305}}")),
            ("yes", "true"),
            ("letter", unavailable),
            ("half", unavailable),
            ("huge", unavailable),
            ("below", unavailable),
            ("same", &same),
            ("raw", &raw),
            ("others", "nothing"),
            ("main", &(889 ^ 66).to_string()),
            ("<toplevel>", "nothing"),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()));
        if opt_level == "0" {
            assert_same(&arguments, &expected, &case);
            assert_same(&returned, &results, &case);
            let sum = variables.iter().find(|(name, _)| name == "sum");
            let sum = &sum.expect("`sum` of `mixed`").1;
            assert_eq!(plain(sum), "66", "{case}");
            // Each function's last step is at its closing brace.
            let source = include_str!("../test-programs/rust/arguments_test.rs");
            let braces: Vec<i64> = (1..)
                .zip(source.lines())
                .filter(|(_, line)| *line == "}")
                .map(|(number, _)| number)
                .collect();
            for (function, line) in &ends {
                assert!(
                    braces.contains(line),
                    "{case}: {function} ends at line {line}"
                );
            }
            continue;
        }
        let is_available = |(_, value): &&(String, String)| !value.starts_with("not available: ");
        for (values, expected) in [(&arguments, &expected[..]), (&returned, &results[..])] {
            for value in values.iter().filter(is_available) {
                assert!(expected.contains(value), "{case}: {value:?} is wrong");
            }
        }
        assert!(
            arguments
                .iter()
                .any(|argument| argument.0 == "scaled.value" && !is_available(&argument)),
            "{case}: {arguments:?}"
        );
    }
}

/// The blob is the same whether the debug info for the recorder is taken or
/// not, and the same code and data as one linked without any debug info. That
/// it is the published linker's too is in `test_published_linker.rs`.
#[test]
fn the_debug_info_for_the_recorder_does_not_change_the_program() {
    use polkavm_linker::{
        Config, ProgramParts, TargetInstructionSet, program_from_elf, program_from_elf_with_debug,
    };

    let scratch = tempfile::tempdir().expect("scratch dir");
    let elf = std::fs::read(build_guest(&scratch.path().join("target"))).expect("read the ELF");
    for optimize in [false, true] {
        let config = |strip: bool| {
            let mut config = Config::default();
            config.set_strip(strip);
            config.set_optimize(optimize);
            config
        };
        let isa = TargetInstructionSet::Latest;
        let plain = program_from_elf(config(false), isa, &elf).expect("link");
        let (with_debug, debug) =
            program_from_elf_with_debug(config(false), isa, &elf).expect("link with debug info");
        assert!(plain == with_debug, "optimize {optimize}: another program");
        assert!(!debug.lines.is_empty(), "optimize {optimize}: no lines");

        let stripped = program_from_elf(config(true), isa, &elf).expect("link without debug info");
        let parts = |blob: Vec<u8>| ProgramParts::from_bytes(blob.into()).expect("parse");
        let (kept, stripped) = (parts(with_debug), parts(stripped));
        assert!(
            kept.code_and_jump_table[..] == stripped.code_and_jump_table[..],
            "optimize {optimize}: debug info reached the code"
        );
        assert!(kept.ro_data[..] == stripped.ro_data[..]);
        assert!(kept.rw_data[..] == stripped.rw_data[..]);
        assert!(kept.import_symbols[..] == stripped.import_symbols[..]);
        assert!(kept.exports[..] == stripped.exports[..]);
    }
}
