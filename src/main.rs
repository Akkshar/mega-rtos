//! mega-rtos, milestone M0: prove the toolchain end to end.
//!
//! Blinks the on-board LED (D13 = PB7) and prints a counter over USB serial
//! at 57600 baud. Later milestones replace `arduino_hal` with your own
//! register-level drivers and grow this into a preemptive scheduler.
//! See README.md for the roadmap.

#![no_std]
#![no_main]

use arduino_hal::prelude::*;
use panic_halt as _;

#[arduino_hal::entry]
fn main() -> ! {
    let dp = arduino_hal::Peripherals::take().unwrap();
    let pins = arduino_hal::pins!(dp);
    let mut serial = arduino_hal::default_serial!(dp, pins, 57600);
    let mut led = pins.d13.into_output();

    ufmt::uwriteln!(&mut serial, "mega-rtos M0: toolchain OK").unwrap_infallible();

    let mut n: u32 = 0;
    loop {
        led.toggle();
        ufmt::uwriteln!(&mut serial, "tick {}", n).unwrap_infallible();
        n = n.wrapping_add(1);
        arduino_hal::delay_ms(500);
    }
}
