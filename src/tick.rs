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
/// Timer1 counts per 1 ms tick.
const PERIOD_COUNTS: u16 = OCR1A + 1;

/// Ticks since `init`. A `u32` is four bytes on an 8-bit CPU, so reading it takes
/// four loads; if the ISR fired between them, a reader would see half an old value and
/// half a new one. The `Mutex` only hands out the cell inside `interrupt::free`,
/// i.e. with interrupts off, so a torn read can't compile.
static TICKS: Mutex<Cell<u32>> = Mutex::new(Cell::new(0));
/// 0 while the running period is a plain 1 ms one (OCR1A = 249). Otherwise OCR1A has
/// been moved (`stretch_until`, `cut_stretch`), and the tick that ends the period adds
/// END to TICKS instead of 1 and puts OCR1A back.
static END: Mutex<Cell<u8>> = Mutex::new(Cell::new(0));
/// Timer1 counts of the running period already credited to TICKS by `cut_stretch`, so
/// `stamp` measures from the right place. 0 unless END is 1 after a cut.
static OFFSET: Mutex<Cell<u16>> = Mutex::new(Cell::new(0));
/// 255 periods of 250 counts end at count 63 749, which still fits OCR1A's 16 bits (and
/// keeps idle's gaps between run-time charges under Timer3's wrap; see sched.rs).
const MAX_PERIOD: u8 = 255;
/// Times `cut_stretch` found that the counter had passed the period's new end before it
/// could move it there (wraps). Only the prims image reads it, to show its sweep reaches
/// that case.
static CAUGHT: Mutex<Cell<u16>> = Mutex::new(Cell::new(0));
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

/// Counts the tick that just came. Called from the tick ISR, where interrupts are
/// already off; `free` just supplies the critical-section token the Mutex wants.
///
/// A period that ran longer than 1 ms (END != 0) takes the out-of-line path. The check
/// is the only thing tickless idle costs the ticks that interrupt a busy task: a load,
/// a test and a branch.
pub fn advance() {
    let long = interrupt::free(|cs| {
        let irqs = INTERRUPTS.borrow(cs);
        irqs.set(irqs.get().wrapping_add(1));
        let long = END.borrow(cs).get() != 0;
        if !long {
            let ticks = TICKS.borrow(cs);
            ticks.set(ticks.get().wrapping_add(1));
        }
        long
    });
    // Called outside the closure: a call inside it would make the compiler keep the
    // saved SREG in a callee-saved register, one more push and pop on every tick.
    if long {
        end_long_period();
    }
}

/// Credits the rest of a stretched or cut period and goes back to 1 ms periods.
#[cold]
#[inline(never)]
fn end_long_period() {
    interrupt::free(|cs| {
        let ticks = TICKS.borrow(cs);
        ticks.set(ticks.get().wrapping_add(END.borrow(cs).replace(0) as u32));
        OFFSET.borrow(cs).set(0);
        // The counter restarted from 0 at the compare match a few µs ago, so it is still
        // far below 249 and can't miss the new, nearer match.
        // SAFETY: only this module writes OCR1A, always with interrupts off.
        unsafe { TC1::steal() }.ocr1a().write(|w| w.set(OCR1A));
    });
}

/// Tickless idle: makes the running period end at tick `wake` instead of after 1 ms, or
/// after MAX_PERIOD ms if `wake` is further away. The idle task calls this right before
/// it sleeps, with interrupts off, so the CPU sleeps straight through the ticks that
/// would only have found nothing to do.
///
/// The count stays exact. Timer1 keeps counting the same 4 µs steps; the compare match
/// just comes N · 250 counts after the period began instead of 250, and `advance` then
/// adds N to TICKS. No time is estimated, so the clock can't drift.
///
/// Tasks only ever run in 1 ms periods with TICKS up to date: the tick ends a stretch
/// before it wakes anyone, and an interrupt handler that wakes a task first calls
/// `cut_stretch`. So nothing can move the scheduler's next wake-up earlier while a stretch
/// runs.
pub fn stretch_until(wake: u32) {
    interrupt::free(|cs| {
        // Already stretched: another interrupt (the UART's) woke the CPU and then let
        // idle carry on. The period still ends where it should.
        if END.borrow(cs).get() != 0 {
            return;
        }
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
        END.borrow(cs).set(n);
        // With interrupts off, the 1 ms compare match may have come already: then the
        // counter has wrapped, the tick is pending and must count as 1 ms. Checking after
        // the write leaves no gap for a match to slip through unnoticed.
        if tc1.tifr1().read().ocf1a().bit_is_set() {
            tc1.ocr1a().write(|w| w.set(OCR1A));
            END.borrow(cs).set(0);
        }
    });
}

