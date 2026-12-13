//! Task notifications, event groups, software timers, the recursive mutex and a stream buffer on the board
//! (`--features prims`). The kernel's host tests cover what each one decides; this image checks the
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
//! | 5  | c      | 3    | waits on ISR_SEM, then for EV_S in ISR_GROUP (clears)  |
//! | 6  | d      | 2    | waits for EV_S in ISR_GROUP (clears)                   |
//! | 7  | e      | 3    | takes RECURSIVE, or reads STREAM, when told to         |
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
//! - locks RECURSIVE three deep (the third time with `lock_timeout(0)`, which the owner
//!   must get at once), then tells `e` to lock it: `e` preempts, has to wait and lends its
//!   priority 3. Two unlocks must change nothing, and the third must hand the lock to `e`,
//!   which runs at once. `e` locks it once more and unlocks twice, so it is free again
//!   only if the handover gave `e` one lock, not `driver`'s three.
//! - tells `e` to read STREAM (8 bytes, trigger level 4) and writes to it: 3 bytes must
//!   leave `e` asleep and the 4th wake it; 2 more, below the level, must reach it when its
//!   5 ms timeout comes; 20 must go through the 8 in order; and 4 sent by the compare C
//!   interrupt must wake it.
//! - runs TICK, a 10 ms auto-reload timer, for exactly 100 periods (waking on the tick
//!   of the 100th, which the higher-priority daemon handles first) and stops it; times a
//!   50 ms one-shot; and starts a 1 s one-shot, then a 15 ms one while the daemon sleeps
//!   until the first, which only fires on time if `start` woke the daemon.
//! - lets idle stretch the period to 20 ms and wakes itself from Timer3's compare B
//!   interrupt at set points inside it (`edge_wakes`), 124 times, then checks `now()`
//!   against Timer3 for 2.5 ms. Timer3 counts the same 4 µs steps as Timer1 (they share a
//!   prescaler) but knows nothing of ticks, so it is the reference `now()` must match.
//! - lets idle stretch the period again and has Timer3's compare C interrupt, half-way
//!   through a millisecond, stop a running one-shot (it must never run), give ISR_SEM
//!   (`c` must run, at once), set EV_S (`c` and then `d` must run, both with the bit,
//!   which their clear-on-exit then clears) and start a 5 ms one-shot (it must run 4-5 ms
//!   after the interrupt: not early, though `now()` is stale in a stretch). The handler
//!   notes `now()` first, which must be exactly as stale as the interrupt is late into
//!   the stretch: otherwise something ended the stretch early and the checks above
//!   couldn't see a missing cut. `c`, `d` and the timer read Timer3 when they run, so
//!   the latency is counted from the interrupt itself.
//!
//! and prints seven lines, parsed by `tools/hil.py`; keep them in sync. The 800-odd
//! bytes also overfill the UART's 128-byte buffer, so `driver` waits for room through
//! the transmit interrupt's `notify_from_isr` every round.

use crate::sched::{self, event, EventGroup, RecursiveMutex, Semaphore, StreamBuffer};
use crate::tick::{self, Stamp};
use crate::timers::{self, Timer};
use crate::uart::Uart0;
use arduino_hal::pac::TC3;
use arduino_hal::prelude::*;
use avr_device::interrupt;
use core::cell::Cell;

const DRIVER: usize = 1;
const B: usize = 2;
const A: usize = 3;
const DAEMON: usize = 4;
const C: usize = 5;
const D: usize = 6;
const E: usize = 7;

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
/// `driver`'s bit for the Timer3 interrupt's wake (`edge_wakes`).
const N_EDGE: u32 = 1 << 3;
/// How far ahead `driver`'s edge waits time out, so how long idle stretches the period.
const STRETCH_MS: u32 = 20;
/// Timer1 (and Timer3) counts in a millisecond, 4 µs each.
const MS: u16 = 250;
/// How long the tick interrupt gets to bring `now()` up to date after a boundary: 25
/// counts, 100 µs. Before that, `now()` one behind is just the interrupt's latency.
const GRACE: u16 = 25;
/// `driver`'s bit for "what the compare C interrupt woke has run" (`fire`).
const N_DONE: u32 = 1 << 4;
/// `driver` tells `e` to take RECURSIVE.
const N_LOCK: u32 = 1 << 5;
/// `driver` tells `e` to read STREAM.
const N_STREAM: u32 = 1 << 6;
/// The bit the compare C interrupt sets in ISR_GROUP.
const EV_S: u32 = 1 << 0;
/// The one-shot the interrupt starts, and the one it stops before it expires.
const AFTER_MS: u32 = 5;
const STOP_MS: u32 = 10;
/// Microseconds per Timer3 count.
const US: u32 = 4;

