//! `--features watchdog`: a watched task that stops checking in when told to, so hil can
//! check that the task watchdog notices and restarts the board (`tools/hil.py --mode
//! watchdog`).
//!
//! `worker` asks to be watched with a 200 ms period and checks in every 50 ms. After eight
//! check-ins it pauses for 400 ms, twice its period, unwatched for the pause: that must not
//! restart the board. Then, once `listener` has received an `h` on the serial port, it says
//! so and waits for a notification nobody sends. The watchdog notices the missed check-in at
//! its next look after the deadline, notes it and restarts the board; the next boot prints
//! the note (main.rs) and runs as before. Hanging only on the key keeps it to one restart:
//! hil sends the `h` once, and a hang on every boot would restart the board for as long as
//! it ran.

use crate::{sched, tick, uart, uart::Uart0, watchdog};
use arduino_hal::prelude::*;

static mut SERIAL: Option<Uart0> = None;
/// Set by `listener` once the `h` arrives, read by `worker`. One byte, so a volatile read
/// or write can't be split by a switch.
static mut HANG: bool = false;

/// The longest `worker` may go without checking in.
const PERIOD: u32 = 200;
/// How often it checks in.
const EVERY: u32 = 50;
/// Its one pause, unwatched.
const PAUSE: u32 = 400;

/// SAFETY: call once, before interrupts are enabled.
pub unsafe fn spawn(serial: Uart0) {
    unsafe {
        SERIAL = Some(serial);
        sched::spawn(sched::IDLE, 0, sched::idle);
        sched::spawn(1, 2, worker);
        sched::spawn(2, 1, listener);
    }
}

extern "C" fn worker() -> ! {
    // SAFETY: only this task ever takes SERIAL.
    let mut serial = unsafe { (*&raw mut SERIAL).take() }.unwrap();
    watchdog::watch(PERIOD);
    let mut next = tick::now();
    let mut rounds: u32 = 0;
    loop {
        next = next.wrapping_add(EVERY);
        sched::sleep_until(next);
        watchdog::check_in();
        rounds += 1;
        // SAFETY: a one-byte read; only `listener` writes it.
        if unsafe { (&raw const HANG).read_volatile() } {
            ufmt::uwriteln!(serial, "watchdog test: worker stops checking in at t={} ms", tick::now())
                .unwrap_infallible();
            sched::notify_wait(1); // nobody notifies it: waits for good
        }
        if rounds % 4 == 0 {
            ufmt::uwriteln!(serial, "watchdog test: worker checked in {} times, t={} ms", rounds, tick::now())
                .unwrap_infallible();
        }
        if rounds == 8 {
            watchdog::unwatch();
            sched::sleep_until(next.wrapping_add(PAUSE));
            watchdog::watch(PERIOD);
            next = tick::now();
            ufmt::uwriteln!(serial, "watchdog test: worker paused {} ms unwatched, t={} ms", PAUSE, next)
                .unwrap_infallible();
        }
    }
}

extern "C" fn listener() -> ! {
    loop {
        if uart::read_byte() == b'h' {
            // SAFETY: a one-byte write; only this task writes it.
            unsafe { (&raw mut HANG).write_volatile(true) };
        }
    }
}