/// For an interrupt handler that has just woken a task while the CPU was idle in a
/// stretched period: credits the whole milliseconds that have passed, so `now()` is
/// right for the woken task, and moves the period's end to the next millisecond, so it
/// gets its 1 ms ticks from then on. Interrupts are off.
///
/// The counter keeps running while this works. If it passes the next boundary before
/// OCR1A has moved there, the compare match never comes (the counter would run on to
/// 65 535), so after the write it reads the counter again, and then credits that
/// millisecond too and ends the period at the boundary after.
///
/// Inlined into each of its callers (`sched::wake_from_isr`, `sched::notify_from_isr`):
/// as a call of its own it saves its own registers, and the receive interrupt's wake
/// was 1.4 us slower that way (README, "Sending to a queue from an interrupt").
#[inline(always)]
pub fn cut_stretch() {
    interrupt::free(|cs| {
        // END is 0 in a 1 ms period and 1 in one this has already cut, which ends at the
        // next boundary anyway. From 2 up the period is a stretch, so OFFSET is 0 and
        // the counter counts from the last tick.
        if END.borrow(cs).get() < 2 {
            return;
        }
        // SAFETY: only this module writes OCR1A, always with interrupts off.
        let tc1 = unsafe { TC1::steal() };
        let t = tc1.tcnt1().read().bits();
        // Checked after the read: if the flag is still clear, `t` is from before any wrap.
        if tc1.tifr1().read().ocf1a().bit_is_set() {
            return; // the stretch has just ended; the pending tick credits all of it
        }
        // The whole ms in `t`: `done` ms end at count `at`. No `t / 250`: the AVR has no
        // divide instruction, and LLVM's multiply by the reciprocal calls a 32-bit
        // software multiply. t / 256 is at most 6 short of t / 250 for t < 64 000, so
        // start there and take the remainder down by 4, 2 and 1 ms. (A loop stepping
        // 1 ms at a time gets turned back into the division.)
        let mut done = t >> 8;
        let mut at = done * PERIOD_COUNTS;
        if t - at >= 4 * PERIOD_COUNTS {
            done += 4;
            at += 4 * PERIOD_COUNTS;
        }
        if t - at >= 2 * PERIOD_COUNTS {
            done += 2;
            at += 2 * PERIOD_COUNTS;
        }
        if t - at >= PERIOD_COUNTS {
            done += 1;
            at += PERIOD_COUNTS;
        }
        // End the period at the next boundary. In the stretch's last ms OCR1A is there
        // already, and the write changes nothing.
        let mut last = at + OCR1A;
        tc1.ocr1a().write(|w| w.set(last));
        // Still at `last` or below: the match will come. Past it: the counter got there
        // before the write, and in CTC mode a match would have sent it back to 0.
        if tc1.tcnt1().read().bits() > last {
            done += 1;
            at += PERIOD_COUNTS;
            last += PERIOD_COUNTS;
            tc1.ocr1a().write(|w| w.set(last));
            let caught = CAUGHT.borrow(cs);
            caught.set(caught.get().wrapping_add(1));
        }
        let ticks = TICKS.borrow(cs);
        ticks.set(ticks.get().wrapping_add(done as u32));
        OFFSET.borrow(cs).set(at);
        END.borrow(cs).set(1);
    });
}

/// See CAUGHT.
#[allow(dead_code)]
pub fn boundaries_caught() -> u16 {
    interrupt::free(|cs| CAUGHT.borrow(cs).get())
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

impl Stamp {
    /// The moment tick `t` began (when `now()` became `t`), for timing how late
    /// something due at `t` ran.
    #[allow(dead_code)]
    pub fn of_tick(t: u32) -> Stamp {
        Stamp { ticks: t, counts: 0 }
    }

    /// The tick running `counts` Timer1 counts after this stamp, and how many counts
    /// into it. Worked out from the stamp alone, so it can check `now()` (prims.rs).
    #[cfg(feature = "prims")]
    pub fn tick_after(self, counts: u16) -> (u32, u16) {
        let c = self.counts + counts;
        (self.ticks.wrapping_add((c / PERIOD_COUNTS) as u32), c % PERIOD_COUNTS)
    }
}

pub fn stamp() -> Stamp {
    interrupt::free(|cs| {
        // SAFETY: read-only access to registers `init` configured. 16-bit timer reads
        // go through a shared TEMP register, which is why this runs with interrupts off.
        let tc1 = unsafe { TC1::steal() };
        let raw = tc1.tcnt1().read().bits();
        let ticks = TICKS.borrow(cs).get();
        // With interrupts off, the counter can have wrapped while the tick ISR is still
        // pending. Then the tick count is a period behind the counter: correct it.
        if tc1.tifr1().read().ocf1a().bit_is_set() && raw < OCR1A / 2 {
            let end = END.borrow(cs).get();
            let period = if end == 0 { 1 } else { end as u32 };
            return Stamp { ticks: ticks.wrapping_add(period), counts: raw };
        }
        // Counts since TICKS: after `cut_stretch` that is not where the period began.
        Stamp { ticks, counts: raw - OFFSET.borrow(cs).get() }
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
