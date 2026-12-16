//! mega-rtos: a small preemptive RTOS for the Arduino Mega 2560, written from scratch.
//!
//! `main` sets up the hardware, hands it to the M5 demo (`demo.rs`), or with
//! `--features bench` or `bench-preempt` to a context-switch benchmark (`bench.rs`), or
//! with `--features inversion` to the priority-inversion scenario (`inversion.rs`), with
//! `--features prims` to the checks of notifications, event groups and timers
//! (`prims.rs`), with `--features overflow` to a task that overruns its stack on
//! purpose (`overflow.rs`), or with `--features watchdog` to a task that stops checking in
//! with the task watchdog (`watchdog_test.rs`), or
//! with `--features suspend` to tasks that are suspended, resumed and deleted
//! (`suspend.rs`), or with `--features pid` to a PID loop on a simulated plant (`pid.rs`),
//! and starts the scheduler (`sched.rs`).
//! Debug pins for the logic analyser:
//!
//!   D11 (OC1A)  toggled by Timer1 hardware at every tick (compare match)
//!   D22         toggled by the tick ISR in software
//!   D23–D25     the running task's ID in binary (`bench-preempt`: D25 is set by
//!               the running task itself)
//!   D26         high while the CPU is awake (raised by the tick and UART vectors,
//!               lowered by the idle task before `sleep`)
//!
//! See README.md for the roadmap and the measurement tools.

#![no_std]
#![no_main]
#![feature(asm_experimental_arch)]
// The demo's UART handlers (uart.rs) are `extern "avr-interrupt"` functions.
#![cfg_attr(not(feature = "bench"), feature(abi_avr_interrupt))]
// The benchmark only needs yield, the inversion scenario only locks and the overflow
// test only sleeps: the rest of the kernel and drivers (`top`'s helpers, the LED, the
// queue) goes unused there.
#![cfg_attr(
    any(
        feature = "bench",
        feature = "inversion",
        feature = "overflow",
        feature = "prims",
        feature = "watchdog",
        feature = "suspend",
        feature = "pid"
    ),
    allow(dead_code)
)]

const _: () = assert!(
    cfg!(feature = "bench") as u8
        + cfg!(feature = "inversion") as u8
        + cfg!(feature = "overflow") as u8
        + cfg!(feature = "prims") as u8
        + cfg!(feature = "watchdog") as u8
        + cfg!(feature = "suspend") as u8
        + cfg!(feature = "pid") as u8
        <= 1,
    "`bench`, `inversion`, `overflow`, `prims`, `watchdog`, `suspend` and `pid` each replace the demo; build one at a time"
);

#[cfg(feature = "bench")]
mod bench;
#[cfg(not(any(
        feature = "bench",
        feature = "inversion",
        feature = "overflow",
        feature = "prims",
        feature = "watchdog",
        feature = "suspend",
        feature = "pid"
    )))]
mod demo;
#[cfg(feature = "inversion")]
mod inversion;
mod led;
#[cfg(feature = "overflow")]
mod overflow;
#[cfg(feature = "prims")]
mod prims;
mod probe;
mod sched;
mod tick;
#[cfg(not(feature = "bench"))]
mod timers;
mod uart;
#[cfg(not(feature = "bench"))]
mod watchdog;
#[cfg(feature = "watchdog")]
mod watchdog_test;
#[cfg(feature = "suspend")]
mod suspend;
#[cfg(feature = "pid")]
mod pid;

use arduino_hal::prelude::*;
use panic_halt as _;

const BAUD: u32 = 57_600;
const MODE: &str = if cfg!(feature = "bench-preempt") {
    "bench-preempt"
} else if cfg!(feature = "bench") {
    "bench"
} else if cfg!(feature = "inversion") {
    "inversion"
} else if cfg!(feature = "overflow") {
    "overflow"
} else if cfg!(feature = "prims") {
    "prims"
} else if cfg!(feature = "watchdog") {
    "watchdog"
} else if cfg!(feature = "suspend") {
    "suspend"
} else if cfg!(feature = "pid") {
    "pid"
} else {
    "M5 demo"
};

#[arduino_hal::entry]
fn main() -> ! {
    let dp = arduino_hal::Peripherals::take().unwrap();
    let mut serial = uart::Uart0::new(dp.USART0, BAUD);
    let led = led::Led::new(dp.PORTB);
    probe::init(dp.PORTA);
    tick::init(dp.TC1);

    let (ubrr, baud) = (serial.ubrr(), serial.actual_baud());
    ufmt::uwriteln!(
        &mut serial,
        "mega-rtos {}: {} tasks, {} ms slices, UART {} baud (UBRR0={})",
        MODE,
        sched::TASKS,
        sched::SLICE,
        baud,
        ubrr
    )
    .unwrap_infallible();

    // If the task watchdog caused this restart, its note says which task was late.
    // SAFETY: interrupts are still off.
    #[cfg(not(feature = "bench"))]
    unsafe { watchdog::disable() };
    #[cfg(not(feature = "bench"))]
    if let Some((task, deadline, noticed)) = watchdog::take_note() {
        ufmt::uwriteln!(
            &mut serial,
            "watchdog reset: task {} missed its check-in (deadline tick {}, noticed at {})",
            task,
            deadline,
            noticed
        )
        .unwrap_infallible();
    }

    // SAFETY: interrupts are still off, so main is the only code running.
    unsafe {
        #[cfg(not(feature = "bench"))]
        sched::start_run_clock(dp.TC3);
        #[cfg(not(any(
        feature = "bench",
        feature = "inversion",
        feature = "overflow",
        feature = "prims",
        feature = "watchdog",
        feature = "suspend",
        feature = "pid"
    )))]
        demo::spawn(led, serial);
        #[cfg(feature = "prims")]
        {
            drop(led);
            prims::spawn(serial);
        }
        #[cfg(feature = "overflow")]
        {
            drop(led);
            overflow::spawn(serial);
        }
        #[cfg(feature = "watchdog")]
        {
            drop(led);
            watchdog_test::spawn(serial);
        }
        #[cfg(feature = "suspend")]
        {
            drop(led);
            suspend::spawn(serial);
        }
        #[cfg(feature = "pid")]
        {
            drop(led);
            pid::spawn(serial);
        }
        #[cfg(feature = "inversion")]
        {
            drop(led);
            inversion::spawn(serial);
        }
        #[cfg(feature = "bench")]
        {
            drop(led);
            bench::spawn(serial, dp.TC3);
        }
        avr_device::interrupt::enable();
    }
    sched::start()
}
