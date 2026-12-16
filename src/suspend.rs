//! `--features suspend`: a driver suspends, resumes and deletes the other tasks, and
//! checks what each did about it (`tools/hil.py --mode suspend`).
//!
//! | id | task    | prio | does                                                  |
//! |----|---------|------|-------------------------------------------------------|
//! | 1  | driver  | 2    | runs the rounds below and prints what came of them    |
//! | 2  | waiter  | 3    | on a notification: counts it, sleeps, suspends itself |
//! |    |         |      | or locks MUTEX, as told                               |
//! | 3  | busy    | 1    | counts in a loop and never waits                      |
//! | 4  | doomed  | 3    | deletes itself on its first notification              |
//! | 5  | blocked | 3    | waits on SEMAPHORE until driver deletes it            |
//! | 4, 5 | newcomer | 1 or 3 | created by driver in the slots above: counts its run |
//! |    |         |      | and deletes itself                                    |
//!
//! Each round, `driver`:
//!
//! - suspends `waiter` and notifies it: it must not run, although it outranks `driver`,
//!   until `resume`, and then before `resume` returns (the time that takes is printed).
//! - has it suspend itself: what follows that call must wait for `driver` to resume it.
//! - has it sleep 10 ms and suspends it at once. Resumed after 3 ms, it must still sleep
//!   to the end of the 10; resumed 10 ms late, it must run at once.
//! - suspends `busy` in the middle of its loop for 20 ms: its count must stand still, and
//!   go on after `resume`.
//! - locks MUTEX, has `waiter` lock it (which lends `driver` priority 3) and suspends
//!   `waiter`: the priority must drop back to 2, `unlock` must leave the mutex free and
//!   not hand it over, and `resume` must give it to `waiter`, which runs at once.
//! - in the first round only, has `doomed` delete itself and deletes `blocked`. From
//!   then on `resume` must not bring `doomed` back, and a `give` to SEMAPHORE must stay
//!   there, though `blocked` was waiting for it.
//! - creates two newcomers below its own priority: they must take the slots of `doomed`
//!   and `blocked`, with stacks that hold only their first frame, and a third `create`
//!   must find no slot. They must run once `driver` sleeps, and delete themselves. A
//!   newcomer above `driver` must then run before `create` returns, in slot 4 again.
//!
//! and prints seven lines, parsed by `tools/hil.py`; keep them in sync.

use crate::sched::{self, Mutex, Semaphore};
use crate::tick::{self, Stamp};
use crate::uart::Uart0;
use arduino_hal::prelude::*;
use avr_device::interrupt;
use core::cell::Cell;

const DRIVER: usize = 1;
const WAITER: usize = 2;
const BUSY: usize = 3;
const DOOMED: usize = 4;
const BLOCKED: usize = 5;

/// What `waiter` is told to do, as notification bits.
const COUNT: u32 = 1 << 0;
const SLEEP: u32 = 1 << 1;
const SELF: u32 = 1 << 2;
const LOCK: u32 = 1 << 3;

/// How long `waiter` sleeps when told to.
const NAP: u32 = 10;

static MUTEX: Mutex = Mutex::new();
static SEMAPHORE: Semaphore = Semaphore::new(0);
static mut SERIAL: Option<Uart0> = None;

struct Shared<T: Copy>(interrupt::Mutex<Cell<T>>);

impl<T: Copy> Shared<T> {
    const fn new(v: T) -> Self {
        Shared(interrupt::Mutex::new(Cell::new(v)))
    }

    fn get(&self) -> T {
        interrupt::free(|cs| self.0.borrow(cs).get())
    }

    fn set(&self, v: T) {
        interrupt::free(|cs| self.0.borrow(cs).set(v));
    }
}

/// How many times `waiter` has been told to do something and got to the end of it.
static DONE: Shared<u16> = Shared::new(0);
/// The tick `waiter` last woke from a sleep on.
static WOKE_AT: Shared<u32> = Shared::new(0);
/// When `driver` last called `resume`, and how long after that `waiter` ran.
static SENT: Shared<Option<Stamp>> = Shared::new(None);
static WOKE_US: Shared<u32> = Shared::new(0);
static BUSY_COUNT: Shared<u32> = Shared::new(0);
/// How often `doomed` and `blocked` got past the point they must not get past twice and
/// at all, respectively.
static DOOMED_RUNS: Shared<u8> = Shared::new(0);
static DOOMED_SURVIVED: Shared<bool> = Shared::new(false);
static BLOCKED_RAN: Shared<bool> = Shared::new(false);
/// Newcomers that have run this round.
static NEW_RUNS: Shared<u8> = Shared::new(0);

