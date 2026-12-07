//! Debug pins on port A for the logic analyser.
//!
//!   D22 (PA0)        toggles on every tick interrupt: 1 ms apart, or longer while the
//!                    idle task has stretched the period (tickless idle, tick.rs)
//!   D23–D25 (PA1–3)  the running task's ID in binary, updated on every switch
//!   D26 (PA4)        high while the CPU is awake: the tick and UART vectors raise it
//!                    first thing (sched.rs, uart.rs), the idle task lowers it right
//!                    before `sleep` (sched.rs)
//!
//! In the `bench-preempt` build D25 belongs to the two benchmark tasks instead: each
//! one drives it from its own loop (`mark`), so a D25 edge shows the moment the next
//! task's code is actually running again, not just when the scheduler chose it.
//!
//! The scheduler-side functions must be called with interrupts off: the scheduler and
//! the tick ISR are the only callers, and both run that way.

use arduino_hal::pac::PORTA;

pub fn init(porta: PORTA) {
    porta.ddra().modify(|_, w| {
        w.pa0().set_bit().pa1().set_bit().pa2().set_bit().pa3().set_bit().pa4().set_bit()
    });
    // Awake from reset.
    porta.porta().modify(|_, w| w.pa4().set_bit());
}

pub fn toggle_tick() {
    // SAFETY: `init` consumed PORTA; the callers serialise access by running with
    // interrupts off. A 1 written to PINA0 flips only PA0.
    unsafe { PORTA::steal() }.pina().write(|w| w.pa0().set_bit());
}

pub fn show_task(id: usize) {
    // SAFETY: as above; read-modify-write is safe because nothing can interleave.
    unsafe { PORTA::steal() }.porta().modify(|_, w| {
        let w = w.pa1().bit(id & 1 != 0).pa2().bit(id & 2 != 0);
        if cfg!(feature = "bench-preempt") { w } else { w.pa3().bit(id & 4 != 0) }
    });
}

/// `bench-preempt`: drive D25 high or low from a task, with interrupts on.
///
/// SBI and CBI change one bit of PORTA (I/O address 0x02) in a single instruction. A
/// read-modify-write through the PAC could be interrupted between its read and its
/// write, and the write would then undo the tick ISR's toggle of D22.
#[cfg(feature = "bench-preempt")]
#[inline(always)]
pub fn mark(high: bool) {
    // SAFETY: touches only PA3, which no other code writes in this build.
    unsafe {
        if high {
            core::arch::asm!("sbi 0x02, 3");
        } else {
            core::arch::asm!("cbi 0x02, 3");
        }
    }
}
