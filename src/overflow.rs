//! `--features overflow`: a task that overruns its stack on purpose, so hil can check
//! that the guard check catches it (`tools/hil.py --mode overflow`).
//!
//! `diver` recurses one level deeper every round. A level of `dive` is just the 3-byte
//! return address its `call` pushes (checked in the disassembly), one byte less than the
//! guard, so the first round that reaches the guard writes guard bytes and nothing past
//! them. After each dive the task prints how deep its stack has been, then sleeps, and
//! the switch away from it is where `sched` checks the guard. The run ends with the
//! report and a halted board.

use crate::sched;
use crate::{tick, uart::Uart0};
use arduino_hal::prelude::*;
use core::arch::asm;

static mut SERIAL: Option<Uart0> = None;

/// The first dive's depth: well short of the guard, so the run takes about a second
/// rather than ten.
const FIRST: u8 = 60;

/// SAFETY: call once, before interrupts are enabled.
pub unsafe fn spawn(serial: Uart0) {
    unsafe {
        SERIAL = Some(serial);
        sched::spawn(sched::IDLE, 0, sched::idle);
        sched::spawn(1, 1, diver);
    }
}

extern "C" fn diver() -> ! {
    // SAFETY: only this task ever takes SERIAL.
    let mut serial = unsafe { (*&raw mut SERIAL).take() }.unwrap();
    let mut deadline = tick::now();
    let mut levels = FIRST;
    loop {
        // Right after the tick that ends the sleep: the dive (well under 1 ms) is over
        // before the next one, so no interrupt frame lands on top of it.
        deadline = deadline.wrapping_add(20);
        sched::sleep_until(deadline);
        dive(levels);
        ufmt::uwriteln!(serial, "overflow test: {} levels deep, stack {} B", levels, sched::stack_used(1))
            .unwrap_infallible();
        levels += 1;
    }
}

/// Calls itself `levels` times. The `inc` after each call keeps the compiler from
/// turning the recursion into a loop, without giving the function a register to save.
#[inline(never)]
extern "C" fn dive(levels: u8) -> u8 {
    if levels == 0 {
        return 0;
    }
    let mut depth = dive(levels - 1);
    // SAFETY: arithmetic on a register.
    unsafe { asm!("inc {d}", d = inout(reg) depth, options(pure, nomem, nostack)) };
    depth
}
