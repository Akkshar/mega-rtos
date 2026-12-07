//! mega-rtos: a small preemptive RTOS for the Arduino Mega 2560, written from scratch.
//!
//! `main` sets up the hardware, hands it to the M5 demo (`demo.rs`), or with
//! `--features bench` or `bench-preempt` to a context-switch benchmark (`bench.rs`), or
//! with `--features inversion` to the priority-inversion scenario (`inversion.rs`), and
//! starts the scheduler (`sched.rs`). Debug pins for the logic analyser:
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
// The benchmark only needs yield and the inversion scenario only locks: the rest of
// the kernel and drivers (sleep, `top`'s helpers, the LED) goes unused there.
#![cfg_attr(any(feature = "bench", feature = "inversion"), allow(dead_code))]

#[cfg(all(feature = "bench", feature = "inversion"))]
compile_error!("`inversion` replaces the demo; build it without the bench features");

#[cfg(feature = "bench")]
mod bench;
#[cfg(not(any(feature = "bench", feature = "inversion")))]
mod demo;
#[cfg(feature = "inversion")]
mod inversion;
mod led;
mod probe;
mod sched;
mod tick;
mod uart;

use arduino_hal::prelude::*;
use panic_halt as _;

const BAUD: u32 = 57_600;
const MODE: &str = if cfg!(feature = "bench-preempt") {
    "bench-preempt"
} else if cfg!(feature = "bench") {
    "bench"
} else if cfg!(feature = "inversion") {
    "inversion"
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

    // SAFETY: interrupts are still off, so main is the only code running.
    unsafe {
        #[cfg(not(feature = "bench"))]
        sched::start_run_clock(dp.TC3);
        #[cfg(not(any(feature = "bench", feature = "inversion")))]
        demo::spawn(led, serial);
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
