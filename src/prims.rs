//! Task notifications, event groups and software timers on the board (`--features
//! prims`). The kernel's host tests cover what each one decides; this image checks the
//! firmware around them: that a wake switches at once, that timeouts end on time, and
//! that the timer daemon runs its callbacks when it should.
//!
//! | id | task   | prio | does                                                   |
//! |----|--------|------|--------------------------------------------------------|
//! | 1  | driver | 1    | runs the rounds below and prints what came of them     |
//! | 2  | b      | 2    | waits for any of EV_B in GROUP                         |
//! | 3  | a      | 3    | waits on its notifications, SEMAPHORE, then GROUP      |
//! | 4  | timers | 4    | the timer daemon, above everything so it is late only  |
//! |    |        |      | by the kernel's own work                               |
//!
//! Each round, `driver`:
//!
//! - notifies `a` with a bit it doesn't wait for (it must stay blocked), then with the
//!   one it waits for (`a` outranks it, so `a` must have run by the time `notify`
//!   returns). `a` then waits for the first bit, which it must find still set. `driver`
//!   times `a`'s wake-up, and a semaphore `give` to `a` the same way, to compare. Then
//!   it waits 20 ms for a notification that never comes.
//! - sets EV_A1 in GROUP (wakes nobody: `a` waits for all of EV_A, `b` for EV_B), then
//!   EV_B, which completes both waits: `a` and then `b` must run before `set` returns,
//!   both seeing EV_A, and `a`'s clear-on-exit leaves the group empty. Then it waits
//!   20 ms for a bit nobody sets.
//! - runs TICK, a 10 ms auto-reload timer, for exactly 100 periods (waking on the tick
//!   of the 100th, which the higher-priority daemon handles first) and stops it; times a
//!   50 ms one-shot; and starts a 1 s one-shot, then a 15 ms one while the daemon sleeps
//!   until the first, which only fires on time if `start` woke the daemon.
//!
//! and prints three lines, parsed by `tools/hil.py`; keep them in sync. The 300-odd
//! bytes also overfill the UART's 128-byte buffer, so `driver` waits for room through
//! the transmit interrupt's `notify_from_isr` every round.

use crate::sched::{self, event, EventGroup, Semaphore};
use crate::tick::{self, Stamp};
use crate::timers::{self, Timer};
use crate::uart::Uart0;
use arduino_hal::prelude::*;
use avr_device::interrupt;
use core::cell::Cell;

const B: usize = 2;
const A: usize = 3;

/// `a`'s notification bits: the one `driver` wakes it with, and one it sends first that
/// `a` doesn't wait for.
const N_WAKE: u32 = 1 << 0;
const N_OTHER: u32 = 1 << 1;
/// A bit nobody sends, for the timeout.
const N_NEVER: u32 = 1 << 2;
const EV_A1: u32 = 1 << 0;
const EV_B: u32 = 1 << 1;
const EV_A: u32 = EV_A1 | EV_B;
const EV_NEVER: u32 = 1 << 3;
const TIMEOUT_MS: u32 = 20;

static SEMAPHORE: Semaphore = Semaphore::new(0);
static GROUP: EventGroup = EventGroup::new();
static mut SERIAL: Option<Uart0> = None;

/// A value tasks hand each other; every access is a short critical section.
struct Shared<T: Copy>(interrupt::Mutex<Cell<T>>);

impl<T: Copy> Shared<T> {
    const fn new(v: T) -> Self {
        Shared(interrupt::Mutex::new(Cell::new(v)))
    }
    fn get(&self) -> T {
        interrupt::free(|cs| self.0.borrow(cs).get())
    }
    fn set(&self, v: T) {
        interrupt::free(|cs| self.0.borrow(cs).set(v))
    }
}

/// When `driver` sent the wake-up `a` times.
static SENT: Shared<Option<Stamp>> = Shared::new(None);
/// How long after SENT `a` ran.
static WOKE_US: Shared<u32> = Shared::new(0);
/// How many times `a` has come out of a wait, and whether it found N_OTHER still set.
static A_RUNS: Shared<u8> = Shared::new(0);
static KEPT: Shared<bool> = Shared::new(false);
/// Who came out of a GROUP wait, in order (ids, two at most), and with which bits.
static ORDER: Shared<[u8; 2]> = Shared::new([0; 2]);
static GOT: Shared<[u32; 2]> = Shared::new([0; 2]);