/// SAFETY: call once, before interrupts are enabled.
pub unsafe fn spawn(serial: Uart0) {
    unsafe {
        SERIAL = Some(serial);
        sched::spawn(sched::IDLE, 0, sched::idle);
        sched::spawn(DRIVER, 2, driver);
        sched::spawn(WAITER, 3, waiter);
        sched::spawn(BUSY, 1, busy);
        sched::spawn(DOOMED, 3, doomed);
        sched::spawn(BLOCKED, 3, blocked);
    }
}

extern "C" fn waiter() -> ! {
    loop {
        let bits = sched::notify_wait(COUNT | SLEEP | SELF | LOCK);
        WOKE_US.set(SENT.get().map_or(0, tick::elapsed_us));
        if bits & SLEEP != 0 {
            sched::sleep_until(tick::now().wrapping_add(NAP));
            WOKE_AT.set(tick::now());
        }
        if bits & SELF != 0 {
            sched::suspend(WAITER);
        }
        if bits & LOCK != 0 {
            MUTEX.lock();
            MUTEX.unlock();
        }
        DONE.set(DONE.get().wrapping_add(1));
    }
}

extern "C" fn busy() -> ! {
    loop {
        BUSY_COUNT.set(BUSY_COUNT.get().wrapping_add(1));
    }
}

extern "C" fn doomed() -> ! {
    loop {
        sched::notify_wait(COUNT);
        DOOMED_RUNS.set(DOOMED_RUNS.get().saturating_add(1));
        sched::delete(DOOMED);
        DOOMED_SURVIVED.set(true);
    }
}

extern "C" fn newcomer() -> ! {
    NEW_RUNS.set(NEW_RUNS.get() + 1);
    sched::delete(sched::current());
    unreachable!()
}

extern "C" fn blocked() -> ! {
    loop {
        SEMAPHORE.take();
        BLOCKED_RAN.set(true);
    }
}

fn sleep(ms: u32) {
    sched::sleep_until(tick::now().wrapping_add(ms));
}

fn yes(ok: bool) -> &'static str {
    if ok { "yes" } else { "no" }
}

/// (didn't run while suspended, ran before `resume` returned, µs from `resume` to it).
#[inline(never)]
fn notified() -> (bool, bool, u32) {
    let done = DONE.get();
    sched::suspend(WAITER);
    sched::notify(WAITER, COUNT);
    sleep(2);
    let waited = DONE.get() == done;
    SENT.set(Some(tick::stamp()));
    sched::resume(WAITER);
    let ran = DONE.get() == done.wrapping_add(1);
    let us = WOKE_US.get();
    SENT.set(None);
    (waited, ran, us)
}

/// Told to suspend itself, it stopped there, and went on once resumed.
#[inline(never)]
fn itself() -> bool {
    let done = DONE.get();
    sched::notify(WAITER, SELF);
    sleep(2);
    let stopped = DONE.get() == done;
    sched::resume(WAITER);
    stopped && DONE.get() == done.wrapping_add(1)
}

/// (resumed early it slept to the end, resumed late it ran at once).
#[inline(never)]
fn sleeping() -> (bool, bool) {
    // From a tick's start, so that no tick slips in between the calls below.
    sleep(1);
    let start = tick::now();
    let done = DONE.get();
    sched::notify(WAITER, SLEEP);
    sched::suspend(WAITER);
    sleep(3);
    sched::resume(WAITER);
    let still = DONE.get() == done;
    sleep(NAP);
    let early = still && DONE.get() == done.wrapping_add(1) && WOKE_AT.get() == start.wrapping_add(NAP);

    let done = DONE.get();
    sched::notify(WAITER, SLEEP);
    sched::suspend(WAITER);
    sleep(2 * NAP);
    let held = DONE.get() == done;
    let now = tick::now();
    sched::resume(WAITER);
    let late = held && DONE.get() == done.wrapping_add(1) && WOKE_AT.get() == now;
    (early, late)
}

/// (stood still while suspended, went on after).
#[inline(never)]
fn busy_task() -> (bool, bool) {
    sleep(2); // let it run
    sched::suspend(BUSY);
    let at = BUSY_COUNT.get();
    sleep(20);
    let stopped = BUSY_COUNT.get() == at;
    sched::resume(BUSY);
    sleep(2);
    (stopped, BUSY_COUNT.get() != at)
}

