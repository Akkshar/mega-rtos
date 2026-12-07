//! The system tick: Timer1 raises a compare-match interrupt every millisecond, or less
//! often while the idle task has nothing to wake up for (tickless idle, `stretch_until`).
//!
//! Timer1 is a 16-bit counter clocked from F_CPU through a prescaler. In CTC mode
//! ("Clear Timer on Compare", WGM1 = 0b0100) it counts 0, 1, … OCR1A, then wraps to 0
//! and raises the compare-match interrupt. So the tick rate is
//!
//!     F_CPU / (prescaler · (OCR1A + 1)) = 16 MHz / (64 · 250) = 1000 Hz
//!
//! Since M4 the interrupt handler lives in `sched.rs`: every tick is also a chance to
//! preempt the running task. It calls `advance()` to count the tick.
//!
//! The timer also toggles D11 (OC1A) *in hardware* at every compare match, with no
//! software involved. The handler toggles D22 in software, so on a logic analyser the
//! gap between a D11 edge and the next D22 edge is the interrupt latency: the CPU
//! finishing its current instruction, the vector jump, the context save and the call
//! into `on_tick`.

use crate::uart::F_CPU;
use arduino_hal::pac::{PORTB, TC1};
use avr_device::interrupt::{self, Mutex};
use core::cell::Cell;

pub const HZ: u32 = 1000;
const PRESCALER: u32 = 64;
const OCR1A: u16 = (F_CPU / PRESCALER / HZ - 1) as u16; // 249

/// Ticks since `init`. A `u32` is four bytes on an 8-bit CPU, so reading it takes
/// four loads; if the ISR fired between them, a reader would see half an old value and
/// half a new one. The `Mutex` only hands out the cell inside `interrupt::free`,
/// i.e. with interrupts off, so a torn read can't compile.
static TICKS: Mutex<Cell<u32>> = Mutex::new(Cell::new(0));
/// How long the running tick period is, in ms: 1, or up to MAX_PERIOD while the idle
/// task has stretched it.
static PERIOD: Mutex<Cell<u8>> = Mutex::new(Cell::new(1));
/// 255 periods of 250 counts end at count 63 749, which still fits OCR1A's 16 bits.
const MAX_PERIOD: u8 = 255;
/// Tick interrupts so far (wraps). Only `report` reads it, as a per-second difference,
/// so 16 bits are enough and cheaper to count than 32.
static INTERRUPTS: Mutex<Cell<u16>> = Mutex::new(Cell::new(0));

pub fn init(tc1: TC1) {
    // OC1A is PB5 (D11). The pin needs to be an output for the timer to drive it.
    // SAFETY: `Led` owns port B but only ever touches PB7, and this runs before
    // interrupts are enabled, so this read-modify-write can't race with anything.
    unsafe { PORTB::steal() }.ddrb().modify(|_, w| w.pb5().set_bit());

    // WGM1 is split across two registers: WGM11:10 in TCCR1A, WGM13:12 in TCCR1B.
    // CTC with OCR1A as TOP is mode 4 = 0b0100. COM1A = toggle OC1A on compare match.
    tc1.tccr1a().write(|w| w.wgm1().set(0b00).com1a().match_toggle());
    tc1.ocr1a().write(|w| w.set(OCR1A));
    tc1.tcnt1().write(|w| w.set(0));
    // Writing the clock-select bits is what starts the counter, so it goes last.
    tc1.tccr1b().write(|w| w.wgm1().set(0b01).cs1().prescale_64());
    tc1.timsk1().write(|w| w.ocie1a().set_bit());
}

/// Counts one tick. Called from the tick ISR, where interrupts are already off;
/// `free` just supplies the critical-section token the Mutex wants.
pub fn advance() {
    interrupt::free(|cs| {
        let ticks = TICKS.borrow(cs);
        ticks.set(ticks.get().wrapping_add(1));
        let irqs = INTERRUPTS.borrow(cs);
        irqs.set(irqs.get().wrapping_add(1));
    });
}

/// Called by the tick ISR after `advance` whenever the idle task was running, the only
/// time the period that just ended can have been stretched. Counts the rest of it, goes
/// back to 1 ms periods and returns the period's length in ms.
///
/// Keeping this out of `advance` means the ticks that interrupt a busy task (and decide
/// preemption) don't pay for tickless idle; folded into `advance`, it cost each of them
/// 9 cycles. The price moves to the end of a stretch, which updates TICKS twice: waking
/// a sleeper from idle takes ~28 cycles longer than with the folded version.
pub fn end_stretch() -> u8 {
    interrupt::free(|cs| {
        let period = PERIOD.borrow(cs).replace(1);
        if period != 1 {
            // The counter restarted from 0 at the compare match a few µs ago, so it is
            // still far below 249 and can't miss the new, nearer match.
            // SAFETY: only this module writes OCR1A, always with interrupts off.
            unsafe { TC1::steal() }.ocr1a().write(|w| w.set(OCR1A));
            let ticks = TICKS.borrow(cs);
            ticks.set(ticks.get().wrapping_add(period as u32 - 1));
        }
        period
    })
}