static SEMAPHORE: Semaphore = Semaphore::new(0);
static RECURSIVE: RecursiveMutex = RecursiveMutex::new();
/// How many times `e` has got RECURSIVE.
static E_GOT: Shared<u8> = Shared::new(0);
static STREAM: StreamBuffer<8> = StreamBuffer::new(4);
/// The bytes `e` has read from STREAM this round, which count up from 0, and whether one
/// came out of turn.
static E_BYTES: Shared<u8> = Shared::new(0);
static E_BAD: Shared<bool> = Shared::new(false);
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

/// What the compare C interrupt gives, sets, starts and stops.
static ISR_SEM: Semaphore = Semaphore::new(0);
static ISR_GROUP: EventGroup = EventGroup::new();
static LATER: Timer = Timer::new(4, || {
    ran_after_fire(DAEMON, 0);
    sched::notify(DRIVER, N_DONE);
});
static STOPPED: Timer = Timer::new(5, || STOPPED_RUNS.set(STOPPED_RUNS.get() + 1));
static STOPPED_RUNS: Shared<u8> = Shared::new(0);
/// Timer3's count when compare C fires, and who ran after it, in order: (task id, Timer3
/// counts since the interrupt, the bits it got).
static FIRED_AT: Shared<u16> = Shared::new(0);
static RAN: Shared<[(u8, u16, u32); 2]> = Shared::new([(0, 0, 0); 2]);
/// `now()` as the compare C handler found it, before its call: behind the real tick by
/// however long idle has had the period stretched.
static NOW_IN_HANDLER: Shared<u32> = Shared::new(0);

