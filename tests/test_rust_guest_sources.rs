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

// `variables_test.rs` fills the stack with another number before each call. A
// variable has a value only if this call of the function has stored one in it,
// and a variable declared in a loop only if this round has. `flow_test.rs` has
// two variables that the compiler stores in another order than the source. In
// an optimized program no variable has one.
#[test]
fn a_variable_is_shown_once_it_is_stored() {
    // Per function and variable, the values it has in turn. `*` is an address.
    let all: [(&str, &str, &[&str]); 32] = [
        (
            "filled",
            "word",
            &[
                "2863311530",
                "3149642683",
                "3435973836",
                "3722304989",
                "4008636142",
                "4294967295",
            ],
        ),
        ("later", "number", &["1"]),
        ("later", "first", &["11"]),
        ("later", "second", &["21"]),
        ("later", "wide", &[]),
        ("later", "third", &["{31, 32}"]),
        ("later", "fourth", &["[41, 42, 43]"]),
        (
            "rounds",
            "sum",
            &[
                "0", "200", "500", "600", "801", "1102", "1203", "1405", "1707", "1809",
            ],
        ),
        ("rounds", "round", &["0", "1", "2"]),
        ("rounds", "late", &["100", "101", "102"]),
        ("rounds", "inner", &["200", "201", "202"]),
        ("rounds", "other", &["300", "301", "302"]),
        ("rounds", "iter", &["{0, 3}", "{1, 3}", "{2, 3}", "{3, 3}"]),
        ("many", "a", &["2"]),
        ("many", "made", &["{2, 52, 53, 54}"]),
        ("fill", "place", &["*"]),
        ("filled_by_others", "a", &["2"]),
        ("filled_by_others", "all", &["{2, 52, 53, 54}"]),
        ("filled_by_others", "copy", &["{2, 52, 53, 54}"]),
        ("filled_by_others", "number", &["60", "61"]),
        (
            "down",
            "depth",
            &["3", "2", "1", "0", "0", "1", "0", "2", "0", "3", "0"],
        ),
        ("down", "below", &["0", "70", "211", "353"]),
        ("down", "twice", &["0", "70"]),
        ("down", "own", &["70", "71", "72", "73"]),
        ("apart", "one", &["[91, 91, 91, 91]"]),
        ("apart", "two", &["[92, 92, 92, 92]"]),
        ("hidden", "a", &["4"]),
        ("hidden", "shown", &["84", "85"]),
        ("compute", "a", &["10"]),
        ("compute", "b", &["32"]),
        ("compute", "sum_val", &["42"]),
        ("compute", "doubled", &["84"]),
    ];
    // `rounds` has a loop, whose block the compiler splits into two ranges of
    // addresses. Its variables belong to its lines.
    let source = include_str!("../test-programs/rust/variables_test.rs");
    let line_of = |text: &str| {
        let found = source.lines().position(|line| line == text);
        found.expect("a line of the guest") as i64 + 1
    };
    let of_the_loop = line_of("    for round in 0..3u32 {")..line_of("    sum");
    let second_shown = line_of("    let shown = shown as u64 + 1;");
    for (bits, opt_level) in [(64, "0"), (64, "3"), (32, "0"), (32, "3")] {
        let case = format!("{bits} bits, opt-level {opt_level}");
        let scratch = tempfile::tempdir().expect("scratch dir");
        let mut shown = std::collections::BTreeSet::new();
        let mut reasons = std::collections::BTreeSet::new();
        for (guest, elf) in [
            ("rust-guest-variables", "variables_test"),
            ("rust-guest", "flow_test"),
        ] {
            let elf = build_guest_crate_with(
                guest,
                elf,
                &scratch.path().join("target"),
                &Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
                    "vendor/polkavm-linker/targets/1_91/riscv{bits}emac-unknown-none-polkavm.json"
                )),
                &[("CARGO_PROFILE_RELEASE_OPT_LEVEL", opt_level)],
            );
            let (mut names, mut functions) = (Vec::new(), Vec::new());
            let (mut open, mut line, mut round) = (Vec::new(), 0, String::new());
            for event in record_elf(&elf, &scratch.path().join(format!("trace-{guest}"))) {
                match event {
                    TraceLowLevelEvent::VariableName(name) => names.push(name),
                    TraceLowLevelEvent::Function(f) => functions.push(f.name),
                    TraceLowLevelEvent::Step(step) => line = step.line.0,
                    TraceLowLevelEvent::Call(call) => {
                        open.push(functions[call.function_id.0].clone());
                    }
                    TraceLowLevelEvent::Return(_) => drop(open.pop()),
                    TraceLowLevelEvent::Value(value) => {
                        let function = open.last().expect("a call").clone();
                        let name = &names[value.variable_id.0];
                        let value = plain(&value.value);
                        if let Some(reason) = value.strip_prefix("not available: ") {
                            reasons.insert((function, name.clone(), reason.to_string()));
                            continue;
                        }
                        let at = format!("{case}: `{name}` of {function} at line {line}");
                        if let Some((_, _, values)) =
                            (all.iter()).find(|(of, n, _)| *of == function && n == name)
                        {
                            let is_one = values.contains(&value.as_str()) || values.contains(&"*");
                            assert!(is_one, "{at} is {value}");
                        }
                        if function == "rounds" && name != "sum" {
                            assert!(of_the_loop.contains(&line), "{at} is outside its block");
                        }
                        if name == "shown" && line != second_shown {
                            let inner = if line > second_shown { "85" } else { "84" };
                            assert_eq!(value, inner, "{at}: the inner one hides the outer");
                        }
                        if name == "round" {
                            round.clone_from(&value);
                        }
                        // Each round has values of its own.
                        if ["late", "inner", "other"].contains(&name.as_str()) {
                            assert!(value.ends_with(&round), "{at} is {value} in round {round}");
                        }
                        shown.insert((function, name.clone(), value));
                    }
                    _ => {}
                }
            }
        }
        if opt_level != "0" {
            assert!(shown.is_empty(), "{case}: {shown:?} are shown");
            continue;
        }
        // What can't be shown is there by its name.
        for (function, name, reason) in [
            ("hidden", "large", "it is too large"),
            (
                "later",
                "wide",
                "the recorder doesn't read values of its type",
            ),
            (
                "later",
                "first",
                "the program has stored nothing in its place yet",
            ),
        ] {
            let reason = (function.to_string(), name.to_string(), reason.to_string());
            assert!(reasons.contains(&reason), "{case}: {reason:?} is missing");
        }
        // And nothing is lost: each value is shown.
        for (function, name, values) in all {
            for value in values.iter().filter(|value| **value != "*") {
                let value = (function.to_string(), name.to_string(), value.to_string());
                assert!(shown.contains(&value), "{case}: {value:?} is never shown");
            }
        }
    }
}

