//! `--features pid`: a PID controller holds a simulated plant at a setpoint while another task
//! takes the CPU in bursts, and the rounds below show what the controller's late starts cost
//! (`tools/hil.py --mode pid`). The plant, the controller and the bursts' pattern are
//! `kernel::control`, so the PC runs the same code and says what the board should print.
//!
//! | id | task       | prio   | does                                                         |
//! |----|------------|--------|--------------------------------------------------------------|
//! | 1  | driver     | 1      | runs the rounds below and prints what came of them           |
//! | 2  | bursts     | 3      | told to, keeps the CPU busy for 1–8 ms after gaps of 2–12 ms, |
//! |    |            |        | for one round                                                |
//! | 3  | controller | 2 or 4 | made by `create` for each round: samples the plant every     |
//! |    |            |        | 10 ms, then deletes itself                                   |
//!
//! Each round lasts 4 s, in which the setpoint flips between 0 and 1 000 units every 250 ms.
//! The bursts follow the same pattern in every round they run in:
//!
//! 1. alone: no bursts, the controller at priority 2.
//! 2. below the bursts: the controller at 2, so a burst it lands in makes it late. It still
//!    takes each step to be the 10 ms it should have been.
//! 3. the same, but the controller times each step and uses that.
//! 4. above the bursts: the controller at 4, so it starts on time, and must come out exactly
//!    as round 1.
//!
//! and prints a line per round, forever, parsed by `tools/hil.py`; keep them in sync.

use crate::sched::{self, Semaphore};
use crate::tick::{self, Stamp};
use crate::uart::Uart0;
use arduino_hal::prelude::*;
use avr_device::interrupt;
use core::cell::Cell;
use kernel::control::{Bursts, Loop, PERIOD};

const DRIVER: usize = 1;
const BURSTS: usize = 2;

/// A round's length, ms.
const ROUND: u32 = 4000;
/// The notification bit that starts the bursts.
const GO: u32 = 1;

/// (what the line calls it, bursts, the controller times each step, its priority)
const ROUNDS: [(&str, bool, bool, u8); 4] = [
    ("alone", false, false, 2),
    ("below the bursts", true, false, 2),
    ("below the bursts, timing each step", true, true, 2),
    ("above the bursts", true, false, 4),
];

static mut SERIAL: Option<Uart0> = None;
static DONE: Semaphore = Semaphore::new(0);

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

/// The tick the round began at.
static START: Shared<u32> = Shared::new(0);
/// Whether the controller times each step.
static TIMED: Shared<bool> = Shared::new(false);
/// What the controller made of the round: (mean |error| in tenths of a unit, samples
/// that started after their tick, the latest start after its tick in µs).
static RESULT: Shared<(u32, u16, u32)> = Shared::new((0, 0, 0));

/// # Safety
/// Call once, before the scheduler starts.
pub unsafe fn spawn(serial: Uart0) {
    unsafe {
        SERIAL = Some(serial);
        sched::spawn(sched::IDLE, 0, sched::idle);
        sched::spawn(DRIVER, 1, driver);
        sched::spawn(BURSTS, 3, bursts);
    }
}

extern "C" fn driver() -> ! {
    // SAFETY: only this task prints.
    let serial = unsafe { (*&raw mut SERIAL).as_mut() }.unwrap();
    sched::sleep_until(tick::now() + 500); // let the banner out first
    loop {
        for (n, &(name, burst, timed, prio)) in ROUNDS.iter().enumerate() {
            let start = tick::now() + 5;
            START.set(start);
            TIMED.set(timed);
            if burst {
                sched::notify(BURSTS, GO);
            }
            // The stack pool: slot 3 is free again once the last round's controller has
            // deleted itself.
            sched::create(prio, controller).unwrap();
            DONE.take();
            // The bursts have stopped by now too.
            sched::sleep_until(start + ROUND + 20);
            let (error, late, worst) = RESULT.get();
            ufmt::uwriteln!(
                serial,
                "pid: round {}, {}: mean error {}.{} units, {} of {} samples late, the latest {} us after its tick",
                n + 1,
                name,
                error / 10,
                error % 10,
                late,
                ROUND / PERIOD,
                worst
            )
            .unwrap_infallible();
        }
    }
}

extern "C" fn bursts() -> ! {
    loop {
        sched::notify_wait(GO);
        let start = START.get();
        let mut pattern = Bursts::new();
        let mut t = start;
        loop {
            let (gap, len) = pattern.next();
            t += gap;
            if t >= start + ROUND {
                break;
            }
            sched::sleep_until(t);
            t += len;
            while !tick::reached(t) {}
        }
    }
}

extern "C" fn controller() -> ! {
    let start = START.get();
    let mut lp = Loop::new(TIMED.get());
    let (mut late, mut worst) = (0, 0);
    for k in 0..ROUND / PERIOD {
        let due = start + k * PERIOD;
        sched::sleep_until(due);
        let now = tick::now();
        worst = worst.max(tick::elapsed_us(Stamp::of_tick(due)));
        late += (now != due) as u16;
        lp.sample(now - start);
    }
    RESULT.set((lp.finish(ROUND), late, worst));
    DONE.give();
    sched::delete(sched::current());
    unreachable!()
}
