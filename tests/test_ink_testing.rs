//! Behaviour tests for the ink! contract-testing support in
//! `src/ink_testing.rs`, through its public API only.
//!
//! * Metadata parsing: every message and constructor comes back with its
//!   name, its 4-byte selector and its argument labels, in metadata order,
//!   and a malformed selector or an unreadable file is an error.
//! * Selector encoding: the first 4 bytes of Blake2b-256 of the message
//!   name, checked against vectors computed independently (Python's
//!   `hashlib.blake2b(name, digest_size=32)`); `flip` gives ink!'s
//!   well-known flipper selector `0x633aa551`.
//! * `InkHostHandler`: each simulated host function reads its arguments from
//!   the guest registers and memory of a real PolkaVM instance and leaves
//!   the documented results in guest memory, in `A0` and in the handler.

use polkavm::{Config, Engine, Module, ModuleConfig, RawInstance, Reg};
use polkavm_common::program::{InstructionSetKind, asm};
use polkavm_common::writer::ProgramBlobBuilder;

use codetracer_polkavm_recorder::host_functions::HostFunctionHandler;
use codetracer_polkavm_recorder::ink_testing::{
    InkHostHandler, encode_message_selector, parse_ink_metadata, parse_ink_metadata_str,
};

// ---------------------------------------------------------------------------
// Metadata parsing
// ---------------------------------------------------------------------------

/// Metadata with two constructors and three messages. Selectors are written
/// with and without the `0x` prefix and in both letter cases.
const METADATA: &str = r#"{
  "contract": { "name": "flipper" },
  "spec": {
    "constructors": [
      { "label": "new", "selector": "0x9bae9d5e", "args": [ { "label": "init_value" } ] },
      { "label": "default", "selector": "ED4B9D1B", "args": [] }
    ],
    "messages": [
      { "label": "flip", "selector": "0x633aa551", "args": [] },
      { "label": "get", "selector": "2f865bd9", "args": [] },
      { "label": "set", "selector": "0x0102A0ff", "args": [ { "label": "a" }, { "label": "b" } ] }
    ]
  }
}"#;

#[test]
fn metadata_yields_every_message_and_constructor_in_order() {
    let info = parse_ink_metadata_str(METADATA).expect("valid metadata parses");

    assert_eq!(info.name, "flipper");

    let messages: Vec<(&str, [u8; 4], Vec<&str>)> = info
        .messages
        .iter()
        .map(|m| {
            (
                m.name.as_str(),
                m.selector,
                m.args.iter().map(String::as_str).collect(),
            )
        })
        .collect();
    assert_eq!(
        messages,
        vec![
            ("flip", [0x63, 0x3a, 0xa5, 0x51], vec![]),
            ("get", [0x2f, 0x86, 0x5b, 0xd9], vec![]),
            ("set", [0x01, 0x02, 0xa0, 0xff], vec!["a", "b"]),
        ]
    );

    let constructors: Vec<(&str, [u8; 4], Vec<&str>)> = info
        .constructors
        .iter()
        .map(|c| {
            (
                c.name.as_str(),
                c.selector,
                c.args.iter().map(String::as_str).collect(),
            )
        })
        .collect();
    assert_eq!(
        constructors,
        vec![
            ("new", [0x9b, 0xae, 0x9d, 0x5e], vec!["init_value"]),
            ("default", [0xed, 0x4b, 0x9d, 0x1b], vec![]),
        ]
    );
}

#[test]
fn metadata_file_is_read_and_parsed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("flipper.json");
    std::fs::write(&path, METADATA).expect("write metadata");

    let info = parse_ink_metadata(&path).expect("metadata file parses");
    assert_eq!(info.name, "flipper");
    assert_eq!(info.messages.len(), 3);
    assert_eq!(info.constructors.len(), 2);
    assert_eq!(info.messages[0].selector, [0x63, 0x3a, 0xa5, 0x51]);
}

