#![no_std]
#![no_main]

use core::hint::black_box;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[polkavm_derive::polkavm_export]
extern "C" fn main() -> u32 {
    filled(0xaaaa_aaaa);
    let a = later(1);
    filled(0xbbbb_bbbb);
    let b = rounds();
    filled(0xcccc_cccc);
    let c = filled_by_others(2);
    filled(0xdddd_dddd);
    let d = down(3);
    filled(0xeeee_eeee);
    let e = hidden(4);
    filled(0xffff_ffff);
    let f = apart(5);
    a ^ b ^ c ^ d ^ e ^ f
}

// Leaves `word` all over the part of the stack the next call gets.
#[inline(never)]
fn filled(word: u32) {
    black_box(&mut [word; 200]);
}

// `first` is stored in one branch or the other, after the line it is declared
// on, and `second` before or after `third`.
#[inline(never)]
fn later(number: u32) -> u32 {
    let first: u32;
    let wide: u128 = black_box(5);
    if black_box(number) == 1 {
        black_box(number);
        first = 11;
    } else {
        first = 12;
    }
    let second = 20 + number;
    let third = (black_box(31u8), black_box(32u32));
    let fourth = [
        black_box(41u16),
        black_box(42u16),
        black_box(43u16),
    ];
    first + second + third.1 + fourth[2] as u32 + wide as u32
}

// Each round has a `late` of its own, which is stored after other calls.
#[inline(never)]
fn rounds() -> u32 {
    let mut sum = 0;
    for round in 0..3u32 {
        let late: u32;
        black_box(round);
        if black_box(round) == 7 {
            late = 1;
        } else {
            black_box(round);
            late = 100 + round;
        }
        {
            let inner = 200 + round;
            sum += inner;
        }
        {
            let other = 300 + round;
            sum += other;
        }
        sum += late;
    }
    sum
}

#[derive(Clone, Copy)]
pub struct Many {
    a: u32,
    b: u32,
    c: u64,
    d: u64,
}

// Returned in memory: this function stores it in its caller's frame.
#[inline(never)]
fn many(a: u32) -> Many {
    let made = Many { a, b: black_box(52), c: 53, d: 54 };
    black_box(a);
    made
}

#[inline(never)]
fn fill(place: &mut u32) {
    *place = 61;
}

#[inline(never)]
fn filled_by_others(a: u32) -> u32 {
    let all = many(a);
    let copy = black_box(all);
    let mut number = 60;
    fill(&mut number);
    all.b + copy.a + number
}

// Each call's frame is below its caller's, and then where the last one was.
#[inline(never)]
fn down(depth: u32) -> u32 {
    black_box(depth);
    let below = if depth == 0 { 0 } else { down(depth - 1) };
    let twice = if depth == 0 { 0 } else { down(0) };
    let own = 70 + depth;
    below + twice + own
}

#[inline(never)]
fn hidden(a: u32) -> u32 {
    let shown = 80 + a;
    let large = black_box([a; 100]);
    black_box(large[0]);
    black_box(shown);
    let shown = shown as u64 + 1;
    black_box(shown);
    shown as u32
}

// With optimization `one` and `two` can have the same place. `two` is declared
// before it is stored.
#[inline(never)]
fn apart(a: u32) -> u32 {
    let mut sum = 0;
    {
        let one = black_box([86 + a; 4]);
        black_box(&one);
        sum += one[0];
    }
    {
        let two: [u32; 4];
        fill(&mut sum);
        two = black_box([87 + a; 4]);
        black_box(&two);
        sum += two[0];
    }
    sum
}