/// (suspending the waiter took its priority back, `unlock` passed it over, `resume`
/// handed it the mutex).
#[inline(never)]
fn mutex_waiter() -> (bool, bool, bool) {
    MUTEX.lock();
    let done = DONE.get();
    sched::notify(WAITER, LOCK);
    let lent = sched::task_info(DRIVER).0 == 3;
    sched::suspend(WAITER);
    let back = lent && sched::task_info(DRIVER).0 == 2;
    MUTEX.unlock();
    // Still free: `driver` can take it again and let it go, with `waiter` waiting.
    let free = MUTEX.lock_timeout(0);
    if free {
        MUTEX.unlock();
    }
    let passed = free && DONE.get() == done;
    sched::resume(WAITER);
    (back, passed, DONE.get() == done.wrapping_add(1))
}

/// (`doomed` is gone for good, a give stayed in the semaphore).
#[inline(never)]
fn deleted() -> (bool, bool) {
    sched::resume(DOOMED);
    sched::notify(DOOMED, COUNT);
    let gone = DOOMED_RUNS.get() == 1 && !DOOMED_SURVIVED.get();
    SEMAPHORE.give();
    let kept = SEMAPHORE.take_timeout(0) && !BLOCKED_RAN.get();
    (gone, kept)
}

/// (two newcomers took the deleted slots with fresh stacks, a third found none, they ran
/// at their priority, one above `driver` ran at once, how long the first `create` took).
#[inline(never)]
fn created() -> (bool, bool, bool, bool, u32) {
    NEW_RUNS.set(0);
    // Below `driver`: they wait for its sleep, so their stacks are as `create` left them.
    let start = tick::stamp();
    let a = sched::create(1, newcomer);
    let us = tick::elapsed_us(start);
    let b = sched::create(1, newcomer);
    let none = sched::create(1, newcomer).is_none();
    let fresh = a == Some(DOOMED)
        && b == Some(BLOCKED)
        && sched::stack_used(DOOMED) == sched::FRAME
        && sched::stack_used(BLOCKED) == sched::FRAME
        && NEW_RUNS.get() == 0;
    sleep(20); // they share 5 ms slices with `busy`
    let ran = NEW_RUNS.get() == 2;
    let c = sched::create(3, newcomer);
    let at_once = c == Some(DOOMED) && NEW_RUNS.get() == 3;
    (fresh, none, ran, at_once, us)
}

extern "C" fn driver() -> ! {
    // SAFETY: only this task prints.
    let serial = unsafe { (*&raw mut SERIAL).as_mut() }.unwrap();
    sleep(500); // let the banner out first
    sched::notify(DOOMED, COUNT); // it outranks us: it has deleted itself on return
    sched::delete(BLOCKED); // it has been waiting on SEMAPHORE since it started
    loop {
        let (waited, ran, us) = notified();
        let selfed = itself();
        let (early, late) = sleeping();
        let (stopped, on) = busy_task();
        let (back, passed, handed) = mutex_waiter();
        let (gone, kept) = deleted();
        let (fresh, none, later, at_once, create_us) = created();
        ufmt::uwriteln!(
            serial,
            "suspend: a notified task waited for resume {}, then ran at once {} after {} us",
            yes(waited), yes(ran), us
        )
        .unwrap_infallible();
        ufmt::uwriteln!(serial, "suspend: a task that suspended itself ran on only once resumed {}", yes(selfed))
            .unwrap_infallible();
        ufmt::uwriteln!(
            serial,
            "suspend: a sleep resumed early ran on time {}, one resumed late ran at once {}",
            yes(early), yes(late)
        )
        .unwrap_infallible();
        ufmt::uwriteln!(serial, "suspend: a busy task stopped dead {} and went on {}", yes(stopped), yes(on))
            .unwrap_infallible();
        ufmt::uwriteln!(
            serial,
            "suspend: a mutex waiter's lent priority was taken back {}, unlock passed it over {}, resume handed it over {}",
            yes(back), yes(passed), yes(handed)
        )
        .unwrap_infallible();
        ufmt::uwriteln!(
            serial,
            "suspend: a deleted task stayed gone {}, a give past a deleted waiter stayed in the semaphore {}",
            yes(gone), yes(kept)
        )
        .unwrap_infallible();
        ufmt::uwriteln!(
            serial,
            "suspend: new tasks took deleted tasks' slots with fresh stacks {}, a third found none {}, they ran at their priority {}, one above the caller ran at once {}, create took {} us",
            yes(fresh), yes(none), yes(later), yes(at_once), create_us
        )
        .unwrap_infallible();
        sleep(500);
    }
}
