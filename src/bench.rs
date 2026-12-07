//! M6 benchmark (`cargo build --release --features bench`): what does a context switch
//! cost in CPU cycles?
//!
//! Timer3 runs straight off the 16 MHz clock (no prescaler), so its counter is a
//! cycle counter that wraps every 4.096 ms. `pinger` and `ponger` share priority 1 and
//! do nothing but yield to each other, so one `yield_now()` round trip in `pinger` is
//! two context switches plus `ponger`'s loop. The cost of reading the counter itself
//! is measured first and subtracted.
//!
//! A tick interrupt lands in roughly one round in twenty and inflates it, so `min` is
//! the clean number and `max` shows the tick's cost on top. The output format is
//! parsed by `tools/hil.py`; keep them in sync.

use crate::sched;
use crate::uart::Uart0;
use arduino_hal::pac::TC3;
use arduino_hal::prelude::*;
use avr_device::interrupt;

const ROUNDS: u32 = 1000;

static mut SERIAL: Option<Uart0> = None;

/// SAFETY: call once, before interrupts are enabled.
pub unsafe fn spawn(serial: Uart0, tc3: TC3) {
    // Normal mode, clock = F_CPU / 1: a free-running 16-bit cycle counter.
    tc3.tccr3a().write(|w| unsafe { w.bits(0) });
    tc3.tccr3b().write(|w| w.cs3().direct());
    unsafe {
        SERIAL = Some(serial);
        sched::spawn(sched::IDLE, 0, sched::idle);
        sched::spawn(1, 1, pinger);
        sched::spawn(2, 1, ponger);
    }
}

fn cycles() -> u16 {
    // SAFETY: read-only access to the counter `spawn` started. The 16-bit read goes
    // through the shared TEMP register, hence interrupts off.
    interrupt::free(|_| unsafe { TC3::steal() }.tcnt3().read().bits())
}

extern "C" fn pinger() -> ! {
    // SAFETY: only this task ever takes SERIAL.
    let mut serial = unsafe { (*&raw mut SERIAL).take() }.unwrap();
    let overhead = {
        let a = cycles();
        cycles().wrapping_sub(a)
    };
    loop {
        let (mut min, mut max, mut total) = (u16::MAX, 0u16, 0u32);
        for _ in 0..ROUNDS {
            let start = cycles();
            sched::yield_now();
            let round = cycles().wrapping_sub(start).saturating_sub(overhead);
            min = min.min(round);
            max = max.max(round);
            total += round as u32;
        }
        ufmt::uwriteln!(
            &mut serial,
            "bench: yield round trip min {} avg {} max {} cycles over {} rounds (timer read {} cycles)",
            min,
            total / ROUNDS,
            max,
            ROUNDS,
            overhead
        )
        .unwrap_infallible();
        #[cfg(feature = "bench-detail")]
        {
            // SAFETY: plain reads; interrupts off so a tick can't update them mid-read.
            let (next_task, pick) =
                interrupt::free(|_| unsafe { (sched::detail::NEXT_TASK, sched::detail::PICK) });
            ufmt::uwriteln!(
                &mut serial,
                "bench: next_task min {} cycles, of which pick min {} (each incl. one timer read)",
                next_task,
                pick
            )
            .unwrap_infallible();
        }
    }
}

extern "C" fn ponger() -> ! {
    loop {
        sched::yield_now();
    }
}
