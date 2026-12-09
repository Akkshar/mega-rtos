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
//! the clean number and `max` shows the tick's cost on top. After each batch `pinger`
//! also times an uncontended semaphore take + give, mutex lock + unlock, queue send +
//! receive and a notify to itself + its wait (nobody else wants them, so none of them
//! blocks or switches). The output format is parsed by `tools/hil.py`; keep them in sync.
//!
//! `--features bench-preempt` measures the other way into a switch, the tick. `spin_a`
//! and `spin_b` share priority 1 and never yield, so only the end of a 5 ms slice can
//! switch them. Each drives D25 from its loop (`probe::mark`), so on the analyser a
//! preemptive switch runs from the D11 edge (Timer1's compare match, in hardware) to
//! the next D25 edge (the other task's code running): `tools/la.py analyze --preempt`.
//! Idle plus two tasks, as in the cooperative benchmark, so `pick` does the same work.

use crate::sched::{self, Mutex, Queue, Semaphore};
use crate::uart::Uart0;
use arduino_hal::pac::TC3;
use arduino_hal::prelude::*;
use avr_device::interrupt;

const ROUNDS: u32 = 1000;

static mut SERIAL: Option<Uart0> = None;
static SEMAPHORE: Semaphore = Semaphore::new(1);
static MUTEX: Mutex = Mutex::new();
static QUEUE: Queue<u16, 4> = Queue::new();

/// SAFETY: call once, before interrupts are enabled.
pub unsafe fn spawn(serial: Uart0, tc3: TC3) {
    // Normal mode, clock = F_CPU / 1: a free-running 16-bit cycle counter.
    tc3.tccr3a().write(|w| unsafe { w.bits(0) });
    tc3.tccr3b().write(|w| w.cs3().direct());
    unsafe {
        SERIAL = Some(serial);
        sched::spawn(sched::IDLE, 0, sched::idle);
        #[cfg(not(feature = "bench-preempt"))]
        {
            sched::spawn(1, 1, pinger);
            sched::spawn(2, 1, ponger);
        }
        #[cfg(feature = "bench-preempt")]
        {
            sched::spawn(1, 1, spin_a);
            sched::spawn(2, 1, spin_b);
        }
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
        let (sem, mutex) = time_locks(overhead);
        let queue = time_queue(overhead);
        let notify = time_notify(overhead);
        ufmt::uwriteln!(
            &mut serial,
            "bench: uncontended semaphore take+give min {}, mutex lock+unlock min {}, queue send+receive min {}, notify+wait min {} cycles over {} rounds",
            sem,
            mutex,
            queue,
            notify,
            ROUNDS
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

/// Uncontended semaphore take + give and mutex lock + unlock: the minimum over ROUNDS.
/// Each timing loop sits in a function of its own, so adding one doesn't change the
/// registers, and so the cycle counts, of the others (a shared loop moved the
/// semaphore's number from 49 to 56 when the queue's joined it).
#[inline(never)]
fn time_locks(overhead: u16) -> (u16, u16) {
    let (mut sem, mut mutex) = (u16::MAX, u16::MAX);
    for _ in 0..ROUNDS {
        let start = cycles();
        SEMAPHORE.take();
        SEMAPHORE.give();
        sem = sem.min(cycles().wrapping_sub(start).saturating_sub(overhead));
        let start = cycles();
        MUTEX.lock();
        MUTEX.unlock();
        mutex = mutex.min(cycles().wrapping_sub(start).saturating_sub(overhead));
    }
    (sem, mutex)
}

/// Uncontended queue send + receive of a 2-byte item (the start time, so the number
/// also shows the item came back out).
#[inline(never)]
fn time_queue(overhead: u16) -> u16 {
    let mut queue = u16::MAX;
    for _ in 0..ROUNDS {
        let start = cycles();
        QUEUE.send(start);
        let item = QUEUE.receive();
        queue = queue.min(cycles().wrapping_sub(item).saturating_sub(overhead));
    }
    queue
}

/// A notify to the running task itself, then its wait for that bit, which finds it set.
#[inline(never)]
fn time_notify(overhead: u16) -> u16 {
    let mut notify = u16::MAX;
    let me = sched::current();
    for _ in 0..ROUNDS {
        let start = cycles();
        sched::notify(me, 1);
        sched::notify_wait(1);
        notify = notify.min(cycles().wrapping_sub(start).saturating_sub(overhead));
    }
    notify
}

extern "C" fn ponger() -> ! {
    loop {
        sched::yield_now();
    }
}

/// Never yields. The loop is `sbi` + `rjmp`, 4 cycles, so D25 goes high at most 4
/// cycles after this task resumes.
#[cfg(feature = "bench-preempt")]
extern "C" fn spin_a() -> ! {
    loop {
        crate::probe::mark(true);
    }
}

#[cfg(feature = "bench-preempt")]
extern "C" fn spin_b() -> ! {
    loop {
        crate::probe::mark(false);
    }
}