/// TICK's runs, its first expiry, and the most it was late on any of them.
static TICKS: Shared<u32> = Shared::new(0);
static TICK_FIRST: Shared<u32> = Shared::new(0);
static TICK_LATE_US: Shared<u32> = Shared::new(0);
/// The one-shots: when started, and how many times each has run and after how long.
static STARTED: Shared<Option<Stamp>> = Shared::new(None);
static ONCE_RUNS: Shared<u8> = Shared::new(0);
static ONCE_US: Shared<u32> = Shared::new(0);
static NEAR_RUNS: Shared<u8> = Shared::new(0);
static NEAR_US: Shared<u32> = Shared::new(0);
static FAR_RUNS: Shared<u8> = Shared::new(0);

static TICK: Timer = Timer::new(0, on_tick);
static ONCE: Timer = Timer::new(1, || on_one_shot(&ONCE_RUNS, &ONCE_US));
static NEAR: Timer = Timer::new(2, || on_one_shot(&NEAR_RUNS, &NEAR_US));
static FAR: Timer = Timer::new(3, || FAR_RUNS.set(FAR_RUNS.get() + 1));

/// SAFETY: call once, before interrupts are enabled.
pub unsafe fn spawn(serial: Uart0) {
    unsafe {
        SERIAL = Some(serial);
        sched::spawn(sched::IDLE, 0, sched::idle);
        sched::spawn(1, 1, driver);
        sched::spawn(B, 2, b);
        sched::spawn(A, 3, a);
        timers::spawn(4, 4);
    }
}

fn on_tick() {
    let runs = TICKS.get();
    let due = TICK_FIRST.get().wrapping_add(10 * runs);
    let late = tick::elapsed_us(Stamp::of_tick(due));
    TICK_LATE_US.set(TICK_LATE_US.get().max(late));
    TICKS.set(runs + 1);
}

fn on_one_shot(runs: &Shared<u8>, us: &Shared<u32>) {
    runs.set(runs.get() + 1);
    us.set(STARTED.get().map_or(0, tick::elapsed_us));
}

fn woke() {
    WOKE_US.set(SENT.get().map_or(0, tick::elapsed_us));
    A_RUNS.set(A_RUNS.get() + 1);
}

fn arrived(who: usize, bits: u32) {
    let (mut order, mut got) = (ORDER.get(), GOT.get());
    let i = if order[0] == 0 { 0 } else { 1 };
    order[i] = who as u8;
    got[i] = bits;
    ORDER.set(order);
    GOT.set(got);
}

extern "C" fn a() -> ! {
    loop {
        sched::notify_wait(N_WAKE);
        woke();
        KEPT.set(sched::notify_wait(N_OTHER) == N_OTHER); // set already: returns at once
        SEMAPHORE.take();
        woke();
        arrived(A, GROUP.wait(EV_A, event::ALL | event::CLEAR));
    }
}

extern "C" fn b() -> ! {
    loop {
        arrived(B, GROUP.wait(EV_B, 0));
    }
}

fn yes(ok: bool) -> &'static str {
    if ok { "yes" } else { "no" }
}

/// `driver`'s notification part: (switched at once, other bit kept, notify wake µs,
/// semaphore wake µs, timeout µs).
#[inline(never)]
fn notifications() -> (bool, bool, u32, u32, u32) {
    let runs = A_RUNS.get();
    sched::notify(A, N_OTHER);
    let ignored = A_RUNS.get() == runs;
    SENT.set(Some(tick::stamp()));
    sched::notify(A, N_WAKE);
    let at_once = ignored && A_RUNS.get() == runs + 1;
    let notify_us = WOKE_US.get();
    SENT.set(Some(tick::stamp()));
    SEMAPHORE.give();
    let semaphore_us = WOKE_US.get();
    let start = tick::stamp();
    let timed_out = sched::notify_wait_timeout(N_NEVER, TIMEOUT_MS).is_none();
    let waited = tick::elapsed_us(start);
    (at_once && A_RUNS.get() == runs + 2, KEPT.get(), notify_us, semaphore_us, if timed_out { waited } else { 0 })
}

