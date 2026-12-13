#![no_std]
#![no_main]

use core::arch::asm;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

/// Two words of read-only data: a 4-byte load one byte into them is
/// misaligned.
static WORDS: [u32; 2] = [0x4433_2211, 0x8877_6655];

#[polkavm_derive::polkavm_export]
extern "C" fn main() -> u32 {
    let quotient = divide(7, 0);
    let word = load_word(WORDS.as_ptr() as usize + 1);
    // Nothing is mapped at 0x10: the load faults and execution ends.
    let fault = load_word(0x10);
    quotient ^ word ^ fault
}

// RISC-V's M extension defines division by zero (the quotient is all
// ones) and PolkaVM follows it: nothing traps. Written as `divu` because
// Rust's `/` checks the divisor first and never divides by zero.
#[inline(never)]
fn divide(dividend: u32, divisor: u32) -> u32 {
    let quotient: u32;
    unsafe {
        asm!("divu {0}, {1}, {2}", out(reg) quotient, in(reg) dividend, in(reg) divisor, options(pure, nomem, nostack));
    }
    quotient
}

// A 4-byte load from `address`, whatever its alignment: PolkaVM does not
// enforce alignment.
#[inline(never)]
fn load_word(address: usize) -> u32 {
    let word: u32;
    unsafe {
        asm!("lw {0}, 0({1})", out(reg) word, in(reg) address, options(readonly, nostack, preserves_flags));
    }
    word
}