/// Tickless idle: makes the running period end at tick `wake` instead of after 1 ms, or
/// after MAX_PERIOD ms if `wake` is further away. The idle task calls this right before
/// it sleeps, with interrupts off, so the CPU sleeps straight through the ticks that
/// would only have found nothing to do.
///
/// The count stays exact. Timer1 keeps counting the same 4 µs steps; the compare match
/// just comes N · 250 counts after the period began instead of 250, and the ISR then
/// adds N to TICKS (`advance` 1, `end_stretch` the rest). No time is estimated, so the
/// clock can't drift.
///
/// This relies on the tick interrupt being the only thing that makes tasks Ready (the
/// UART is polled; no other interrupt is enabled), and on the tick that ends a stretch
/// going back to 1 ms. So only the idle task ever runs inside a stretched period, and
/// nothing can move NEXT_WAKE earlier while one runs. An interrupt that wakes a task
/// (UART receive, say) would first have to cut the stretch short at the next whole
/// millisecond.
pub fn stretch_until(wake: u32) {
    interrupt::free(|cs| {
        let ahead = wake.wrapping_sub(TICKS.borrow(cs).get()) as i32;
        if ahead <= 1 {
            return; // due at the end of this period anyway
        }
        let n = if ahead >= MAX_PERIOD as i32 { MAX_PERIOD } else { ahead as u8 };
        // SAFETY: only this module writes OCR1A, always with interrupts off.
        let tc1 = unsafe { TC1::steal() };
        // CTC mode doesn't buffer OCR1A: a write takes effect at once. Raising it is safe,
        // since the counter is somewhere in 0..=249 and still has to pass the new value.
        tc1.ocr1a().write(|w| w.set(n as u16 * (OCR1A + 1) - 1));
        PERIOD.borrow(cs).set(n);
        // With interrupts off, the 1 ms compare match may have come already: then the
        // counter has wrapped, the tick is pending and must count as 1 ms. Checking after
        // the write leaves no gap for a match to slip through unnoticed.
        if tc1.tifr1().read().ocf1a().bit_is_set() {
            tc1.ocr1a().write(|w| w.set(OCR1A));
            PERIOD.borrow(cs).set(1);
        }
    });
}

/// Tick interrupts so far, wrapping at 65 536.
pub fn interrupts() -> u16 {
    interrupt::free(|cs| INTERRUPTS.borrow(cs).get())
}

/// Milliseconds since `init` (one tick = 1 ms). Wraps after ~49.7 days.
pub fn now() -> u32 {
    interrupt::free(|cs| TICKS.borrow(cs).get())
}

/// Whether `deadline` has passed. The signed difference keeps working across the
/// u32 wrap-around.
pub fn reached(deadline: u32) -> bool {
    now().wrapping_sub(deadline) as i32 >= 0
}

/// A sub-millisecond timestamp: the tick count plus Timer1's live counter, which
/// advances every 64 CPU cycles (4 µs at 16 MHz).
#[derive(Clone, Copy)]
pub struct Stamp {
    ticks: u32,
    counts: u16,
}

const US_PER_COUNT: u32 = 1_000_000 * PRESCALER / F_CPU; // 4

pub fn stamp() -> Stamp {
    interrupt::free(|cs| {
        // SAFETY: read-only access to registers `init` configured. 16-bit timer reads
        // go through a shared TEMP register, which is why this runs with interrupts off.
        let tc1 = unsafe { TC1::steal() };
        let counts = tc1.tcnt1().read().bits();
        let mut ticks = TICKS.borrow(cs).get();
        // With interrupts off, the counter can have wrapped while the tick ISR is
        // still pending. Then the tick count is a period behind the counter: correct it.
        if tc1.tifr1().read().ocf1a().bit_is_set() && counts < OCR1A / 2 {
            ticks = ticks.wrapping_add(PERIOD.borrow(cs).get() as u32);
        }
        Stamp { ticks, counts }
    })
}

/// Microseconds from `from` to now, at 4 µs resolution.
pub fn elapsed_us(from: Stamp) -> u32 {
    let to = stamp();
    let counts = to.ticks.wrapping_sub(from.ticks) as i32 * (OCR1A as i32 + 1)
        + to.counts as i32
        - from.counts as i32;
    counts as u32 * US_PER_COUNT
}
