//! USART0 (pins D0/D1, wired to the USB-serial chip), configured register by register.
//!
//! The baud rate comes from a 12-bit divider, UBRR0. In double-speed mode (U2X0 = 1)
//! the datasheet's formula is
//!
//!     baud = F_CPU / (8 · (UBRR + 1))   ⇔   UBRR = F_CPU / (8 · baud) − 1
//!
//! UBRR has to be an integer, so most baud rates come out slightly off. A UART
//! resynchronises on every start bit, so roughly ±2 % total error between the two
//! ends still works. Double speed halves the divider step, which halves the worst-case
//! rounding error; that's why it's on.

use arduino_hal::pac::USART0;
use core::convert::Infallible;

pub const F_CPU: u32 = 16_000_000;

pub struct Uart0 {
    usart: USART0,
    ubrr: u16,
}

impl Uart0 {
    /// 8 data bits, no parity, 1 stop bit (8N1), transmitter and receiver enabled.
    pub fn new(usart: USART0, baud: u32) -> Self {
        let ubrr = ubrr_for(baud);

        // Write every control register in full: the bootloader ran USART0 at 115200
        // before jumping to us, so nothing can be assumed to be at its reset value.
        usart.ucsr0a().write(|w| w.u2x0().set_bit());
        usart.ubrr0().write(|w| w.set(ubrr));
        // UCSZ0 = 0b11 → 8-bit characters. The other fields are left at 0, which means
        // asynchronous mode, parity off and 1 stop bit.
        usart.ucsr0c().write(|w| w.ucsz0().chr8());
        usart.ucsr0b().write(|w| w.txen0().set_bit().rxen0().set_bit());

        Uart0 { usart, ubrr }
    }

    /// Busy-waits until the transmit buffer is free, then queues one byte.
    pub fn write_byte(&mut self, byte: u8) {
        // UDRE0 ("data register empty") is set once the previous byte has moved
        // from UDR0 into the shift register.
        while self.usart.ucsr0a().read().udre0().bit_is_clear() {}
        self.usart.udr0().write(|w| w.set(byte));
    }

    /// The baud rate the hardware really runs at, after UBRR's integer rounding.
    pub fn actual_baud(&self) -> u32 {
        F_CPU / (8 * (self.ubrr as u32 + 1))
    }

    pub fn ubrr(&self) -> u16 {
        self.ubrr
    }
}

/// UBRR rounded to the nearest integer: adding half a step (4 · baud) before the
/// division rounds instead of truncating.
const fn ubrr_for(baud: u32) -> u16 {
    ((F_CPU + 4 * baud) / (8 * baud) - 1) as u16
}

impl ufmt::uWrite for Uart0 {
    type Error = Infallible;

    fn write_str(&mut self, s: &str) -> Result<(), Infallible> {
        for &b in s.as_bytes() {
            self.write_byte(b);
        }
        Ok(())
    }
}
