//! Priority inversion, and priority inheritance fixing it (`--features inversion`).
//!
//! Three tasks share a lock. Every 100 ms, with t0 the start of the period:
//!
//! | id | task   | prio | does                                                     |
//! |----|--------|------|----------------------------------------------------------|
//! | 1  | low    | 1    | at t0: takes the lock, 3 ms of work, releases it         |
//! | 2  | medium | 2    | at t0 + 2 ms: 20 ms of work, no lock                     |
//! | 3  | high   | 3    | at t0 + 1 ms: takes the lock, 0.2 ms of work, releases it |
//!
//! high wakes while low holds the lock, so it has to wait. Rounds alternate between two
//! locks:
//!
//! - even rounds, a `Semaphore` with count 1. It has no owner, so nothing raises low:
//!   medium wakes at t0 + 2, outranks low and runs its 20 ms while high, the most
//!   important task, waits for it. That is priority inversion: high waits about 22 ms,
//!   and the more work medium has, the longer.
//! - odd rounds, a `Mutex`. high's wait raises low to priority 3, so medium can't
//!   preempt it: low finishes its 3 ms and hands the lock to high, a wait of about
//!   2 ms that depends only on low's critical section. medium runs after high.
//!
//! "Work" burns CPU cycles (`work_loops`), so a task that is preempted takes longer to
//! finish it; waiting for the clock wouldn't show that. high times its wait with
//! `tick::stamp` (4 µs steps), low records the priority it ran at, and high prints both
//! every 10 rounds. The line format is parsed by `tools/hil.py`; keep them in sync. The
//! task IDs are on D23–D25 as in the demo (`tools/la.py analyze --inversion`).

use crate::sched::{self, Mutex, Semaphore};
use crate::tick;
use crate::uart::Uart0;
use arduino_hal::prelude::*;
use avr_device::interrupt;
use core::arch::asm;
use core::cell::Cell;

const PERIOD: u32 = 100;
/// The first period starts 1 s after boot, once the banner is out.
const FIRST: u32 = 1000;
const ROUNDS_PER_LINE: u32 = 10;
/// `work_loops` passes per millisecond: 4 cycles each at 16 MHz.
const LOOPS_PER_MS: u16 = 4000;

static SEMAPHORE: Semaphore = Semaphore::new(1);
static MUTEX: Mutex = Mutex::new();
/// The priority low ran at just before it released the lock in the latest round.
static LOW_PRIO: interrupt::Mutex<Cell<u8>> = interrupt::Mutex::new(Cell::new(0));
static mut SERIAL: Option<Uart0> = None;

/// SAFETY: call once, before interrupts are enabled.
pub unsafe fn spawn(serial: Uart0) {
    unsafe {
        SERIAL = Some(serial);
        sched::spawn(sched::IDLE, 0, sched::idle);
        sched::spawn(1, 1, low);
        sched::spawn(2, 2, medium);
        sched::spawn(3, 3, high);
    }
}

fn uses_mutex(round: u32) -> bool {
    round % 2 == 1
}

fn acquire(round: u32) {
    if uses_mutex(round) {
        MUTEX.lock()
    } else {
        SEMAPHORE.take()
    }
}

fn release(round: u32) {
    if uses_mutex(round) {
        MUTEX.unlock()
    } else {
        SEMAPHORE.give()
    }
}

/// Burns CPU time: `n` passes of `sbiw` (2 cycles) + `brne` taken (2 cycles), so
/// 0.25 µs each at 16 MHz. `n` must not be 0.
fn work_loops(n: u16) {
    // SAFETY: only counts a register pair down; touches no memory.
    unsafe { asm!("1: sbiw {n}, 1", "brne 1b", n = inout(reg_iw) n => _) }
}

fn work_ms(ms: u16) {
    for _ in 0..ms {
        work_loops(LOOPS_PER_MS);
    }
}

extern "C" fn low() -> ! {
    let mut round = 0;
    loop {
        sched::sleep_until(FIRST + round * PERIOD);
        acquire(round);
        work_ms(3);
        let prio = sched::task_info(sched::current()).0;
        interrupt::free(|cs| LOW_PRIO.borrow(cs).set(prio));
        release(round);
        round += 1;
    }
}

extern "C" fn medium() -> ! {
    let mut round = 0;
    loop {
        sched::sleep_until(FIRST + round * PERIOD + 2);
        work_ms(20);
        round += 1;
    }
}

/// Shortest and longest wait, in µs.
#[derive(Clone, Copy)]
struct Range {
    min: u32,
    max: u32,
}

impl Range {
    const EMPTY: Range = Range { min: u32::MAX, max: 0 };

    fn add(&mut self, us: u32) {
        self.min = self.min.min(us);
        self.max = self.max.max(us);
    }
}

extern "C" fn high() -> ! {
    // SAFETY: only this task ever takes SERIAL.
    let mut serial = unsafe { (*&raw mut SERIAL).take() }.unwrap();
    // Index 0: semaphore rounds, 1: mutex rounds.
    let mut waits = [Range::EMPTY; 2];
    let mut low_prio = [0u8; 2];
    let mut round = 0;
    loop {
        sched::sleep_until(FIRST + round * PERIOD + 1);
        let asked = tick::stamp();
        acquire(round);
        let waited = tick::elapsed_us(asked);
        work_loops(LOOPS_PER_MS / 5);
        release(round);

        let k = uses_mutex(round) as usize;
        waits[k].add(waited);
        low_prio[k] = interrupt::free(|cs| LOW_PRIO.borrow(cs).get());
        round += 1;
        if round % ROUNDS_PER_LINE == 0 {
            ufmt::uwriteln!(
                &mut serial,
                "inversion: semaphore wait {}-{} us (low at prio {}), mutex wait {}-{} us (low at prio {}), {} rounds each",
                waits[0].min,
                waits[0].max,
                low_prio[0],
                waits[1].min,
                waits[1].max,
                low_prio[1],
                ROUNDS_PER_LINE / 2
            )
            .unwrap_infallible();
            waits = [Range::EMPTY; 2];
        }
    }
}
