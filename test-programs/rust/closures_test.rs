#![no_std]
#![no_main]

use core::hint::black_box;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[polkavm_derive::polkavm_export]
extern "C" fn main() -> u32 {
    plain(1)
        ^ by_reference(1)
        ^ by_value(1)
        ^ moved_out(1)
        ^ changed(1)
        ^ nested(1)
        ^ iterated(1)
        ^ fields(1)
}

#[inline(never)]
fn show(number: u32) -> u32 {
    black_box(number)
}

// No closure, in a file with closures.
#[inline(never)]
fn plain(n: u32) -> u32 {
    let simple = 1000 + n;
    show(simple);
    simple
}

// The closure has the addresses of both, one behind the other.
#[inline(never)]
fn by_reference(n: u32) -> u32 {
    let base = 2000 + n;
    let factor = 3;
    let work = |by: u32| {
        let inside = base + by * factor;
        show(inside);
        inside
    };
    work(1) + work(2)
}

// The closure has both numbers.
#[inline(never)]
fn by_value(n: u32) -> u32 {
    let base = 3000 + n;
    let factor = 4;
    let work = move |by: u32| {
        let inside = base + by * factor;
        show(inside);
        inside
    };
    work(1) + work(2)
}

pub struct Owned(u32);

#[inline(never)]
fn used_up(owned: Owned) -> u32 {
    show(owned.0)
}

// The closure is used up by its call, which has it in its own frame.
#[inline(never)]
fn moved_out(n: u32) -> u32 {
    let base = 4000 + n;
    let owned = Owned(4100 + n);
    let work = move |by: u32| {
        let inside = base + by;
        show(inside);
        inside + used_up(owned)
    };
    work(1)
}

#[inline(never)]
fn changed(n: u32) -> u32 {
    let step = 5 + n;
    let mut total = 5000;
    let mut add = |by: u32| {
        total += by * step;
        show(total);
    };
    add(1);
    add(2);
    total
}

#[inline(never)]
fn nested(n: u32) -> u32 {
    let base = 6000 + n;
    let factor = 7;
    let outer = |by: u32| {
        let middle = base + by;
        let inner = |more: u32| {
            let inside = middle + factor * more + base;
            show(inside);
            inside
        };
        inner(1) + inner(2)
    };
    outer(1)
}

#[inline(never)]
fn iterated(n: u32) -> u32 {
    let base = 7000 + n;
    let factor = 8;
    (0..3u32)
        .map(|i| {
            let mapped = base + i * factor;
            show(mapped);
            mapped
        })
        .filter(|kept| {
            let limit = base + factor;
            show(*kept) != limit
        })
        .sum()
}

pub struct Pair {
    left: u32,
    right: u32,
}

#[inline(never)]
fn fields(n: u32) -> u32 {
    let pair = Pair {
        left: 8000 + n,
        right: 8100 + n,
    };
    let work = |by: u32| {
        let inside = pair.left + pair.right + by;
        show(inside);
        inside
    };
    work(1)
}