#[test]
fn missing_metadata_file_is_an_error_naming_the_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("no-such-metadata.json");

    let err = parse_ink_metadata(&path).expect_err("a missing file must not parse");
    assert!(
        format!("{err:#}").contains("no-such-metadata.json"),
        "the error should name the file; got: {err:#}"
    );
}

/// Metadata with one message whose selector is `message_selector` and one
/// constructor whose selector is `constructor_selector`.
fn metadata_with_selectors(message_selector: &str, constructor_selector: &str) -> String {
    format!(
        r#"{{
  "contract": {{ "name": "c" }},
  "spec": {{
    "constructors": [ {{ "label": "new", "selector": "{constructor_selector}", "args": [] }} ],
    "messages": [ {{ "label": "m", "selector": "{message_selector}", "args": [] }} ]
  }}
}}"#
    )
}

#[test]
fn malformed_selectors_are_rejected() {
    let good = "0x01020304";
    for bad in [
        "0x010203",     // too short
        "0x0102030405", // too long
        "",             // empty
        "0x",           // prefix only
        "0x0102030g",   // non-hex digit
        "zz010203",     // non-hex digit, no prefix
        "1x01020304",   // a prefix other than `0x` is not stripped
    ] {
        assert!(
            parse_ink_metadata_str(&metadata_with_selectors(bad, good)).is_err(),
            "message selector {bad:?} must be rejected"
        );
        assert!(
            parse_ink_metadata_str(&metadata_with_selectors(good, bad)).is_err(),
            "constructor selector {bad:?} must be rejected"
        );
    }

    let info = parse_ink_metadata_str(&metadata_with_selectors(good, "a0b0c0d0"))
        .expect("well-formed selectors parse");
    assert_eq!(info.messages[0].selector, [1, 2, 3, 4]);
    assert_eq!(info.constructors[0].selector, [0xa0, 0xb0, 0xc0, 0xd0]);
}

// ---------------------------------------------------------------------------
// Selector encoding
// ---------------------------------------------------------------------------

#[test]
fn message_selectors_are_the_blake2b_256_prefix_of_the_name() {
    // Independent oracle: hashlib.blake2b(name.encode(), digest_size=32).
    assert_eq!(encode_message_selector("flip"), [0x63, 0x3a, 0xa5, 0x51]);
    assert_eq!(encode_message_selector("get"), [0x2f, 0x86, 0x5b, 0xd9]);
    assert_eq!(encode_message_selector("new"), [0x9b, 0xae, 0x9d, 0x5e]);
    assert_eq!(encode_message_selector("default"), [0xed, 0x4b, 0x9d, 0x1b]);
    assert_eq!(encode_message_selector(""), [0x0e, 0x57, 0x51, 0xc0]);
}

// ---------------------------------------------------------------------------
// InkHostHandler
// ---------------------------------------------------------------------------

const SEAL_INPUT: u32 = 0;
const SEAL_RETURN: u32 = 1;
const SEAL_CALLER: u32 = 2;
const SEAL_GET_STORAGE: u32 = 5;
const SEAL_SET_STORAGE: u32 = 6;
const SEAL_DELEGATE_CALL: u32 = 29;

/// A PolkaVM instance with 256 bytes of read-write data, and the guest
/// address where that data starts.
fn guest() -> (RawInstance, u32) {
    let mut builder = ProgramBlobBuilder::new(InstructionSetKind::Latest32);
    builder.set_stack_size(4096);
    builder.set_rw_data_size(256);
    builder.add_export_by_basic_block(0, b"main");
    builder.set_code(&[asm::ret()], &[]);
    let bytes = builder.into_vec().expect("build blob");

    let engine = Engine::new(&Config::from_env().expect("polkavm config")).expect("engine");
    let module = Module::new(&engine, &ModuleConfig::new(), bytes.into()).expect("module");
    let base = module.memory_map().rw_data_address();
    let instance = module.instantiate().expect("instance");
    (instance, base)
}

fn read_u32(instance: &mut RawInstance, address: u32) -> u32 {
    let bytes = instance.read_memory(address, 4).expect("read u32");
    u32::from_le_bytes(bytes.try_into().unwrap())
}