/// Function, line, and the variables in the order of their first value.
type GuestStep = (String, i64, Vec<(String, String)>);

/// A variable declared in a loop is a new one in each round, and one declared
/// before it stays. `loops_test.steps` has, for each step of the program
/// `loops_test.rs`, every variable that is in scope: its value, `-` where the
/// program has stored nothing yet, or `~` where it hasn't in this round. A
/// step that only the 32-bit or the 64-bit program has starts with 32 or 64.
#[test]
fn each_round_of_a_loop_has_variables_of_its_own() {
    let steps_of = |bits: &str, opt_level: &str| {
        let scratch = tempfile::tempdir().expect("scratch dir");
        let elf = build_guest_crate_with(
            "rust-guest-loops",
            "loops_test",
            &scratch.path().join("target"),
            &Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
                "vendor/polkavm-linker/targets/1_91/riscv{bits}emac-unknown-none-polkavm.json"
            )),
            &[("CARGO_PROFILE_RELEASE_OPT_LEVEL", opt_level)],
        );
        let (mut names, mut functions, mut paths) = (Vec::new(), Vec::new(), Vec::new());
        let mut open = Vec::new();
        let mut steps: Vec<GuestStep> = Vec::new();
        let mut is_guest = false;
        for event in record_elf(&elf, &scratch.path().join("trace")) {
            match event {
                TraceLowLevelEvent::VariableName(name) => names.push(name),
                TraceLowLevelEvent::Path(path) => paths.push(path),
                TraceLowLevelEvent::Function(f) => functions.push(f.name),
                TraceLowLevelEvent::Call(call) => {
                    open.push(functions[call.function_id.0].clone());
                    is_guest = false;
                }
                TraceLowLevelEvent::Return(_) => {
                    open.pop();
                    is_guest = false;
                }
                TraceLowLevelEvent::Step(step) => {
                    is_guest = paths[step.path_id.0].ends_with("loops_test.rs");
                    let function = open.last().expect("a call").clone();
                    if is_guest {
                        steps.push((function, step.line.0, Vec::new()));
                    }
                }
                TraceLowLevelEvent::Value(value) if is_guest => {
                    let shown = match plain(&value.value).as_str() {
                        "not available: the program has stored nothing in its place yet" => {
                            "-".to_string()
                        }
                        "not available: the program hasn't stored all of it in this round of the loop" => {
                            "~".to_string()
                        }
                        other => other.to_string(),
                    };
                    let name = &names[value.variable_id.0];
                    let variables = &mut steps.last_mut().expect("a step").2;
                    match variables.iter_mut().find(|(of, _)| of == name) {
                        Some((_, last)) => *last = shown,
                        None => variables.push((name.clone(), shown)),
                    }
                }
                _ => {}
            }
        }
        steps.retain(|(function, ..)| {
            !["<toplevel>", "main", "fill_stack"].contains(&function.as_str())
        });
        steps
    };
    let source: Vec<&str> = include_str!("../test-programs/rust/loops_test.rs")
        .lines()
        .collect();
    let expected = include_str!("../test-programs/rust/loops_test.steps");
    for bits in ["32", "64"] {
        let mut text = String::new();
        for (function, line, variables) in steps_of(bits, "0") {
            text += &format!("{function}:{line} `{}`", source[line as usize - 1].trim());
            for (name, value) in variables {
                text += &format!(" {name}={value}");
            }
            text += "\n";
        }
        let other = if bits == "32" { "64 " } else { "32 " };
        let expected: Vec<&str> = (expected.lines())
            .filter(|step| !step.starts_with(other))
            .map(|step| step.strip_prefix(&format!("{bits} ")).unwrap_or(step))
            .collect();
        let differences: Vec<String> = text
            .lines()
            .zip(&expected)
            .filter(|(recorded, expected)| recorded != *expected)
            .map(|(recorded, expected)| format!("  {recorded}\n  is not\n  {expected}"))
            .collect();
        assert!(
            differences.is_empty() && text.lines().count() == expected.len(),
            "{bits} bits: {} of {} steps, {} expected\n{}",
            differences.len(),
            text.lines().count(),
            expected.len(),
            differences.join("\n")
        );

        // Nothing in an optimized program says where a round begins. In `late`
        // of `unrolled` is the last round's value until it is stored.
        let optimized = steps_of(bits, "3");
        let mut reasons = Vec::new();
        for (function, line, variables) in &optimized {
            for (name, value) in variables {
                let reason = value.strip_prefix("not available: ");
                assert!(
                    reason.is_some(),
                    "{bits} bits, optimized: {name} of {function} at line {line} is {value}"
                );
                if function == "unrolled" && name == "late" {
                    reasons.extend(reason.map(str::to_string));
                }
            }
        }
        reasons.dedup();
        assert_eq!(
            reasons,
            [
                "the program is optimized, and its place can hold the value of an earlier round of a loop"
            ],
            "{bits} bits"
        );
    }
}

