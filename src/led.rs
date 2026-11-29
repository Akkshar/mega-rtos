//! The on-board LED (D13 = PB7), driven straight through the port registers.
//!
//! Every AVR I/O port has three registers:
//! - DDRx  (Data Direction): 1 = output, 0 = input
//! - PORTx (output latch):   the level driven on an output pin
//! - PINx  (input):          the level read back from the pin
//!
//! Writing a 1 to a PINx bit *toggles* that PORTx bit in hardware (datasheet, I/O-Ports,
//! "Toggling the Pin"). That makes `toggle()` one store instead of a read-modify-write,
//! so it can't race with an interrupt that touches another pin on the same port.

use arduino_hal::pac::PORTB;

pub struct Led {
    port: PORTB,
}

impl Led {
    /// Takes ownership of port B so nothing else can reconfigure it behind our back.
    pub fn new(port: PORTB) -> Self {
        // Only PB7 becomes an output; modify() keeps the other DDRB bits as they were.
        port.ddrb().modify(|_, w| w.pb7().set_bit());
        Led { port }
    }

    pub fn toggle(&mut self) {
        // A 1 in PINB7 flips PORTB7; the zeros written to the other bits do nothing.
        self.port.pinb().write(|w| w.pb7().set_bit());
    }
}