#[test]
fn a_new_handler_has_empty_storage_and_no_return_data() {
    let handler = InkHostHandler::new(vec![1, 2, 3]);
    assert!(handler.storage().is_empty());
    assert_eq!(handler.return_data(), None);
}

#[test]
fn seal_input_copies_the_input_and_its_length_into_the_guest() {
    let input = vec![0x63, 0x3a, 0xa5, 0x51, 0x2a, 0x00];
    let mut handler = InkHostHandler::new(input.clone());
    let (mut instance, base) = guest();
    let (out_ptr, out_len_ptr) = (base + 16, base + 64);
    instance.set_reg(Reg::A0, out_ptr.into());
    instance.set_reg(Reg::A1, out_len_ptr.into());

    assert!(
        handler.handle_ecalli(SEAL_INPUT, &mut instance),
        "seal_input lets execution continue"
    );
    assert_eq!(
        instance.read_memory(out_ptr, input.len() as u32).unwrap(),
        input
    );
    assert_eq!(read_u32(&mut instance, out_len_ptr), input.len() as u32);
    assert_eq!(instance.reg(Reg::A0), 0, "seal_input reports success");
}

#[test]
fn seal_return_captures_the_guest_data_and_halts() {
    let mut handler = InkHostHandler::new(Vec::new());
    let (mut instance, base) = guest();
    let data_ptr = base + 8;
    instance
        .write_memory(data_ptr, &[9, 8, 7, 6, 5])
        .expect("seed guest memory");
    instance.set_reg(Reg::A0, 0); // flags
    instance.set_reg(Reg::A1, data_ptr.into());
    instance.set_reg(Reg::A2, 3);

    assert!(
        !handler.handle_ecalli(SEAL_RETURN, &mut instance),
        "seal_return ends execution"
    );
    assert_eq!(handler.return_data(), Some(&[9u8, 8, 7][..]));
}

#[test]
fn seal_get_storage_returns_a_stored_value() {
    let mut handler = InkHostHandler::new(Vec::new());
    handler.set_storage(b"key".to_vec(), vec![0xaa, 0xbb, 0xcc, 0xdd, 0xee]);
    let (mut instance, base) = guest();
    let (key_ptr, out_ptr, out_len_ptr) = (base, base + 32, base + 96);
    instance.write_memory(key_ptr, b"key").unwrap();
    instance.set_reg(Reg::A0, key_ptr.into());
    instance.set_reg(Reg::A1, 3);
    instance.set_reg(Reg::A2, out_ptr.into());
    instance.set_reg(Reg::A3, out_len_ptr.into());

    assert!(handler.handle_ecalli(SEAL_GET_STORAGE, &mut instance));
    assert_eq!(
        instance.read_memory(out_ptr, 5).unwrap(),
        vec![0xaa, 0xbb, 0xcc, 0xdd, 0xee]
    );
    assert_eq!(read_u32(&mut instance, out_len_ptr), 5);
    assert_eq!(instance.reg(Reg::A0), 0, "a stored key reports success");
}

#[test]
fn seal_get_storage_reports_a_missing_key_and_writes_nothing() {
    let mut handler = InkHostHandler::new(Vec::new());
    handler.set_storage(b"other".to_vec(), vec![1]);
    let (mut instance, base) = guest();
    let (key_ptr, out_ptr, out_len_ptr) = (base, base + 32, base + 96);
    instance.write_memory(key_ptr, b"key").unwrap();
    instance.write_memory(out_ptr, &[0x55; 4]).unwrap();
    instance.write_memory(out_len_ptr, &[0x55; 4]).unwrap();
    instance.set_reg(Reg::A0, key_ptr.into());
    instance.set_reg(Reg::A1, 3);
    instance.set_reg(Reg::A2, out_ptr.into());
    instance.set_reg(Reg::A3, out_len_ptr.into());

    assert!(handler.handle_ecalli(SEAL_GET_STORAGE, &mut instance));
    assert_eq!(instance.reg(Reg::A0), 1, "a missing key reports error 1");
    assert_eq!(instance.read_memory(out_ptr, 4).unwrap(), vec![0x55; 4]);
    assert_eq!(instance.read_memory(out_len_ptr, 4).unwrap(), vec![0x55; 4]);
}