/// `driver`'s event group part: (one set woke a then b, both got EV_A, group cleared,
/// timeout µs).
#[inline(never)]
fn events() -> (bool, bool, bool, u32) {
    ORDER.set([0; 2]);
    GROUP.set(EV_A1);
    let nobody = ORDER.get() == [0; 2];
    GROUP.set(EV_B);
    let order = ORDER.get();
    let got = GOT.get();
    let start = tick::stamp();
    let timed_out = GROUP.wait_timeout(EV_NEVER, 0, TIMEOUT_MS).is_none();
    let waited = tick::elapsed_us(start);
    (
        nobody && order == [A as u8, B as u8],
        got == [EV_A, EV_A],
        GROUP.bits() == 0,
        if timed_out { waited } else { 0 },
    )
}

/// `driver`'s timer part: (TICK's runs, worst lateness µs, stopped, one-shot ran once,
/// after µs, the earlier one-shot ran on time, after µs).
#[inline(never)]
fn software_timers() -> (u32, u32, bool, bool, u32, bool, u32) {
    TICKS.set(0);
    TICK_LATE_US.set(0);
    let first = tick::now().wrapping_add(10);
    TICK_FIRST.set(first);
    TICK.start_at(first, 10);
    sched::sleep_until(first.wrapping_add(990)); // the 100th expiry's tick
    TICK.stop();
    let runs = TICKS.get();
    sched::sleep_until(tick::now().wrapping_add(30));
    let stopped = TICKS.get() == runs;

    ONCE_RUNS.set(0);
    STARTED.set(Some(tick::stamp()));
    ONCE.start(50, 0);
    sched::sleep_until(tick::now().wrapping_add(80));
    let once_ok = ONCE_RUNS.get() == 1;

    NEAR_RUNS.set(0);
    FAR_RUNS.set(0);
    FAR.start(1000, 0);
    sched::sleep_until(tick::now().wrapping_add(2)); // the daemon now sleeps until `far`
    STARTED.set(Some(tick::stamp()));
    NEAR.start(15, 0);
    sched::sleep_until(tick::now().wrapping_add(30));
    FAR.stop();
    let near_ok = NEAR_RUNS.get() == 1 && FAR_RUNS.get() == 0;
    (runs, TICK_LATE_US.get(), stopped, once_ok, ONCE_US.get(), near_ok, NEAR_US.get())
}

extern "C" fn driver() -> ! {
    // SAFETY: only this task prints.
    let serial = unsafe { (*&raw mut SERIAL).as_mut() }.unwrap();
    sched::sleep_until(500); // let the banner out first
    loop {
        let (at_once, kept, notify_us, semaphore_us, n_timeout) = notifications();
        let (both, got, cleared, e_timeout) = events();
        let (runs, late, stopped, once, once_us, near, near_us) = software_timers();
        ufmt::uwriteln!(
            serial,
            "prims: notify switched at once {}, other bit kept {}, wake {} us (semaphore {} us), {} ms timeout after {} us",
            yes(at_once), yes(kept), notify_us, semaphore_us, TIMEOUT_MS, n_timeout
        )
        .unwrap_infallible();
        ufmt::uwriteln!(
            serial,
            "prims: events one set woke a then b {}, both got the bits {}, cleared on exit {}, {} ms timeout after {} us",
            yes(both), yes(got), yes(cleared), TIMEOUT_MS, e_timeout
        )
        .unwrap_infallible();
        ufmt::uwriteln!(
            serial,
            "prims: timers {} runs of 100, late max {} us, stopped {}; one-shot once {} after {} us; earlier start woke the daemon {} after {} us",
            runs, late, yes(stopped), yes(once), once_us, yes(near), near_us
        )
        .unwrap_infallible();
    }
}
