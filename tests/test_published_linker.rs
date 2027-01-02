//! Our linker makes the programs the published polkavm-linker 0.38.0 makes,
//! byte for byte.
//!
//! The published one is built here from crates.io, as the program
//! `test-programs/published-linker`, whose lock file has its checksum. The
//! test fails when that isn't possible, without a network for example.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use polkavm_linker::{Config, TargetInstructionSet, program_from_elf, program_from_elf_with_debug};

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn the_programs_are_the_published_linkers() {
    let scratch = tempfile::tempdir().unwrap();
    let target = scratch.path().join("linker");
    let build = Command::new("cargo")
        .current_dir(root().join("test-programs/published-linker"))
        .args(["build", "--locked"])
        .env("CARGO_TARGET_DIR", &target)
        .env_remove("CARGO_BUILD_TARGET")
        .output()
        .expect("run cargo");
    assert!(
        build.status.success(),
        "the published polkavm-linker 0.38.0 can't be built, so nothing was compared. It comes \
         from crates.io, which takes a network or cargo's cache of it:\n{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let published = target.join(format!(
        "debug/published-linker{}",
        std::env::consts::EXE_SUFFIX
    ));

    for bits in [32, 64] {
        let elf = guest(bits, &scratch.path().join("guest"));
        let bytes = std::fs::read(&elf).unwrap();
        let mut sets = vec![("latest", TargetInstructionSet::Latest)];
        if bits == 64 {
            sets.push(("revive", TargetInstructionSet::ReviveV1));
        }
        for (name, set) in sets {
            for optimize in [false, true] {
                for strip in [false, true] {
                    let case = format!("{bits} bits, {name}, optimize {optimize}, strip {strip}");
                    let output = scratch.path().join("program");
                    let link = Command::new(&published)
                        .arg(&elf)
                        .args([name, &optimize.to_string(), &strip.to_string()])
                        .arg(&output)
                        .output()
                        .unwrap();
                    let errors = String::from_utf8_lossy(&link.stderr);
                    assert!(link.status.success(), "{case}: {errors}");
                    let expected = std::fs::read(&output).unwrap();
                    std::fs::remove_file(&output).unwrap();

                    let config = || {
                        let mut config = Config::default();
                        config.set_optimize(optimize);
                        config.set_strip(strip);
                        config
                    };
                    let ours = program_from_elf(config(), set, &bytes).unwrap();
                    assert!(ours == expected, "{case}: another program");
                    // Without debug info in it there is none for the recorder.
                    if !strip {
                        let (ours, _) = program_from_elf_with_debug(config(), set, &bytes).unwrap();
                        assert!(ours == expected, "{case}: another program with debug info");
                    }
                }
            }
        }
    }
}

/// `test-programs/rust/arguments_test.rs`, for 32 or 64 bits.
fn guest(bits: u32, target: &Path) -> PathBuf {
    let name = format!("riscv{bits}emac-unknown-none-polkavm");
    let help = Command::new("cargo")
        .args(["-Z", "help"])
        .env("RUSTC_BOOTSTRAP", "1")
        .output()
        .expect("run cargo");
    let mut cargo = Command::new("cargo");
    cargo
        .current_dir(root().join("test-programs/rust-guest-arguments"))
        .args(["build", "--locked", "--release", "-Zbuild-std=core,alloc"]);
    // Newer cargo wants it for a target in a file, older cargo has no such flag.
    if String::from_utf8_lossy(&help.stdout).contains("json-target-spec") {
        cargo.arg("-Zjson-target-spec");
    }
    let spec = format!("vendor/polkavm-linker/targets/1_91/{name}.json");
    let build = cargo
        .arg("--target")
        .arg(root().join(spec))
        .env("RUSTC_BOOTSTRAP", "1")
        .env("CARGO_TARGET_DIR", target)
        .output()
        .expect("run cargo");
    let errors = String::from_utf8_lossy(&build.stderr);
    assert!(
        build.status.success(),
        "building the guest failed:\n{errors}"
    );
    target.join(name).join("release/arguments_test.elf")
}

/// Each package of a lock file, without its dependencies.
fn packages(lock: &Path) -> BTreeSet<String> {
    let lock = std::fs::read_to_string(lock).unwrap();
    lock.split("[[package]]\n")
        .skip(1)
        .map(|package| {
            let lines = package.lines().take_while(|line| {
                ["name", "version", "source", "checksum"]
                    .iter()
                    .any(|key| line.starts_with(&format!("{key} = ")))
            });
            lines.collect::<Vec<_>>().join("\n")
        })
        .collect()
}

/// Everything below the linker is what the recorder itself uses.
#[test]
fn the_published_linkers_packages_are_the_recorders() {
    let recorders = packages(&root().join("Cargo.lock"));
    let others: Vec<String> = packages(&root().join("test-programs/published-linker/Cargo.lock"))
        .difference(&recorders)
        .cloned()
        .collect();
    assert_eq!(
        others,
        [
            "name = \"polkavm-linker\"\nversion = \"0.38.0\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
             checksum = \"8068b9b96e228d96c92ec1844eaa527e42015c9ba82b27414f5ea1ca4239c888\"",
            "name = \"published-linker\"\nversion = \"0.0.0\"",
        ]
    );
}
