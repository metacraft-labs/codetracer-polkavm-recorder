#![no_std]
#![no_main]

use core::hint::black_box;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[polkavm_derive::polkavm_export]
extern "C" fn main() -> u32 {
    let a = scaled(black_box(7), black_box(1111), black_box(3));
    let b = scaled(black_box(8), black_box(1111), black_box(3));
    let c = second(black_box(77), black_box(888));
    let d = mixed(black_box(true), black_box(0x1_0000_0002), black_box(55), black_box(9));
    let _ = unread(black_box(41));
    others();
    a ^ b ^ c ^ d
}

// Compiled with optimization, `_spare` is no longer passed.
#[inline(never)]
fn scaled(_spare: u32, value: u32, factor: u32) -> u32 {
    let product = value * factor;
    product
}

// The debug info has one parameter.
#[inline(never)]
fn second(_: u32, value: u32) -> u32 {
    let next = value + 1;
    next
}

// Compiled with optimization, it no longer returns anything.
#[inline(never)]
fn unread(value: u32) -> u32 {
    let next = black_box(value) + 1;
    next
}

// What they return is more than one scalar, one in a struct, or wide.
#[inline(never)]
fn others() {
    black_box(pair(black_box(1111)));
    black_box(bytes(black_box(5)));
    black_box(packed(black_box(2222)));
    black_box(array(black_box(6)));
    black_box(option(black_box(3333)));
    black_box(result(black_box(7)));
    black_box(text(black_box(&TEXT)));
    black_box(wrapped(black_box(4444)));
    black_box(wrapped_in_c(black_box(5555)));
    black_box(wide(black_box(0x1_0000_0002)));
    black_box(wrapped_wide(black_box(0x1_0000_0003)));
    black_box(packed_wide(black_box(0x1_0000_0004)));
    black_box(packed_by_2(black_box(0x1_0000_0005)));
    black_box(packed_by_4(black_box(0x1_0000_0006)));
    black_box(packed_word(black_box(7777)));
    black_box(nested(black_box(0x1_0000_0008)));
    black_box(nested_in_c(black_box(0x1_0000_0009)));
    black_box(yes(black_box(true)));
    black_box(letter(black_box('a')));
    black_box(half(black_box(0.5)));
    black_box(huge(black_box(1)));
    black_box(below(black_box(-1)));
    black_box(same(black_box(&NUMBER)));
    black_box(raw(black_box(&NUMBER)));
}

static NUMBER: u32 = 8888;
static TEXT: [u8; 3] = *b"abc";

#[repr(C)]
pub struct Packed {
    first: u32,
    second: u32,
}

pub struct Wrapped(u32);

#[repr(C)]
pub struct WrappedInC {
    value: u32,
}

#[inline(never)]
fn pair(value: u32) -> (u32, u32) {
    let both = (value, value + 1);
    both
}

#[inline(never)]
fn bytes(value: u8) -> (u8, u8) {
    let both = (value, value + 1);
    both
}

#[inline(never)]
extern "C" fn packed(value: u32) -> Packed {
    let both = Packed { first: value, second: value + 1 };
    both
}

#[inline(never)]
fn array(value: u16) -> [u16; 2] {
    let both = [value, value + 1];
    both
}

#[inline(never)]
fn option(value: u32) -> Option<u32> {
    let some = Some(value);
    some
}

#[inline(never)]
fn result(value: u8) -> Result<u8, u16> {
    let ok = Ok(value);
    ok
}

#[inline(never)]
fn text(all: &'static [u8; 3]) -> &'static [u8] {
    let slice: &[u8] = all;
    slice
}

#[inline(never)]
fn wrapped(value: u32) -> Wrapped {
    let one = Wrapped(value);
    one
}

#[inline(never)]
extern "C" fn wrapped_in_c(value: u32) -> WrappedInC {
    let one = WrappedInC { value };
    one
}

#[inline(never)]
fn wide(value: u64) -> u64 {
    let next = value + 1;
    next
}

pub struct WrappedWide(u64);

#[repr(C, packed)]
pub struct PackedWide(u64);

#[repr(C, packed(2))]
pub struct PackedBy2(u64);

#[repr(C, packed(4))]
pub struct PackedBy4(u64);

#[repr(C, packed)]
pub struct PackedWord(u32);

pub struct Nested(PackedWide);

#[inline(never)]
fn wrapped_wide(value: u64) -> WrappedWide {
    let one = WrappedWide(value);
    one
}

#[inline(never)]
fn packed_wide(value: u64) -> PackedWide {
    let one = PackedWide(value);
    one
}

#[inline(never)]
fn packed_by_2(value: u64) -> PackedBy2 {
    let one = PackedBy2(value);
    one
}

#[inline(never)]
fn packed_by_4(value: u64) -> PackedBy4 {
    let one = PackedBy4(value);
    one
}

#[inline(never)]
fn packed_word(value: u32) -> PackedWord {
    let one = PackedWord(value);
    one
}

#[inline(never)]
fn nested(value: u64) -> Nested {
    let one = Nested(PackedWide(value));
    one
}

#[inline(never)]
extern "C" fn nested_in_c(value: u64) -> Nested {
    let one = Nested(PackedWide(value));
    one
}

#[inline(never)]
fn yes(value: bool) -> bool {
    let copy = value;
    copy
}

#[inline(never)]
fn letter(value: char) -> char {
    let copy = value;
    copy
}

#[inline(never)]
fn half(value: f32) -> f32 {
    let copy = value;
    copy
}

#[inline(never)]
fn huge(value: u128) -> u128 {
    let copy = value;
    copy
}

#[inline(never)]
fn below(value: i128) -> i128 {
    let copy = value;
    copy
}

#[inline(never)]
fn same(value: &'static u32) -> &'static u32 {
    let copy = value;
    copy
}

#[inline(never)]
fn raw(value: *const u32) -> *const u32 {
    let copy = value;
    copy
}

#[inline(never)]
fn mixed(flag: bool, large: u64, small: u8, last: u16) -> u32 {
    let sum = large as u32 + small as u32 + last as u32;
    if flag { sum } else { 0 }
}
