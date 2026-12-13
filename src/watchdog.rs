//! The task watchdog (README, "Task watchdog"). A task that calls `watch` must `check_in` at
//! least once per period. The tick handler asks the kernel crate's `Watch` table every
//! 100 ms or so; while every watched task is on time it resets the hardware watchdog, which
//! would otherwise restart the board after about half a second. When a task is late, it
//! leaves a note in RAM that a restart doesn't clear and restarts the board at once; the next
//! boot prints the note (`take_note`). The reset cause can't be read instead: the Mega's
//! bootloader clears MCUSR before the application starts.
//!
//! A hang with interrupts off stops the tick as well: the hardware watchdog then restarts the
//! board after about 0.5 s, without a note. Images that watch no task never turn it on, and the
//! benchmarks leave the module out, so nothing they time changes.

// Only the `watchdog` image watches a task so far; the demo carries just the tick hook, which
// returns at once until a task asks to be watched.
#![cfg_attr(not(feature = "watchdog"), allow(dead_code))]

use crate::{sched, tick};
use avr_device::interrupt;
use core::arch::asm;
use core::mem::MaybeUninit;
use kernel::Watch;

/// Ticks between two looks at the table, and so between two resets of the hardware watchdog.
/// Idle never stretches the tick past the next look (`cap`), so a task that misses its
/// deadline is noticed within this many ms of it.
const CHECK_EVERY: u32 = 100;
const MAGIC: u32 = 0x5744_4F47; // "WDOG"

static mut WATCH: Watch<{ sched::TASKS }> = Watch::new();
static mut ARMED: bool = false;
static mut LAST_CHECK: u32 = 0;

#[repr(C)]
#[derive(Clone, Copy)]
struct Note {
    magic: u32,
    deadline: u32,
    noticed: u32,
    check: u32,
    task: u8,
}

impl Note {
    const ZERO: Note = Note { magic: 0, deadline: 0, noticed: 0, check: 0, task: 0 };

    fn sum(&self) -> u32 {
        self.magic ^ self.deadline ^ self.noticed.rotate_left(7) ^ u32::from(self.task) ^ 0xA5A5_5A5A
    }
}

// The note lives at `__heap_start`, the first byte past every section the startup code fills
// or clears (the linker script defines it; nothing here uses a heap), so a restart leaves it as
// it was. A static in a `.noinit` section would do the same, but rustc marks that section LOAD,
// and the ELF that avrdude flashes would then carry bytes for an address in RAM.
unsafe extern "C" {
    static mut __heap_start: MaybeUninit<Note>;
}

/// Only ever read and written through volatile accesses.
fn note() -> *mut Note {
    (&raw mut __heap_start).cast::<Note>() // only the address: no access yet
}

/// Watches the calling task: from now on it must call `check_in` at least every `period_ms`.
/// The first call turns the hardware watchdog on.
pub fn watch(period_ms: u32) {
    interrupt::free(|_| unsafe {
        // SAFETY: interrupts are off; only this module touches WATCH, ARMED and LAST_CHECK.
        (*&raw mut WATCH).watch(sched::current(), period_ms, tick::now());
        if !ARMED {
            ARMED = true;
            LAST_CHECK = tick::now();
            enable();
        }
    })
}

/// The calling task is alive: its next deadline is a period from now.
pub fn check_in() {
    // SAFETY: as in `watch`.
    interrupt::free(|_| unsafe { (*&raw mut WATCH).check_in(sched::current(), tick::now()) })
}

/// Stops watching the calling task, before it waits on purpose for longer than its period.
/// `watch` again afterwards starts a fresh period.
pub fn unwatch() {
    // SAFETY: as in `watch`.
    interrupt::free(|_| unsafe { (*&raw mut WATCH).unwatch(sched::current()) })
}

/// Stops watching `task`, which is being deleted and will never check in again.
/// Interrupts must be off.
#[allow(dead_code)]
pub unsafe fn forget(task: usize) {
    // SAFETY: interrupts are off; only this module touches WATCH.
    unsafe { (*&raw mut WATCH).unwatch(task) }
}

/// WDTCSR (0x60) can only be changed within four cycles of writing WDCE and WDE to it, so the
/// two stores are one piece of assembly rather than two register writes the compiler might
/// pull apart. Interrupts must be off.
macro_rules! wdtcsr {
    ($value:expr) => {
        asm!("wdr", "sts 0x60, {ce}", "sts 0x60, {v}", ce = in(reg) 0x18u8, v = in(reg) $value)
    };
}

/// System reset after 0.5 s without a `wdr` (WDE, WDP2 and WDP0).
unsafe fn enable() {
    unsafe { wdtcsr!(0x0Du8) };
}

/// For `main`, interrupts off: the watchdog off, as the bootloader leaves it. WDRF in MCUSR
/// (0x34) would keep it on, so that is cleared first.
pub unsafe fn disable() {
    unsafe {
        asm!("out 0x34, {z}", z = in(reg) 0u8);
        wdtcsr!(0u8);
    }
}

/// For idle, before it stretches the tick (interrupts off): `wake`, or the next look at the
/// table if that comes first. Without it, a tick stretched to 255 ms while every task waits
/// would let a missed deadline go unnoticed for up to 255 ms instead of 100.
#[inline(always)]
pub fn cap(wake: u32) -> u32 {
    // SAFETY: interrupts are off.
    unsafe {
        if !ARMED {
            return wake;
        }
        let look = LAST_CHECK.wrapping_add(CHECK_EVERY);
        if (look.wrapping_sub(wake) as i32) < 0 { look } else { wake }
    }
}

/// From the tick handler (interrupts off): one comparison on most ticks.
#[inline(always)]
pub fn on_tick() {
    // SAFETY: interrupts are off.
    unsafe {
        if ARMED && tick::now().wrapping_sub(LAST_CHECK) >= CHECK_EVERY {
            check();
        }
    }
}

#[cold]
#[inline(never)]
unsafe fn check() {
    let now = tick::now();
    unsafe {
        LAST_CHECK = now;
        match (*&raw const WATCH).overdue(now) {
            None => asm!("wdr"),
            Some((task, deadline)) => {
                let mut note = Note { magic: MAGIC, deadline, noticed: now, check: 0, task: task as u8 };
                note.check = note.sum();
                self::note().write_volatile(note);
                // The shortest timeout (16 ms), then wait for it with interrupts off.
                wdtcsr!(0x08u8);
                loop {}
            }
        }
    }
}

/// What the watchdog noted before the last restart, if it caused it: the late task, its
/// deadline and the tick it was noticed on. Clears the note. For `main`, interrupts off.
pub fn take_note() -> Option<(usize, u32, u32)> {
    // SAFETY: interrupts are off and the scheduler hasn't started.
    unsafe {
        let note = self::note().read_volatile();
        self::note().write_volatile(Note::ZERO);
        (note.magic == MAGIC && note.check == note.sum())
            .then_some((usize::from(note.task), note.deadline, note.noticed))
    }
}