/// A closure has a way to what it uses from outside, and that is no sign of an
/// optimized program: each variable of `closures_test.rs` is shown, those of
/// the closures and those of the other functions in the file.
#[test]
fn variables_are_shown_in_a_file_with_closures() {
    // For each variable of a function and its closures, the values it has in
    // turn. `*` is an address, or a closure itself.
    let all: &[(&str, &str, &[&str])] = &[
        (
            "show",
            "number",
            &[
                "1001", "2004", "2007", "3005", "3009", "4002", "4101", "5006", "5018", "12010",
                "12017", "7001", "7009", "7017", "16103",
            ],
        ),
        ("plain", "n", &["1"]),
        ("plain", "simple", &["1001"]),
        ("by_reference", "n", &["1"]),
        ("by_reference", "base", &["2001"]),
        ("by_reference", "factor", &["3"]),
        ("by_reference", "work", &["*"]),
        ("by_reference", "by", &["1", "2"]),
        ("by_reference", "inside", &["2004", "2007"]),
        ("by_value", "n", &["1"]),
        ("by_value", "base", &["3001"]),
        ("by_value", "factor", &["4"]),
        ("by_value", "work", &["*"]),
        ("by_value", "by", &["1", "2"]),
        ("by_value", "inside", &["3005", "3009"]),
        ("moved_out", "n", &["1"]),
        ("moved_out", "base", &["4001"]),
        ("moved_out", "owned", &["{4101}"]),
        ("moved_out", "work", &["*"]),
        ("moved_out", "by", &["1"]),
        ("moved_out", "inside", &["4002"]),
        ("used_up", "owned", &["{4101}"]),
        ("changed", "n", &["1"]),
        ("changed", "step", &["6"]),
        ("changed", "total", &["5000", "5006", "5018"]),
        ("changed", "add", &["*"]),
        ("changed", "by", &["1", "2"]),
        ("nested", "n", &["1"]),
        ("nested", "base", &["6001"]),
        ("nested", "factor", &["7"]),
        ("nested", "outer", &["*"]),
        ("nested", "by", &["1"]),
        ("nested", "middle", &["6002"]),
        ("nested", "inner", &["*"]),
        ("nested", "more", &["1", "2"]),
        ("nested", "inside", &["12010", "12017"]),
        ("iterated", "n", &["1"]),
        ("iterated", "base", &["7001"]),
        ("iterated", "factor", &["8"]),
        ("iterated", "i", &["0", "1", "2"]),
        ("iterated", "mapped", &["7001", "7009", "7017"]),
        ("iterated", "kept", &["*"]),
        ("iterated", "limit", &["7009"]),
        ("fields", "n", &["1"]),
        ("fields", "pair", &["{8001, 8101}"]),
        ("fields", "pair__left", &["8001"]),
        ("fields", "pair__right", &["8101"]),
        ("fields", "work", &["*"]),
        ("fields", "by", &["1"]),
        ("fields", "inside", &["16103"]),
    ];
    // The steps at which a variable isn't shown, each once. The compiler stores
    // a constant that is used once as the function begins, at the constant's
    // own line, and `base` is in its block there before it is computed.
    let not_yet = [(
        "by_value",
        "let factor = 4;",
        "base",
        "not available: the program has stored nothing in its place yet",
    )];
    let source: Vec<&str> = include_str!("../test-programs/rust/closures_test.rs")
        .lines()
        .collect();
    // The function in whose text a line is.
    let function_at = |line: i64| {
        let mut above = source[..line as usize].iter().rev();
        let name = above.find_map(|text| text.strip_prefix("fn ")?.split_once('('));
        name.map_or("", |(name, _)| name).to_string()
    };
    for bits in ["32", "64"] {
        let scratch = tempfile::tempdir().expect("scratch dir");
        let elf = build_guest_crate_with(
            "rust-guest-closures",
            "closures_test",
            &scratch.path().join("target"),
            &Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
                "vendor/polkavm-linker/targets/1_91/riscv{bits}emac-unknown-none-polkavm.json"
            )),
            &[],
        );
        let (mut names, mut paths) = (Vec::new(), Vec::new());
        let mut at = (PathBuf::new(), 0);
        let mut shown = std::collections::BTreeMap::<(String, String), Vec<String>>::new();
        let mut reasons = Vec::new();
        for event in record_elf(&elf, &scratch.path().join("trace")) {
            match event {
                TraceLowLevelEvent::VariableName(name) => names.push(name),
                TraceLowLevelEvent::Path(path) => paths.push(path),
                TraceLowLevelEvent::Step(step) => {
                    at = (paths[step.path_id.0].clone(), step.line.0);
                }
                // The next values are the other function's, and the next step
                // has them all.
                TraceLowLevelEvent::Call(_) | TraceLowLevelEvent::Return(_) => {
                    at = (PathBuf::new(), 0);
                }
                TraceLowLevelEvent::Value(value) => {
                    let (path, line) = &at;
                    let name = names[value.variable_id.0].clone();
                    let value = plain(&value.value);
                    if path.ends_with("closures_test.rs") {
                        let function = function_at(*line);
                        if value.starts_with("not available: ") {
                            let text = source[*line as usize - 1].trim();
                            reasons.push((function, text, name, value));
                        } else {
                            let values = shown.entry((function, name)).or_default();
                            if values.last() != Some(&value) {
                                values.push(value);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        let reasons: Vec<_> = (reasons.iter())
            .map(|(function, text, name, value)| (&function[..], *text, &name[..], &value[..]))
            .collect();
        assert_eq!(reasons, not_yet, "{bits} bits");
        for (function, name, expected) in all {
            let values = shown
                .remove(&(function.to_string(), name.to_string()))
                .unwrap_or_default();
            let is_same = values == *expected || *expected == ["*"] && !values.is_empty();
            assert!(is_same, "{bits} bits: {name} of {function} is {values:?}");
        }
        assert!(shown.is_empty(), "{bits} bits: also {shown:?}");
    }
}

/// An instruction is in an inlined function only if the compiler or the linker
/// put it there.
#[test]
fn only_inlined_lines_are_marked_as_such() {
    use polkavm_linker::{Config, TargetInstructionSet, program_from_elf_with_debug};
    let scratch = tempfile::tempdir().expect("scratch dir");
    let elf = std::fs::read(build_guest(&scratch.path().join("target"))).expect("read the ELF");
    for optimize in [false, true] {
        let mut config = Config::default();
        config.set_optimize(optimize);
        let (_, debug) =
            program_from_elf_with_debug(config, TargetInstructionSet::Latest, &elf).expect("link");
        let lines = || (debug.lines.iter()).filter(|line| line.path.ends_with("/flow_test.rs"));
        assert!(lines().count() > 0);
        // `compute` is called once, so the linker puts it into `main`.
        assert_eq!(
            lines().any(|line| line.is_inlined),
            optimize,
            "optimize {optimize}"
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