#[test]
fn seal_set_storage_stores_the_value_and_reports_overwrites() {
    let mut handler = InkHostHandler::new(Vec::new());
    let (mut instance, base) = guest();
    let (key_ptr, value_ptr) = (base, base + 64);
    instance.write_memory(key_ptr, b"counter").unwrap();
    instance.write_memory(value_ptr, &[1, 2, 3, 4]).unwrap();

    let mut set = |instance: &mut RawInstance, value_len: u64| {
        instance.set_reg(Reg::A0, key_ptr.into());
        instance.set_reg(Reg::A1, 7);
        instance.set_reg(Reg::A2, value_ptr.into());
        instance.set_reg(Reg::A3, value_len);
        let go_on = handler.handle_ecalli(SEAL_SET_STORAGE, instance);
        (go_on, instance.reg(Reg::A0))
    };

    assert_eq!(set(&mut instance, 2), (true, 0), "a new key reports 0");
    assert_eq!(set(&mut instance, 4), (true, 1), "an overwrite reports 1");
    assert_eq!(handler.storage().len(), 1);
    assert_eq!(
        handler.storage().get(&b"counter".to_vec()),
        Some(&vec![1, 2, 3, 4])
    );
}

#[test]
fn stored_values_round_trip_through_the_guest() {
    let mut handler = InkHostHandler::new(Vec::new());
    let (mut instance, base) = guest();
    let (key_ptr, value_ptr, out_ptr, out_len_ptr) = (base, base + 16, base + 64, base + 128);
    instance.write_memory(key_ptr, &[0xde, 0xad]).unwrap();
    instance.write_memory(value_ptr, &[4, 3, 2, 1]).unwrap();

    instance.set_reg(Reg::A0, key_ptr.into());
    instance.set_reg(Reg::A1, 2);
    instance.set_reg(Reg::A2, value_ptr.into());
    instance.set_reg(Reg::A3, 4);
    assert!(handler.handle_ecalli(SEAL_SET_STORAGE, &mut instance));

    instance.set_reg(Reg::A0, key_ptr.into());
    instance.set_reg(Reg::A1, 2);
    instance.set_reg(Reg::A2, out_ptr.into());
    instance.set_reg(Reg::A3, out_len_ptr.into());
    assert!(handler.handle_ecalli(SEAL_GET_STORAGE, &mut instance));
    assert_eq!(instance.reg(Reg::A0), 0);
    assert_eq!(instance.read_memory(out_ptr, 4).unwrap(), vec![4, 3, 2, 1]);
    assert_eq!(read_u32(&mut instance, out_len_ptr), 4);
}

#[test]
fn other_known_host_functions_succeed_without_effect() {
    for index in [SEAL_CALLER, SEAL_DELEGATE_CALL] {
        let mut handler = InkHostHandler::new(vec![1, 2, 3]);
        let (mut instance, _) = guest();
        instance.set_reg(Reg::A0, 0xdead);

        assert!(
            handler.handle_ecalli(index, &mut instance),
            "known host function {index} lets execution continue"
        );
        assert_eq!(instance.reg(Reg::A0), 0, "host function {index} reports 0");
        assert!(handler.storage().is_empty());
        assert_eq!(handler.return_data(), None);
    }
}

#[test]
fn unknown_host_functions_halt_execution() {
    for index in [30, 1000, u32::MAX] {
        let mut handler = InkHostHandler::new(Vec::new());
        let (mut instance, _) = guest();
        instance.set_reg(Reg::A0, 0xdead);

        assert!(
            !handler.handle_ecalli(index, &mut instance),
            "unknown host function {index} halts"
        );
        assert_eq!(instance.reg(Reg::A0), 0xdead, "A0 is left untouched");
    }
}
