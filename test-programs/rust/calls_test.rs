#![no_std]
#![no_main]

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[polkavm_derive::polkavm_export]
extern "C" fn main() -> u32 {
    countdown(3)
}

static NEXT: fn(u32) -> u32 = countdown;

// Counts down to zero, calling itself through a function pointer: an
// indirect call, as compiled code makes through `dyn` and `fn` values.
#[inline(never)]
fn countdown(n: u32) -> u32 {
    if n == 0 {
        return 0;
    }
    let next = core::hint::black_box(NEXT);
    next(n - 1) + 1
}