/// SAFETY: call once, before interrupts are enabled.
pub unsafe fn spawn(serial: Uart0) {
    unsafe {
        SERIAL = Some(serial);
        sched::spawn(sched::IDLE, 0, sched::idle);
        sched::spawn(DRIVER, 1, driver);
        sched::spawn(B, 2, b);
        sched::spawn(A, 3, a);
        timers::spawn(DAEMON, 4);
        sched::spawn(C, 3, c);
        sched::spawn(D, 2, d);
        sched::spawn(E, 3, e);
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

/// Notes who ran after the compare C interrupt and how long after it, by Timer3.
fn ran_after_fire(who: usize, bits: u32) {
    // SAFETY: a read of the counter the run-time clock keeps running.
    let t3 = interrupt::free(|_| unsafe { TC3::steal() }.tcnt3().read().bits());
    let since = t3.wrapping_sub(FIRED_AT.get());
    let mut ran = RAN.get();
    let i = if ran[0].0 == 0 { 0 } else { 1 };
    ran[i] = (who as u8, since, bits);
    RAN.set(ran);
}

extern "C" fn c() -> ! {
    loop {
        ISR_SEM.take();
        ran_after_fire(C, 0);
        sched::notify(DRIVER, N_DONE);
        let bits = ISR_GROUP.wait(EV_S, event::CLEAR);
        ran_after_fire(C, bits);
    }
}

extern "C" fn d() -> ! {
    loop {
        // Clears too: if `c` missed the set (a broken give leaves it on ISR_SEM), EV_S
        // would stay set and this wait would return at once, forever, above `driver`.
        let bits = ISR_GROUP.wait(EV_S, event::CLEAR);
        ran_after_fire(D, bits);
        sched::notify(DRIVER, N_DONE);
    }
}

/// The compare C interrupt's 4 bytes, the ones after `driver`'s 26. Out of line, so the
/// handler's other actions don't pay for its registers.
#[inline(never)]
unsafe fn send_stream() {
    // SAFETY: called from `on_fire`, with interrupts off.
    unsafe { STREAM.send_from_isr(&[26, 27, 28, 29]) };
}

extern "C" fn e() -> ! {
    loop {
        let bits = sched::notify_wait(N_LOCK | N_STREAM);
        if bits & N_LOCK != 0 {
            RECURSIVE.lock(); // `driver` holds it: waits
            E_GOT.set(E_GOT.get() + 1);
            RECURSIVE.lock();
            RECURSIVE.unlock();
            RECURSIVE.unlock();
        }
        if bits & N_STREAM != 0 {
            stream_reader();
        }
    }
}

/// Counts what `e` read, and notes a byte out of turn.
fn check_bytes(bytes: &[u8]) {
    for &byte in bytes {
        if byte != E_BYTES.get() {
            E_BAD.set(true);
        }
        E_BYTES.set(E_BYTES.get().wrapping_add(1));
    }
}

/// `e`'s side of `stream`.
#[inline(never)]
fn stream_reader() {
    let mut buf = [0; 8];
    let n = STREAM.receive(&mut buf); // waits for the level
    check_bytes(&buf[..n]);
    let n = STREAM.receive_timeout(&mut buf, 5); // 2 bytes, below it: waits out the 5 ms
    check_bytes(&buf[..n]);
    while E_BYTES.get() < 26 {
        let n = STREAM.receive(&mut buf);
        check_bytes(&buf[..n]);
    }
    let n = STREAM.receive(&mut buf); // from the interrupt
    ran_after_fire(E, n as u32);
    check_bytes(&buf[..n]);
    sched::notify(DRIVER, N_DONE);
}

/// `driver`'s stream buffer part: (`e` slept until the trigger level, took 2 bytes below
/// it at its timeout, got 20 bytes through the 8 in order, woke for the interrupt's 4),
/// and how long after the interrupt it ran, in µs.
#[inline(never)]
fn stream() -> (bool, bool, bool, bool, u32) {
    let data: [u8; 26] = core::array::from_fn(|i| i as u8);
    let read = |n: u8| E_BYTES.get() == n && !E_BAD.get();
    E_BYTES.set(0);
    E_BAD.set(false);
    sched::notify(E, N_STREAM); // `e` outranks us: it is asleep in `receive` by now
    STREAM.send(&data[..3]);
    let asleep = read(0);
    STREAM.send(&data[3..4]); // the 4th: `e` runs before this returns
    let level = asleep && read(4);
    STREAM.send(&data[4..6]);
    let below = read(4);
    sched::sleep_until(tick::now().wrapping_add(10));
    let partial = below && read(6);
    STREAM.send(&data[6..]); // waits each time the 8 are full
    let long = read(26);
    let (done, _) = fire(3 * MS + MS / 2, SEND);
    let ran = RAN.get()[0];
    let woke = done && ran.0 == E as u8 && ran.2 == 4 && read(30);
    (level, partial, long, woke, ran.1 as u32 * US)
}

/// `driver`'s recursive mutex part: (the owner got it again at once, `e` waited and lent
/// its priority, two of the three unlocks changed nothing, the third handed it over and
/// `e` freed it).
#[inline(never)]
fn recursive() -> (bool, bool, bool, bool) {
    let got = E_GOT.get();
    let prio = || sched::task_info(DRIVER).0;
    let waiting = || E_GOT.get() == got && prio() == 3;
    RECURSIVE.lock();
    RECURSIVE.lock();
    let again = RECURSIVE.lock_timeout(0);
    sched::notify(E, N_LOCK); // `e` outranks us: it has tried by the time this returns
    let lent = waiting();
    RECURSIVE.unlock();
    RECURSIVE.unlock();
    let kept = waiting();
    RECURSIVE.unlock(); // the last: `e` gets it and runs before this returns
    let handed = E_GOT.get() == got + 1 && prio() == 1;
    let free = RECURSIVE.lock_timeout(0);
    if free {
        RECURSIVE.unlock();
    }
    (again, lent, kept, handed && free)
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

/// Timer3 compare B (vector 33). Like the UART's vectors, it raises the awake pin first;
/// the handler switches itself off (one wake per `edge_wake`), spins EDGE_SPIN short
/// loops and notifies `driver`, which outranks idle, so `notify_from_isr` cuts the
/// stretch.
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn __vector_33() {
    core::arch::naked_asm!("sbi 0x02, 4", "jmp {h}", h = sym on_edge);
}

/// Loops of about 8 cycles `on_edge` spins before its notify. A compare match can only
/// be set to a whole count (64 cycles), so this is what moves the wake to every cycle in
/// between.
static mut EDGE_SPIN: u8 = 0;

extern "avr-interrupt" fn on_edge() {
    unsafe {
        TC3::steal().timsk3().write(|w| w);
        for _ in 0..EDGE_SPIN {
            avr_device::asm::nop();
            avr_device::asm::nop();
            avr_device::asm::nop();
            avr_device::asm::nop();
        }
        sched::notify_from_isr(DRIVER, N_EDGE);
    }
}

/// Blocks `driver` with a STRETCH_MS timeout, so idle stretches the period, and has
/// Timer3 wake it `at` counts after the tick the wait began on, `spin` loops late. Then
/// watches `now()`
/// for 2.5 ms against the tick Timer3 says it is. Returns
/// (woken by the interrupt, the most ticks `now()` was off by at least GRACE past a
/// boundary).
#[inline(never)]
fn edge_wake(at: u16, spin: u8) -> (bool, u32) {
    // SAFETY: only this image touches Timer3's compare B; the run-time clock just reads
    // the counter.
    let tc3 = unsafe { TC3::steal() };
    // Start just after a boundary, so `at` (one ms or more) is still to come.
    sched::sleep_until(tick::now().wrapping_add(1));
    let (start, start3) = interrupt::free(|_| (tick::stamp(), tc3.tcnt3().read().bits()));
    let (from, into) = start.tick_after(0);
    let after = at - into; // counts from `start` to the wake
    interrupt::free(|_| {
        unsafe { EDGE_SPIN = spin };
        tc3.ocr3b().write(|w| w.set(start3.wrapping_add(after)));
        tc3.tifr3().write(|w| w.ocf3b().set_bit()); // a match from before; 1 clears it
        tc3.timsk3().write(|w| w.ocie3b().set_bit());
    });
    let woken = sched::notify_wait_until(N_EDGE, from.wrapping_add(STRETCH_MS)).is_some();
    let mut worst = 0;
    loop {
        let (now, t3) = interrupt::free(|_| (tick::now(), tc3.tcnt3().read().bits()));
        let since = t3.wrapping_sub(start3);
        let (tick, into) = start.tick_after(since);
        if into >= GRACE {
            worst = worst.max((tick.wrapping_sub(now) as i32).unsigned_abs());
        }
        if since >= after + 10 * MS / 4 {
            break;
        }
    }
    interrupt::free(|_| tc3.timsk3().write(|w| w)); // if it never fired
    (woken, worst)
}

/// `driver`'s edge-wake part: (wakes tried, wakes that came, wakes after which `now()`
/// was off, the most ticks it was off by, times `tick::cut_stretch` saw the boundary
/// pass while it worked).
#[inline(never)]
fn edge_wakes() -> (u8, u8, u8, u32, u16) {
    let caught = tick::boundaries_caught();
    let (mut tried, mut woken, mut off, mut worst) = (0, 0, 0, 0);
    let mut wake = |at: u16, spin: u8| {
        let (w, by) = edge_wake(at, spin);
        tried += 1;
        woken += w as u8;
        off += (by != 0) as u8;
        worst = worst.max(by);
    };
    // 1 to 12 counts (4 to 48 µs) before the boundary 2 ms in, each 0 to 7 spins late:
    // the handler reaches `tick::cut_stretch` at every cycle near the boundary, the hard
    // case for it.
    for early in 1..=12 {
        for spin in 0..8 {
            wake(2 * MS - early, spin);
        }
    }
    // Across the stretch's last ms, where the period ends at the next boundary anyway.
    for k in 0..10 {
        wake(19 * MS + k * MS / 10, 0);
    }
    // The middle of every other ms, for the whole-ms arithmetic.
    for ms in 1..19 {
        wake(ms * MS + MS / 2, 0);
    }
    (tried, woken, off, worst, tick::boundaries_caught().wrapping_sub(caught))
}

/// Timer3 compare C (vector 34): one `_from_isr` call per interrupt, the one `fire` set
/// in ACTION. Like the other vectors, it raises the awake pin first.
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn __vector_34() {
    core::arch::naked_asm!("sbi 0x02, 4", "jmp {h}", h = sym on_fire);
}

const GIVE: u8 = 0;
const SET: u8 = 1;
const START: u8 = 2;
const STOP: u8 = 3;
const SEND: u8 = 4;
static mut ACTION: u8 = GIVE;

extern "avr-interrupt" fn on_fire() {
    unsafe {
        TC3::steal().timsk3().write(|w| w); // one interrupt per `fire`
        NOW_IN_HANDLER.set(tick::now());
        match ACTION {
            GIVE => ISR_SEM.give_from_isr(),
            SET => ISR_GROUP.set_from_isr(EV_S),
            START => LATER.start_from_isr(AFTER_MS, 0),
            SEND => send_stream(),
            _ => STOPPED.stop_from_isr(),
        }
    }
}

/// Blocks `driver` for up to STRETCH_MS, so idle stretches the period, and has Timer3's
/// compare C interrupt do `action` `at` counts after the tick the wait began on (for
/// STOP, after starting STOPPED). True if what the interrupt woke said it had run
/// (N_DONE) before the timeout; RAN says who ran and when. Also how many ticks `now()`
/// was behind in the handler: `at`'s whole ms if the period stayed stretched from the
/// start of the wait until the interrupt, fewer if something ended the stretch first.
#[inline(never)]
fn fire(at: u16, action: u8) -> (bool, u32) {
    // SAFETY: only this image touches Timer3's compare C; the run-time clock just reads
    // the counter.
    let tc3 = unsafe { TC3::steal() };
    sched::notify_wait_timeout(N_DONE, 0); // drop a late N_DONE a broken round left
    sched::sleep_until(tick::now().wrapping_add(1));
    if action == STOP {
        STOPPED.start(STOP_MS, 0);
    }
    let (start, start3) = interrupt::free(|_| (tick::stamp(), tc3.tcnt3().read().bits()));
    let (from, into) = start.tick_after(0);
    let when = start3.wrapping_add(at - into);
    let due = from.wrapping_add((at / MS) as u32); // the tick the interrupt comes in
    RAN.set([(0, 0, 0); 2]);
    FIRED_AT.set(when);
    NOW_IN_HANDLER.set(due); // 0 behind if it never fires
    interrupt::free(|_| {
        unsafe { ACTION = action };
        tc3.ocr3c().write(|w| w.set(when));
        tc3.tifr3().write(|w| w.ocf3c().set_bit()); // a match from before; 1 clears it
        tc3.timsk3().write(|w| w.ocie3c().set_bit());
    });
    let done = sched::notify_wait_until(N_DONE, from.wrapping_add(STRETCH_MS)).is_some();
    interrupt::free(|_| tc3.timsk3().write(|w| w)); // if it never fired
    (done, due.wrapping_sub(NOW_IN_HANDLER.get()))
}

/// What `from_isr` found: who ran after each interrupt, and after how many µs.
struct FromIsr {
    /// Ticks `now()` was behind in the give, set, start and stop handlers.
    stale: [u32; 4],
    give_ok: bool,
    give_us: u32,
    set_ok: bool,
    set_us: [u32; 2],
    set_got: bool,
    set_cleared: bool,
    start_ok: bool,
    start_us: u32,
    stopped_runs: u8,
}

/// `driver`'s from-an-interrupt part: each interrupt comes half-way through a
/// millisecond, with idle asleep in a stretched period.
#[inline(never)]
fn from_isr() -> FromIsr {
    let us = |counts: u16| counts as u32 * US;
    // Stop first. Starting STOPPED makes the daemon plan again, which drops any wake-up
    // it still had for a timer stopped earlier: `Timer::stop` doesn't wake it. FAR's,
    // stopped in the timer part with most of its second to go, came due 7 ms into the
    // start round when that ran third, and ended the stretch half a millisecond before
    // the interrupt. `now()` was right without `cut_stretch`, so the start check
    // couldn't tell it was missing.
    STOPPED_RUNS.set(0);
    let (_, stop_stale) = fire(5 * MS + MS / 2, STOP); // STOPPED would expire 10 ms in; `fire` waits 20
    let stopped_runs = STOPPED_RUNS.get();

    let (give_done, give_stale) = fire(3 * MS + MS / 2, GIVE);
    let r = RAN.get();
    let (give_ok, give_us) = (give_done && r[0].0 == C as u8 && r[1].0 == 0, us(r[0].1));

    let (set_done, set_stale) = fire(7 * MS + MS / 2, SET);
    let r = RAN.get();
    let set_ok = set_done && r[0].0 == C as u8 && r[1].0 == D as u8;
    let set_got = r[0].2 == EV_S && r[1].2 == EV_S;
    let set_cleared = ISR_GROUP.bits() == 0;

    // 7.5 ms into the stretch, `now()` is the tick it began on until something cuts it.
    let (start_done, start_stale) = fire(7 * MS + MS / 2, START);
    let s = RAN.get();
    let start_ok = start_done && s[0].0 == DAEMON as u8 && s[1].0 == 0;

    FromIsr {
        stale: [give_stale, set_stale, start_stale, stop_stale],
        give_ok,
        give_us,
        set_ok,
        set_us: [us(r[0].1), us(r[1].1)],
        set_got,
        set_cleared,
        start_ok,
        start_us: us(s[0].1),
        stopped_runs,
    }
}

extern "C" fn driver() -> ! {
    // SAFETY: only this task prints.
    let serial = unsafe { (*&raw mut SERIAL).as_mut() }.unwrap();
    sched::sleep_until(500); // let the banner out first
    loop {
        let (at_once, kept, notify_us, semaphore_us, n_timeout) = notifications();
        let (both, got, cleared, e_timeout) = events();
        let (again, lent, still, handed) = recursive();
        let (level, partial, long, woke, stream_us) = stream();
        let (runs, late, stopped, once, once_us, near, near_us) = software_timers();
        let (tried, woken, off, worst, caught) = edge_wakes();
        let isr = from_isr();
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
            "prims: recursive mutex locked again by its owner {}, waiter lent priority 3 {}, still so after two of three unlocks {}, handed over at the third and freed {}",
            yes(again), yes(lent), yes(still), yes(handed)
        )
        .unwrap_infallible();
        ufmt::uwriteln!(
            serial,
            "prims: stream buffer slept to the trigger level {}, took 2 bytes below it at its timeout {}, passed 20 bytes through 8 in order {}, woke for 4 from an interrupt {} after {} us",
            yes(level), yes(partial), yes(long), yes(woke), stream_us
        )
        .unwrap_infallible();
        ufmt::uwriteln!(
            serial,
            "prims: timers {} runs of 100, late max {} us, stopped {}; one-shot once {} after {} us; earlier start woke the daemon {} after {} us",
            runs, late, yes(stopped), yes(once), once_us, yes(near), near_us
        )
        .unwrap_infallible();
        ufmt::uwriteln!(
            serial,
            "prims: edge wakes {} of {} in a {} ms stretch, now() off after {}, by up to {} ticks; boundary passed mid-cut {} times",
            woken, tried, STRETCH_MS, off, worst, caught
        )
        .unwrap_infallible();
        ufmt::uwriteln!(
            serial,
            "prims: from an interrupt, now() {} / {} / {} / {} ticks stale: give woke c {} after {} us; set woke c then d {} after {} / {} us, both got the bit {}, cleared {}; a {} ms timer started ran {} after {} us; a stopped one ran {} times",
            isr.stale[0], isr.stale[1], isr.stale[2], isr.stale[3],
            yes(isr.give_ok), isr.give_us, yes(isr.set_ok), isr.set_us[0], isr.set_us[1],
            yes(isr.set_got), yes(isr.set_cleared), AFTER_MS, yes(isr.start_ok), isr.start_us,
            isr.stopped_runs
        )
        .unwrap_infallible();
        // Up to 128 bytes are still queued: let them go (22 ms at 57 600 baud), or the
        // transmit interrupt lands in the next round's 50 µs wake timings.
        sched::sleep_until(tick::now().wrapping_add(25));
    }
}
