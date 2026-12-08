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
//! high wakes while low holds the lock, so it has to wait. Rounds take turns between
//! four kinds:
//!
//! - even rounds, a `Semaphore` with count 1. It has no owner, so nothing raises low:
//!   medium wakes at t0 + 2, outranks low and runs its 20 ms while high, the most
//!   important task, waits for it. That is priority inversion: high waits about 22 ms,
//!   and the more work medium has, the longer.
//! - odd rounds, a `Mutex`. high's wait raises low to priority 3, so medium can't
//!   preempt it: low finishes its 3 ms and hands the lock to high, a wait of about
//!   2 ms that depends only on low's critical section. medium runs after high.
//! - the semaphore again, but high gives up after 1 ms (`take_timeout`): at t0 + 2,
//!   when medium wakes too.
//! - the mutex with the same 1 ms timeout (`lock_timeout`). While high waits, low runs
//!   at 3; when high gives up at t0 + 2, low must drop back to 1 at once, or medium (and
//!   anything else above 1) would still be kept waiting by a lock nobody wants any more.
//!   high reads low's priority right after it gives up and reports it.
//!
//! "Work" burns CPU cycles (`work_loops`), so a task that is preempted takes longer to
//! finish it; waiting for the clock wouldn't show that. high times its wait with
//! `tick::stamp` (4 µs steps), low records the priority it ran at, and high prints all
//! of it every 12 rounds. The line format is parsed by `tools/hil.py`; keep them in sync. The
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
/// Three rounds of each kind per line: a line every 1.2 s.
const ROUNDS_PER_LINE: u32 = 12;
const KINDS: u32 = 4;
/// How long high waits in the timeout rounds before it gives up.
const TIMEOUT_MS: u32 = 1;
const LOW: usize = 1;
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
        sched::spawn(LOW, 1, low);
        sched::spawn(2, 2, medium);
        sched::spawn(3, 3, high);
    }
}

/// 0: semaphore, 1: mutex, 2: semaphore with a timeout, 3: mutex with a timeout.
fn kind(round: u32) -> usize {
    (round % KINDS) as usize
}

fn uses_mutex(round: u32) -> bool {
    kind(round) % 2 == 1
}

/// high's side of the timeout rounds: false if it gave up after TIMEOUT_MS. Kept out
/// of `high`: inlined, its two wait loops grew high's stack frame past the 63 bytes an
/// AVR load can reach from the frame pointer in one instruction, and that made every
/// round's measured path 2.7 us slower, the old kinds' too.
#[inline(never)]
fn acquire_within_timeout(round: u32) -> bool {
    if uses_mutex(round) {
        MUTEX.lock_timeout(TIMEOUT_MS)
    } else {
        SEMAPHORE.take_timeout(TIMEOUT_MS)
    }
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
    // Indexed by `kind`.
    let mut waits = [Range::EMPTY; KINDS as usize];
    let mut low_prio = [0u8; KINDS as usize];
    let mut gave_up = [0u8; KINDS as usize];
    let mut round = 0;
    loop {
        sched::sleep_until(FIRST + round * PERIOD + 1);
        let asked = tick::stamp();
        let got = if kind(round) >= 2 {
            acquire_within_timeout(round)
        } else {
            acquire(round);
            true
        };
        let waited = tick::elapsed_us(asked);
        let k = kind(round);
        if got {
            work_loops(LOOPS_PER_MS / 5);
            release(round);
            // low released the lock to us, so it has recorded its priority this round.
            low_prio[k] = interrupt::free(|cs| LOW_PRIO.borrow(cs).get());
        } else {
            // low still holds the lock and won't record anything for 20 ms: read the
            // priority it runs at now, just after we stopped waiting.
            low_prio[k] = sched::task_info(LOW).0;
            gave_up[k] += 1;
        }
        waits[k].add(waited);
        round += 1;
        if round % ROUNDS_PER_LINE == 0 {
            let each = ROUNDS_PER_LINE / KINDS;
            ufmt::uwriteln!(
                &mut serial,
                // One literal: ufmt's macro keeps the indentation after a `\` line break.
                "inversion: semaphore wait {}-{} us (low at prio {}), mutex wait {}-{} us (low at prio {}), {} rounds each; {} ms timeouts: semaphore gave up {}/{} after {}-{} us, mutex gave up {}/{} after {}-{} us (low then at prio {})",
                waits[0].min,
                waits[0].max,
                low_prio[0],
                waits[1].min,
                waits[1].max,
                low_prio[1],
                each,
                TIMEOUT_MS,
                gave_up[2],
                each,
                waits[2].min,
                waits[2].max,
                gave_up[3],
                each,
                waits[3].min,
                waits[3].max,
                low_prio[3]
            )
            .unwrap_infallible();
            waits = [Range::EMPTY; KINDS as usize];
            gave_up = [0; KINDS as usize];
        }
    }
}
