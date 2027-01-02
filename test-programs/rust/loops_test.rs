#![no_std]
#![no_main]

use core::hint::black_box;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[polkavm_derive::polkavm_export]
extern "C" fn main() -> u32 {
    fill_stack(0xaaaa_aaaa);
    let a = first_statement();
    fill_stack(0xbbbb_bbbb);
    let b = around_a_constant();
    fill_stack(0xcccc_cccc);
    let c = before_the_loop(1);
    fill_stack(0xdddd_dddd);
    let d = nested();
    fill_stack(0xeeee_eeee);
    let e = arrays();
    fill_stack(0xffff_ffff);
    let f = arms();
    fill_stack(0x9999_9999);
    let g = unrolled();
    a ^ b ^ c ^ d ^ e ^ f ^ g
}

// Leaves `word` all over the part of the stack the next call gets.
#[inline(never)]
fn fill_stack(word: u32) {
    black_box(&mut [word; 200]);
}

// The loop begins with the block of `late`: the jump back stays inside it. The
// block of `sum` begins there too, and `sum` is stored before.
#[inline(never)]
fn first_statement() -> u32 {
    let mut i = 0;
    let mut sum = 0;
    loop {
        let late: u32;
        black_box(i);
        late = 1000 + i;
        sum += late;
        i += 1;
        if i == 3 {
            break;
        }
    }
    sum
}

// The compiler stores a constant at the start of the function. So the block of
// `late` has a part there, before the loop.
#[inline(never)]
fn around_a_constant() -> u32 {
    let mut i = 0;
    while i < 3 {
        let late: u32;
        let constant = 2000;
        black_box(constant);
        late = 2100 + i;
        black_box(late);
        i += 1;
    }
    i
}

// The loop's first instructions are in none of these blocks.
#[inline(never)]
fn before_the_loop(n: u32) -> u32 {
    let before = 3000 + n;
    let later: u32;
    black_box(n);
    later = 3100 + n;
    for round in 0..3u32 {
        let own = 3200 + round;
        black_box(own);
    }
    before + later
}

#[inline(never)]
fn nested() -> u32 {
    let mut sum = 0;
    for outer in 0..2u32 {
        let mine: u32;
        black_box(outer);
        mine = 4000 + outer;
        for inner in 0..3u32 {
            let late: u32;
            black_box(inner);
            if inner == 1 {
                continue;
            }
            late = 4100 + outer * 10 + inner;
            sum += late;
        }
        let end: u32;
        black_box(mine);
        end = 4200 + outer;
        sum += end;
    }
    sum
}

// A loop of the compiler's stores each element: before the array's block begins,
// or inside it for `filled`.
#[inline(never)]
fn arrays() -> u32 {
    let once = [5000u32; 3];
    black_box(&once);
    for round in 0..2u32 {
        let mut row = [5100 + round; 3];
        black_box(&row);
        row[1] = 5200 + round;
        black_box(&row);
        let filled: [u32; 3];
        black_box(round);
        filled = [5300 + round; 3];
        black_box(&filled);
    }
    once[2]
}

#[inline(never)]
fn arms() -> u32 {
    let mut state = 0;
    while state < 3 {
        let next = match black_box(state) {
            0 => {
                let one = 6000;
                black_box(one);
                1
            }
            1 => {
                let two = 6100;
                black_box(two);
                2
            }
            _ => {
                let many: u32;
                black_box(state);
                many = 6200 + state;
                black_box(many);
                3
            }
        };
        state = next;
    }
    state
}

#[inline(never)]
fn call(a: u32) -> u32 {
    black_box(a)
}

#[inline(never)]
fn take(a: &[u32; 4]) -> u32 {
    black_box(a)[1]
}

// An optimizing compiler writes the loop's body three times, without a jump.
#[inline(never)]
fn unrolled() -> u32 {
    let mut sum = 0;
    for round in 0..3u32 {
        let late: [u32; 4];
        sum += call(round);
        sum += call(7);
        late = [7000 + round, 7010 + round, 7020, 7030];
        sum += take(&late);
    }
    sum
}
