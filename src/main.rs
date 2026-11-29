//! mega-rtos, milestone M1: our own GPIO and UART drivers.
//!
//! Same behaviour as M0 (blink D13, print a counter at 57600 baud), but the LED and
//! the serial port are now driven through their registers (`led.rs`, `uart.rs`)
//! instead of `arduino_hal`'s pin and serial types. `arduino_hal` still provides the
//! entry point, the peripheral singletons and `delay_ms`; M2 replaces the delay with
//! a timer interrupt. See README.md for the roadmap.

#![no_std]
#![no_main]

mod led;
mod uart;

use arduino_hal::prelude::*;
use panic_halt as _;

const BAUD: u32 = 57_600;

#[arduino_hal::entry]
fn main() -> ! {
    let dp = arduino_hal::Peripherals::take().unwrap();
    let mut serial = uart::Uart0::new(dp.USART0, BAUD);
    let mut led = led::Led::new(dp.PORTB);

    // Baud error in hundredths of a percent, integer-only (no floats on this CPU).
    let actual = serial.actual_baud();
    let err = (actual as i32 - BAUD as i32) * 10_000 / BAUD as i32;
    let sign = if err < 0 { "-" } else { "+" };
    let err = err.unsigned_abs();
    ufmt::uwriteln!(&mut serial, "mega-rtos M1: own GPIO + UART drivers").unwrap_infallible();
    ufmt::uwriteln!(
        &mut serial,
        "UBRR0={} -> {} baud ({}{}.{}{}% vs {})",
        serial.ubrr(),
        actual,
        sign,
        err / 100,
        (err / 10) % 10,
        err % 10,
        BAUD
    )
    .unwrap_infallible();

    let mut n: u32 = 0;
    loop {
        led.toggle();
        ufmt::uwriteln!(&mut serial, "tick {}", n).unwrap_infallible();
        n = n.wrapping_add(1);
        arduino_hal::delay_ms(500);
    }
}
