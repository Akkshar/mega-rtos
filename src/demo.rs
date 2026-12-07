//! The M5 demo: five tasks exercising priorities, sleep and semaphores.
//!
//! | id | task     | prio | does                                                   |
//! |----|----------|------|--------------------------------------------------------|
//! | 0  | idle     | 0    | sleeps the CPU when nothing else is Ready              |
//! | 1  | report   | 1    | once a second: CPU load, switches, interrupts, stacks  |
//! | 2  | blink    | 2    | toggles the LED every 250 ms                           |
//! | 3  | consumer | 2    | waits on SIGNAL, measures how long the wake-up took    |
//! | 4  | producer | 3    | every 100 ms: timestamps and gives SIGNAL              |
//!
//! `report` and `consumer` both print, so the UART sits behind SERIAL_LOCK, a semaphore
//! with count 1. The line formats are parsed by `tools/hil.py`; keep them in sync.

use crate::sched::{self, Semaphore};
use crate::{led::Led, tick, uart::Uart0};
use arduino_hal::prelude::*;
use avr_device::interrupt::{self, Mutex};
use core::cell::Cell;

// `blink` takes the LED once; the UART stays here, shared through SERIAL_LOCK.
static mut LED: Option<Led> = None;
static mut SERIAL: Option<Uart0> = None;
static SERIAL_LOCK: Semaphore = Semaphore::new(1);

/// Given by `producer`, taken by `consumer`.
static SIGNAL: Semaphore = Semaphore::new(0);
/// When `producer` last gave SIGNAL.
static GIVEN_AT: Mutex<Cell<Option<tick::Stamp>>> = Mutex::new(Cell::new(None));

/// SAFETY: call once, before interrupts are enabled.
pub unsafe fn spawn(led: Led, serial: Uart0) {
    unsafe {
        LED = Some(led);
        SERIAL = Some(serial);
        sched::spawn(sched::IDLE, 0, sched::idle);
        sched::spawn(1, 1, report);
        sched::spawn(2, 2, blink);
        sched::spawn(3, 2, consumer);
        sched::spawn(4, 3, producer);
    }
}

/// Runs `f` with exclusive access to the UART.
fn with_serial(f: impl FnOnce(&mut Uart0)) {
    SERIAL_LOCK.take();
    // SAFETY: holding SERIAL_LOCK means no other task is inside this function.
    f(unsafe { (*&raw mut SERIAL).as_mut() }.unwrap());
    SERIAL_LOCK.give();
}

extern "C" fn blink() -> ! {
    // SAFETY: only this task ever takes LED.
    let mut led = unsafe { (*&raw mut LED).take() }.unwrap();
    let mut deadline = tick::now();
    loop {
        deadline = deadline.wrapping_add(250);
        sched::sleep_until(deadline);
        led.toggle();
    }
}

extern "C" fn producer() -> ! {
    let mut deadline = tick::now();
    loop {
        deadline = deadline.wrapping_add(100);
        sched::sleep_until(deadline);
        interrupt::free(|cs| GIVEN_AT.borrow(cs).set(Some(tick::stamp())));
        SIGNAL.give();
    }
}

extern "C" fn consumer() -> ! {
    let mut events: u32 = 0;
    let mut worst: u32 = 0;
    loop {
        SIGNAL.take();
        let given = interrupt::free(|cs| GIVEN_AT.borrow(cs).get());
        let latency = given.map_or(0, tick::elapsed_us);
        worst = worst.max(latency);
        events += 1;
        if events % 10 == 0 {
            with_serial(|s| {
                ufmt::uwriteln!(s, "  event {}: woke {} us after give (worst {} us)", events, latency, worst)
                    .unwrap_infallible()
            });
        }
    }
}

extern "C" fn report() -> ! {
    let mut deadline = tick::now();
    let mut last_switches = sched::switches();
    let mut last_idle = sched::idle_ticks();
    let mut last_irqs = tick::interrupts();
    loop {
        deadline = deadline.wrapping_add(1000);
        sched::sleep_until(deadline);
        let switches = sched::switches();
        let idle = sched::idle_ticks();
        let irqs = tick::interrupts();
        // Ticks per second = 1000, so idle ticks are idle per mille.
        let busy = 1000u32.saturating_sub(idle.wrapping_sub(last_idle));
        with_serial(|s| {
            ufmt::uwriteln!(
                s,
                "t={} ms  busy {}.{}%  switches/s={}  irq/s={}  stack: idle {} report {} blink {} consumer {} producer {} B",
                tick::now(),
                busy / 10,
                busy % 10,
                switches.wrapping_sub(last_switches),
                irqs.wrapping_sub(last_irqs),
                sched::stack_used(0),
                sched::stack_used(1),
                sched::stack_used(2),
                sched::stack_used(3),
                sched::stack_used(4)
            )
            .unwrap_infallible()
        });
        last_switches = switches;
        last_idle = idle;
        last_irqs = irqs;
    }
}
