//! Debug pins on port A for the logic analyser.
//!
//!   D22 (PA0)        toggles on every tick: each edge is one tick
//!   D23–D25 (PA1–3)  the running task's ID in binary, updated on every switch
//!
//! Every function here must be called with interrupts off: the scheduler and the tick
//! ISR are the only callers, and both run that way.

use arduino_hal::pac::PORTA;

pub fn init(porta: PORTA) {
    porta
        .ddra()
        .modify(|_, w| w.pa0().set_bit().pa1().set_bit().pa2().set_bit().pa3().set_bit());
}

pub fn toggle_tick() {
    // SAFETY: `init` consumed PORTA; the callers serialise access by running with
    // interrupts off. A 1 written to PINA0 flips only PA0.
    unsafe { PORTA::steal() }.pina().write(|w| w.pa0().set_bit());
}

pub fn show_task(id: usize) {
    // SAFETY: as above; read-modify-write is safe because nothing can interleave.
    unsafe { PORTA::steal() }
        .porta()
        .modify(|_, w| w.pa1().bit(id & 1 != 0).pa2().bit(id & 2 != 0).pa3().bit(id & 4 != 0));
}
