//! M5: a preemptive fixed-priority scheduler with sleep, semaphores, mutexes, message
//! queues and an idle task.
//!
//! Every task is Ready, Sleeping (until a tick count) or Blocked (on a semaphore, a
//! mutex, a queue or another wait channel). The scheduler always runs the highest-priority Ready
//! task; tasks of equal priority take turns, `SLICE` ticks each. The idle task has
//! priority 0 and never blocks, so there is always something to run, and it puts the
//! CPU to sleep until the next interrupt.
//!
//! A task's priority is the one it was spawned with, except while a higher-priority
//! task waits for a `Mutex` it holds: then it runs at the waiter's priority (priority
//! inheritance, see `Mutex`).
//!
//! The decisions (who runs next, the sleeper list, wait channels, semaphore counts,
//! mutex ownership and inheritance, queue contents) live in the `kernel` crate (`kernel/`), which builds
//! for the PC too and is unit-tested there. This module keeps one `kernel::Sched` in a
//! static and does the mechanism around it: critical sections, stacks, registers, the
//! tick, switching.
//!
//! A switch pushes the outgoing task's CPU state onto its own stack, stores the
//! stack pointer, loads the next task's stack pointer and pops *its* state back. Since
//! the program counter is on the stack too (as a return address), `ret` lands wherever
//! that task stopped. A context switch is just "swap SP".
//!
//! Saved frame, from the top of a task's stack downwards (38 bytes):
//!
//!   return address  3 bytes   the ATmega2560's PC is 17 bits, so `call` pushes 3
//!   r0              1
//!   SREG            1          status flags, including I (interrupts enabled)
//!   r1 … r31        31
//!   RAMPZ, EIND     2          extended address bits for flash reads / indirect calls
//!
//! That is the whole frame. `yield_now` saves a short one (22 bytes) instead:
//!
//!   return address  3 bytes
//!   SREG            1
//!   r2 … r17        16         the registers a called function must preserve
//!   r28, r29        2
//!
//! A call to `yield_now` is an ordinary call, so the compiler already treats r0, r18–r27
//! and r30–r31 as destroyed by it and keeps r1 at 0 around it. RAMPZ and EIND are left
//! out too: nothing after the C runtime's start-up writes them (checked in the
//! disassembly), so every task sees the same values. `SHORT` records which kind each
//! suspended task left; `next_task` returns it beside the next task's SP, and the
//! restore pops the matching frame. Both end the same way, restore SREG, then `ret`, so
//! any way into a switch can resume a task that any other one suspended.
//!
//! - `yield_now()`: the task calls it; the short frame's return address is the caller.
//! - the tick ISR: `__vector_17` saves the frame itself, so its return address is the
//!   PC the CPU pushed when the interrupt hit. The CPU cleared I to enter the handler,
//!   so the SREG it saved has I clear; `on_tick` sets I in that saved copy, because the
//!   task had interrupts on (or the tick couldn't have fired). Restoring SREG gives the
//!   task its interrupts back, and the handler ends in `ret`, never `reti`.
//! - INT6, the switch request from interrupt handlers (below): the same as the tick.
//!
//! Until 2026-12-08 the handler was FreeRTOS's AVR arrangement: `call preempt; reti`,
//! so a preempted task resumed through `yield_now`'s `ret` into that `reti`. On this
//! board's ATmega2560 at 16 MHz, that path crashed whenever the resumed task's first
//! instruction was `cli` or `sei` (a preemption just after a critical section, followed
//! straight away by the next one). At 8 MHz the same firmware survived it every time,
//! so it is a timing margin in the chip, not a race in this code. README, "The bench
//! reset bug", has the hunt.
//!
//! Every switch first checks the stack guard of the task it leaves (`check_stack`), and
//! stops the system with a report if that task got within GUARD bytes of the end of its
//! stack.
//!
//! Every blocking call has a variant that gives up after a number of milliseconds
//! (`take_timeout`, `lock_timeout`, `send_timeout`, `receive_timeout`), FreeRTOS's
//! `xTicksToWait`. The task waits as usual and also goes on the sleeper list with a
//! deadline; whichever comes first takes it off both (the `kernel` crate's `Timed`).
//!
//! `sleep_until`, `Semaphore::take` and `Semaphore::give` (and the mutex and queue
//! operations) change task states and then yield *inside* `interrupt::free`. The yield saves SREG with I clear, so when the task
//! is switched back in it is still inside its critical section, and the tick can't
//! slip in between "mark myself sleeping" and "switch away".
//!
//! Interrupt handlers can wake tasks too: `Queue::send_from_isr` (the UART's receive
//! side), `notify_from_isr` (its transmit side), `Semaphore::give_from_isr`,
//! `EventGroup::set_from_isr`, and `timers::Timer::start_from_isr`, which notifies the
//! timer daemon. If the woken task outranks the interrupted one, the handler doesn't switch itself: it asks
//! for a switch by toggling PE6, and INT6 fires as soon as the handler's `reti` has
//! returned (after one instruction of the interrupted task, as after every `reti`).
//! INT6's vector saves the frame exactly as the tick does, so the interrupted task is
//! suspended with nothing of the handler left on its stack and resumes like any other,
//! through a `ret`. This is the AVR's stand-in for the Cortex-M's PendSV. Until
//! 2026-12-08 the handler called `yield_now` itself (FreeRTOS's `portYIELD_FROM_ISR` on
//! AVR), so the task resumed by finishing the handler and its `reti`: the shape of the
//! bench reset bug.

use crate::{probe, tick, uart};
use arduino_hal::pac::CPU;
use arduino_hal::prelude::*;
use avr_device::interrupt;
use core::arch::{asm, naked_asm};
use core::ptr::{addr_of, null};
use kernel::{Sched, Timed};
pub use kernel::State;
#[cfg_attr(not(feature = "prims"), allow(unused_imports))]
pub use kernel::event;

/// Each task's stack. Besides the task's own use, it has to hold whatever an interrupt
/// pushes on top: the full frame the tick or INT6 saves (~60 B with `next_task`), or a
/// UART handler's registers. (Until INT6 took over, a UART handler that switched tasks
/// left its registers under a full frame, ~80 B.)
pub const STACK_SIZE: usize = 320;
pub type Stack = [u8; STACK_SIZE];

/// The demo and the `suspend` build run six tasks; the `bench` build runs idle plus a ping-pong pair, the
/// `inversion` build idle plus low, medium and high, the `prims` build idle plus driver,
/// five waiters and the timer daemon, the `overflow` build idle plus the task that
/// overruns its stack, and the `watchdog` build idle plus a watched worker and the task
/// that tells it to stop checking in, and the `pid` build idle plus driver, bursts and controller.
pub const TASKS: usize = if cfg!(feature = "bench") {
    3
} else if cfg!(feature = "inversion") {
    4
} else if cfg!(feature = "prims") {
    8
} else if cfg!(feature = "overflow") {
    2
} else if cfg!(feature = "watchdog") {
    3
} else if cfg!(feature = "pid") {
    4
} else {
    6
};
/// Task 0 must be `idle`, spawned at priority 0.
pub const IDLE: usize = kernel::IDLE;
/// Ticks a task may run before an equal-priority task gets a turn.
pub const SLICE: u8 = 5;
const MAIN: usize = TASKS; // the boot context; parked forever once `start` runs
pub const FRAME: usize = 38;
const PAINT: u8 = 0xA5;
/// The bottom GUARD bytes of every task's stack keep the paint `spawn` puts there unless
/// the task, or an interrupt on top of it, got that close to the end of its stack.
/// `next_task` checks them whenever it switches away from a task (`check_stack`).
pub const GUARD: usize = 4;

static mut STACKS: [Stack; TASKS] = [[0; STACK_SIZE]; TASKS];

// Written by `spawn` (before interrupts are enabled) and `create` (for a task that can't
// run yet), or with interrupts off (the tick ISR, the yield path, and the critical
// sections below).
static mut SAVED_SP: [u16; TASKS + 1] = [0; TASKS + 1];
/// 1 if the task's saved frame is `yield_now`'s short one, 0 for the whole frame
/// (`spawn` and `create` build a whole one; `create` sets 0 here again).
static mut SHORT: [u8; TASKS + 1] = [0; TASKS + 1];
/// Where each task's stack starts (its lowest address, where the guard is). The boot
/// context's entry points at painted bytes of its own, so `next_task` can check
/// whoever it switches away from without asking whether that is a task.
static mut BASE: [*const u8; TASKS + 1] = {
    let mut base = [null(); TASKS + 1];
    base[MAIN] = MAIN_GUARD.as_ptr();
    base
};
static MAIN_GUARD: [u8; GUARD] = [PAINT; GUARD];
static mut SLICE_LEFT: u8 = SLICE;
static mut SWITCHES: u32 = 0;
/// Who is running, priorities, states, sleepers, waits: everything the scheduling
/// decisions need.
static mut K: Sched<TASKS> = Sched::new();

/// The scheduler state. Only with interrupts off (the tick ISR, the yield path, the
/// critical sections below), and one call's worth at a time: don't hold the reference
/// across `yield_now` or another `k()`.
#[inline(always)]
fn k() -> &'static mut Sched<TASKS> {
    // SAFETY: interrupts are off wherever this is called, so nothing else touches K, and
    // callers keep each reference short (see above).
    unsafe { &mut *(&raw mut K) }
}

/// Pushes r0, SREG (then clears I), r1–r31, RAMPZ and EIND, sets r1 = 0 as compiled
/// code expects, and leaves the stack pointer in r25:r24 as the first argument.
macro_rules! save_context {
    () => {
        concat!(
            "push r0\n", "in r0, 0x3f\n", "cli\n", "push r0\n",
            "push r1\n", "push r2\n", "push r3\n", "push r4\n", "push r5\n", "push r6\n",
            "push r7\n", "push r8\n", "push r9\n", "push r10\n", "push r11\n", "push r12\n",
            "push r13\n", "push r14\n", "push r15\n", "push r16\n", "push r17\n", "push r18\n",
            "push r19\n", "push r20\n", "push r21\n", "push r22\n", "push r23\n", "push r24\n",
            "push r25\n", "push r26\n", "push r27\n", "push r28\n", "push r29\n", "push r30\n",
            "push r31\n",
            "in r0, 0x3b\n", "push r0\n", // RAMPZ
            "in r0, 0x3c\n", "push r0\n", // EIND
            "clr r1\n",
            "in r24, 0x3d\n", "in r25, 0x3e\n", // SPL, SPH
        )
    };
}

/// The short frame `yield_now` saves (see the top of this file): SREG (then clears I)
/// and the registers a called function must preserve. r1 is already 0.
macro_rules! save_yield_context {
    () => {
        concat!(
            "in r0, 0x3f\n", "cli\n", "push r0\n",
            "push r2\n", "push r3\n", "push r4\n", "push r5\n", "push r6\n", "push r7\n",
            "push r8\n", "push r9\n", "push r10\n", "push r11\n", "push r12\n", "push r13\n",
            "push r14\n", "push r15\n", "push r16\n", "push r17\n", "push r28\n", "push r29\n",
            "in r24, 0x3d\n", "in r25, 0x3e\n", // SPL, SPH
        )
    };
}

/// Loads the stack pointer returned in r25:r24, pops the frame in reverse and returns
/// into the task: the whole frame if r22 is 0, the short one otherwise (`next_task`
/// returns both). Interrupts are off until SREG is restored, so the two-byte SP write
/// is atomic.
macro_rules! restore_context {
    () => {
        concat!(
            "out 0x3d, r24\n", "out 0x3e, r25\n",
            "tst r22\n", "brne 1f\n",
            "pop r0\n", "out 0x3c, r0\n",
            "pop r0\n", "out 0x3b, r0\n",
            "pop r31\n", "pop r30\n", "pop r29\n", "pop r28\n", "pop r27\n", "pop r26\n",
            "pop r25\n", "pop r24\n", "pop r23\n", "pop r22\n", "pop r21\n", "pop r20\n",
            "pop r19\n", "pop r18\n", "pop r17\n", "pop r16\n", "pop r15\n", "pop r14\n",
            "pop r13\n", "pop r12\n", "pop r11\n", "pop r10\n", "pop r9\n", "pop r8\n",
            "pop r7\n", "pop r6\n", "pop r5\n", "pop r4\n", "pop r3\n", "pop r2\n", "pop r1\n",
            "pop r0\n", "out 0x3f, r0\n", "pop r0\n", "ret\n",
            "1:\n",
            "pop r29\n", "pop r28\n", "pop r17\n", "pop r16\n", "pop r15\n", "pop r14\n",
            "pop r13\n", "pop r12\n", "pop r11\n", "pop r10\n", "pop r9\n", "pop r8\n",
            "pop r7\n", "pop r6\n", "pop r5\n", "pop r4\n", "pop r3\n", "pop r2\n",
            "pop r0\n", "out 0x3f, r0\n", "ret\n",
        )
    };
}

/// Prepares task `id` (on stack `STACKS[id]`) so the first switch to it "returns"
/// into `entry`. Higher `prio` wins. Every id below `TASKS` must be spawned, and only
/// the idle task may have priority 0 (`pick` relies on that).
///
/// SAFETY: must run before interrupts are enabled, once per id.
pub unsafe fn spawn(id: usize, prio: u8, entry: extern "C" fn() -> !) {
    k().add(id, prio); // checks that only idle has priority 0
    unsafe { prepare(id, entry) };
}

/// Starts a new task at priority `prio` in a free slot: one whose task was deleted, or
/// that no task was spawned in. Returns its id, or None if every slot is taken. This is
/// FreeRTOS's `xTaskCreate` after a `vTaskDelete` has freed some memory, without a heap:
/// every task's stack is already in `STACKS`, which is the pool. Call it from a task.
///
/// A slot whose deleted task held a mutex passes that mutex on to the new task, which is
/// one more reason to delete only tasks that hold none.
#[allow(dead_code)]
pub fn create(prio: u8, entry: extern "C" fn() -> !) -> Option<usize> {
    let id = interrupt::free(|_| {
        let id = k().free_slot()?;
        k().reuse(id, prio); // taken, but suspended: nothing runs on its stack yet
        // SAFETY: interrupts are off, and only the running task's entries change.
        unsafe {
            // `prepare` builds a whole frame; the slot's last task may have left a short one.
            SHORT[id] = 0;
            #[cfg(not(feature = "bench"))]
            {
                run_clock::RUN[id] = 0;
            }
        }
        Some(id)
    })?;
    // Painting 320 bytes takes about 110 us (`create` as a whole, 172 us on the board), so
    // it happens with interrupts on.
    // SAFETY: the task in slot `id` is suspended, and nobody else knows its id yet.
    unsafe { prepare(id, entry) };
    resume(id); // switches at once if the new task outranks this one
    Some(id)
}

/// Paints task `id`'s stack and builds the frame through which the first switch to it
/// "returns" into `entry`.
///
/// SAFETY: nothing may run on `STACKS[id]` until this returns.
unsafe fn prepare(id: usize, entry: extern "C" fn() -> !) {
    unsafe {
        let base = (&raw mut STACKS[id]) as *mut u8;
        // Painting the stack lets `stack_used` find the high-water mark later.
        core::ptr::write_bytes(base, PAINT, STACK_SIZE);
        let top = base.add(STACK_SIZE - 1);

        // AVR function pointers are word addresses, and `call` stores the return
        // address big-endian going down: low byte on top, then high, then bits 16+.
        let pc = entry as usize;
        *top = pc as u8;
        *top.sub(1) = (pc >> 8) as u8;
        *top.sub(2) = 0; // bits 16–21: our code lives in the first 128 KB
        *top.sub(3) = 0; // r0
        *top.sub(4) = 0x80; // SREG: only I set, so the task starts with interrupts on
        for i in 5..FRAME {
            *top.sub(i) = 0; // r1 … r31, RAMPZ, EIND; r1 must be 0 for compiled code
        }

        // SP points at the next free byte, one below the last byte pushed.
        SAVED_SP[id] = top.sub(FRAME) as u16;
        BASE[id] = base;
    }
}

/// Starts the highest-priority task. The boot context (`main`) is never resumed.
pub fn start() -> ! {
    #[cfg(not(feature = "bench"))]
    init_switch_request();
    yield_now();
    unreachable!()
}

/// Gives up the CPU to an equal- or higher-priority Ready task, if there is one.
#[unsafe(naked)]
pub extern "C" fn yield_now() {
    naked_asm!(save_yield_context!(), "ldi r22, 1", "call {f}", restore_context!(), f = sym next_task);
}

/// Timer1 compare match A (vector 17). It replaces the weak default from the C
/// runtime. The CPU has pushed the interrupted PC and cleared I before getting here.
/// The first instruction raises the awake pin (D26 = PA4, see probe.rs): the tick is
/// the only interrupt enabled, so it is what ends every idle sleep.
///
/// It saves the whole frame (`yield_now` saves a short one), restores whichever kind the
/// next task left, and ends in `ret`, not `reti`: `on_tick` has set I in the saved SREG, so the restore turns interrupts back
/// on. A task the tick suspended therefore resumes the same way from either path, with
/// no `reti` (see the top of this file for why that matters on this chip).
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn __vector_17() {
    naked_asm!(
        "sbi 0x02, 4", save_context!(), "call {f}", restore_context!(),
        f = sym on_tick
    );
}

/// INT6 (vector 7): the switch request from `wake_from_isr`. Like the tick, it saves
/// the interrupted task's frame, sets I in the saved SREG, lets `next_task` choose, and
/// ends in `ret`. The UART vector that asked for it has already raised the awake pin.
#[cfg(not(feature = "bench"))]
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn __vector_7() {
    naked_asm!(
        "sbi 0x02, 4", save_context!(), "call {f}", restore_context!(),
        f = sym on_switch_request
    );
}

/// Set by `request_switch`, cleared by every switch decision. A request can be overtaken:
/// if the task returns into a critical section and blocks inside it, `next_task` has
/// already chosen by the time INT6 comes in, and choosing again would only rotate the
/// CPU to an equal-priority task.
#[cfg(not(feature = "bench"))]
static mut SWITCH_REQUESTED: bool = false;

#[cfg(not(feature = "bench"))]
extern "C" fn on_switch_request(sp: u16) -> u32 {
    // SAFETY: as in `on_tick`: the saved SREG byte, and the task had I set.
    unsafe {
        *((sp as usize + SAVED_SREG) as *mut u8) |= SREG_I;
        if !SWITCH_REQUESTED {
            return restore(sp, 0); // already switched: carry on
        }
    }
    next_task(sp, 0)
}

/// Sets up INT6 as the switch request. PE6 is free: the Mega board doesn't take it to
/// a header, and Timer3 runs from the CPU clock, not from its T3 input. An external
/// interrupt fires on its pin's edges even when the pin is an output, which the
/// datasheet suggests as a software interrupt. (PE7 would do too, but the CKOUT fuse
/// can turn it into a clock output.)
#[cfg(not(feature = "bench"))]
fn init_switch_request() {
    // SAFETY: these are the only bits of port E and the external interrupt registers
    // anything here uses.
    unsafe {
        asm!(
            "sbi 0x0D, 6",   // DDRE: PE6 is an output, low
            "lds {t}, 0x6A", // EICRB: ISC61:ISC60 = 01, any edge on INT6
            "andi {t}, 0xCF",
            "ori {t}, 0x10",
            "sts 0x6A, {t}",
            "sbi 0x1C, 6",   // EIFR: drop an edge seen while it was set up
            "sbi 0x1D, 6",   // EIMSK: enable INT6
            t = out(reg_upper) _,
        );
    }
}

/// Asks for a switch once the running interrupt handler has returned: writing a 1 to
/// PINE6 toggles PE6, and the edge sets INT6's flag.
#[inline(always)]
unsafe fn request_switch() {
    #[cfg(not(feature = "bench"))]
    unsafe {
        SWITCH_REQUESTED = true;
        asm!("sbi 0x0C, 6");
    }
}

/// Where `save_context` leaves the saved SREG: `sp` points at the next free byte and
/// the 35 pushed bytes sit at `sp + 1 ..= sp + 35`, r0 (pushed first) at the top, SREG
/// just below it.
const SAVED_SREG: usize = 34;
const SREG_I: u8 = 0x80;

/// Runs with interrupts off and the interrupted task's state on its stack.
extern "C" fn on_tick(sp: u16) -> u32 {
    // SAFETY: `sp` is what `save_context` just left, so this is the saved SREG byte.
    // The task had I set (the tick fired); give it back when the frame is restored.
    unsafe { *((sp as usize + SAVED_SREG) as *mut u8) |= SREG_I };
    tick::advance();
    probe::toggle_tick();
    #[cfg(not(feature = "bench"))]
    crate::watchdog::on_tick();
    unsafe {
        let k = k();
        if k.current == MAIN {
            return restore(sp, 0); // `start` hasn't switched to the first task yet
        }

        // Most ticks wake nobody: one comparison instead of scanning every task.
        let mut switch = false;
        if tick::reached(k.next_wake) {
            // SAFETY: current isn't MAIN (checked above), so it is a task id from `pick`.
            switch = wake_sleepers(k.current_prio());
        }
        SLICE_LEFT = SLICE_LEFT.saturating_sub(1);
        // At the end of a slice, `next_task` hands over to an equal-priority task if
        // there is one and otherwise picks this task again with a fresh slice.
        if switch || SLICE_LEFT == 0 {
            return next_task(sp, 0);
        }
    }
    restore(sp, 0) // same task carries on: restore exactly what we saved
}

/// What the restore in the switch paths takes: the SP in r25:r24 and, in r22, 0 for a
/// whole frame or 1 for `yield_now`'s short one.
#[inline(always)]
fn restore(sp: u16, short: u8) -> u32 {
    (sp as u32) << 16 | short as u32
}

/// Makes every task whose deadline has come Ready (`Sched::wake_due`). True if a woken
/// task outranks `prio`, the running task's.
///
/// Out of line so that the ticks that wake nobody (most of them) don't pay for the
/// registers this needs: inlined, the old scan over every task made each tick save
/// and restore up to 16 of them (M6).
#[inline(never)]
unsafe fn wake_sleepers(prio: u8) -> bool {
    // SAFETY: the sleeper list links only task ids (`Sched` keeps that).
    unsafe { k().wake_due(tick::now(), prio) }
}

/// Stores the outgoing SP and its frame kind, picks the next task and returns its SP
/// and frame kind (`restore`). Called with interrupts off, from the yield path, the tick
/// or INT6.
extern "C" fn next_task(sp: u16, short: u8) -> u32 {
    #[cfg(feature = "bench-detail")]
    let t0 = detail::now();
    unsafe {
        // SAFETY: `current` only ever holds MAIN or a task id from `pick`, and `pick`
        // returns IDLE or an index from a `..TASKS` range. The compiler can't see
        // either across calls and statics, so these hints remove two bounds checks.
        let k = k();
        core::hint::assert_unchecked(k.current <= MAIN);
        check_stack(k.current);
        SAVED_SP[k.current] = sp;
        SHORT[k.current] = short;
        #[cfg(not(feature = "bench"))]
        {
            SWITCH_REQUESTED = false; // this decision answers any pending request
        }
        #[cfg(not(feature = "bench"))]
        run_clock::charge(k.current);
        #[cfg(feature = "bench-detail")]
        let p0 = detail::now();
        let next = k.pick();
        core::hint::assert_unchecked(next < TASKS);
        #[cfg(feature = "bench-detail")]
        detail::record(&raw mut detail::PICK, p0);
        if next != k.current {
            SWITCHES = SWITCHES.wrapping_add(1);
            k.current = next;
            probe::show_task(next);
        }
        SLICE_LEFT = SLICE;
        #[cfg(feature = "bench-detail")]
        detail::record(&raw mut detail::NEXT_TASK, t0);
        restore(SAVED_SP[next], SHORT[next])
    }
}

/// Stops the system with a report if task `id` has written into its guard bytes (see
/// GUARD), as FreeRTOS's `configCHECK_FOR_STACK_OVERFLOW` = 2 does (it checks 16 bytes).
/// It runs as the switch leaves the task, before any other task runs: below the guard
/// lies the next stack down, whose top holds that task's saved state, and below task 0's
/// stack lies the kernel's own data.
///
/// It can miss an overflow that jumped the guard without writing it, as a large local
/// array would that the function never fills.
#[inline(always)]
unsafe fn check_stack(id: usize) {
    unsafe {
        core::hint::assert_unchecked(id <= MAIN);
        let g = BASE[id];
        // Four loads with post-increment, each compared as soon as it arrives: 17 cycles
        // when the guard is intact, 25 per switch with the lookup above (measured). In plain Rust the AVR backend made a 0/1 value of a
        // 32-bit compare first and pushed `pick`'s loop out of its registers (+53 cycles
        // per switch); byte by byte it copied the pointer before every load (+31). The
        // report is out of `brne`'s reach (64 words), hence the `rjmp` next to it.
        const { assert!(GUARD == 4) };
        asm!(
            "ld {t}, {g}+", "cpi {t}, {paint}", "brne 1f",
            "ld {t}, {g}+", "cpi {t}, {paint}", "brne 1f",
            "ld {t}, {g}+", "cpi {t}, {paint}", "brne 1f",
            "ld {t}, {g}+", "cpi {t}, {paint}", "breq 2f",
            "1: rjmp {bad}",
            "2:",
            g = inout(reg_ptr) g => _,
            t = out(reg_upper) _,
            paint = const PAINT,
            bad = label { stack_overflow(id) },
            options(readonly, nostack),
        );
    }
}

/// Moves to a stack nothing else uses, then reports. The overflowing task's stack has
/// no room left, and below task 0's lies the kernel's data, so the report can't run
/// there. The top of RAM was `main`'s stack, which is never resumed once `start` has
/// switched to the first task. Interrupts are off (we are in `next_task`), so writing
/// SP's two halves is atomic, and they stay off.
#[unsafe(naked)]
#[cold]
extern "C" fn stack_overflow(id: usize) -> ! {
    naked_asm!(
        "ldi r18, 0xFF", "out 0x3d, r18", // SPL
        "ldi r18, 0x21", "out 0x3e, r18", // SPH: SP = RAMEND, 0x21FF on the ATmega2560
        "jmp {report}",                   // `id` is still in r25:r24
        report = sym report_overflow,
    );
}

extern "C" fn report_overflow(id: usize) -> ! {
    // SAFETY: interrupts are off for good (see `stack_overflow`).
    let mut out = unsafe { uart::Polled::take_over() };
    ufmt::uwriteln!(
        out,
        "stack overflow: task {} wrote into the last {} bytes of its {} B stack; halted",
        id,
        GUARD,
        STACK_SIZE
    )
    .unwrap_infallible();
    loop {
        // With interrupts off nothing wakes the CPU: it stops here (or spins, before the
        // idle task has enabled sleep).
        unsafe { asm!("sleep") };
    }
}

/// `--features bench-detail`: the shortest `next_task` and `pick` seen so far, in CPU
/// cycles from Timer3 (which `bench` runs straight off the clock). Each figure includes
/// one timer read, a few cycles.
#[cfg(feature = "bench-detail")]
pub mod detail {
    use arduino_hal::pac::TC3;

    pub static mut NEXT_TASK: u16 = u16::MAX;
    pub static mut PICK: u16 = u16::MAX;

    /// Callers run with interrupts off, which the 16-bit read through TEMP needs.
    #[inline(always)]
    pub fn now() -> u16 {
        // SAFETY: a read-only access to the counter `bench::spawn` started.
        unsafe { TC3::steal() }.tcnt3().read().bits()
    }

    #[inline(always)]
    pub unsafe fn record(min: *mut u16, since: u16) {
        let d = now().wrapping_sub(since);
        // SAFETY: interrupts are off, so nothing else touches the statics.
        unsafe {
            if d < *min {
                *min = d;
            }
        }
    }
}

/// Sleeps until tick `deadline`, letting lower-priority tasks run meanwhile.
/// Returns at once if the deadline has already passed.
pub fn sleep_until(deadline: u32) {
    interrupt::free(|_| unsafe {
        if tick::reached(deadline) {
            return;
        }
        // SAFETY: only tasks sleep, so current is a task id.
        k().sleep(deadline);
        yield_now(); // resumes here, still inside the critical section, once woken
    });
}

/// The idle task: runs only when nothing else is Ready, and halts the CPU until the
/// next interrupt instead of spinning. Before each sleep it stretches the tick period
/// to end when the next sleeper is due (tickless idle, see `tick::stretch_until`), so
/// the CPU stays asleep through the ticks in between. FreeRTOS does the same from its
/// idle task (`portSUPPRESS_TICKS_AND_SLEEP`).
pub extern "C" fn idle() -> ! {
    // SAFETY: only the idle task touches SMCR. "Idle" sleep keeps the timers and
    // UART running, so the tick still wakes us.
    unsafe { CPU::steal() }.smcr().write(|w| w.sm().idle().se().set_bit());
    loop {
        // Interrupts off from reading `next_wake` to `sleep`, so the tick can't change it
        // or end the period in between. Then lower the awake pin (D26) and sleep: the AVR
        // always executes the instruction after `sei` before it takes an interrupt, so a
        // tick can't land between `cbi` and `sleep` and leave the pin low while the CPU
        // is awake.
        // SAFETY: interrupts are on again before `sleep`, so a wake-up will come; the
        // `asm!` blocks are compiler barriers, so the `next_wake` read stays between them.
        unsafe {
            asm!("cli");
            // An interrupt can land just before that `cli` and ask for a switch: INT6
            // then waits for interrupts to come back on. Let it in now, before the
            // stretch and the sleep, which are only for a CPU with nothing to run.
            #[cfg(not(feature = "bench"))]
            if SWITCH_REQUESTED {
                asm!("sei", "nop"); // INT6 comes in after the `nop`
                continue;
            }
            // Idle can run through many interrupts without a switch; charging it here
            // keeps its gaps shorter than the run clock's wrap (see `run_clock`).
            #[cfg(not(feature = "bench"))]
            run_clock::charge(IDLE);
            #[cfg(not(feature = "bench"))]
            tick::stretch_until(crate::watchdog::cap(k().next_wake));
            #[cfg(feature = "bench")]
            tick::stretch_until(k().next_wake);
            asm!("cbi 0x02, 4", "sei", "sleep");
        }
    }
}

/// A counting semaphore. `take` blocks while the count is 0; `give` increments it and
/// wakes the tasks waiting on it, switching at once if one outranks the caller.
/// For signalling between tasks. With an initial count of 1 it works as a lock, but one
/// without an owner (any task may `give`), so it can't lend priorities: use `Mutex`.
// The demo passes its events through a `Queue`; the bench and inversion builds use this.
#[cfg_attr(not(any(feature = "bench", feature = "inversion")), allow(dead_code))]
pub struct Semaphore(kernel::Semaphore);

#[cfg_attr(not(any(feature = "bench", feature = "inversion")), allow(dead_code))]
impl Semaphore {
    pub const fn new(count: u8) -> Self {
        Semaphore(kernel::Semaphore::new(count))
    }

    pub fn take(&self) {
        // SAFETY: only tasks take, so current is a task id; interrupts are off.
        interrupt::free(|_| unsafe {
            while k().take(&self.0) {
                yield_now(); // blocked; resumes here once a `give` has woken us
            }
        });
    }

    pub fn give(&self) {
        // SAFETY: only tasks give, so current is a task id; interrupts are off.
        interrupt::free(|_| unsafe {
            if k().give(&self.0) {
                yield_now();
            }
        });
    }

    /// `take`, giving up after `ms` milliseconds: true if it got one. See `deadline`.
    pub fn take_timeout(&self, ms: u32) -> bool {
        interrupt::free(|_| unsafe {
            let deadline = deadline(ms);
            loop {
                // SAFETY: as in `take`.
                match k().take_until(&self.0, deadline, tick::now()) {
                    Timed::Done(()) => return true,
                    Timed::TimedOut => return false,
                    // Resumes here once a `give` or the deadline has woken us; the next
                    // pass tries again, then gives up if the deadline has come.
                    Timed::Waiting => yield_now(),
                }
            }
        })
    }

    /// For interrupt handlers (interrupts are off): adds one, FreeRTOS's
    /// `xSemaphoreGiveFromISR`. If that wakes a task that outranks the interrupted one,
    /// the switch is requested for when the handler returns, as in `wake_from_isr`.
    #[cfg_attr(not(feature = "prims"), allow(dead_code))]
    #[inline(always)]
    pub unsafe fn give_from_isr(&self) {
        unsafe {
            if k().give_from_isr(&self.0) {
                wake_from_isr(self.0.chan()); // a call: see `wake_from_isr`
            }
        }
    }
}

/// An event group: 32 bits that tasks set, clear and wait for (FreeRTOS's event groups).
/// A task waits for any bit of a mask, or with `event::ALL` for all of them; with
/// `event::CLEAR` the bits of its mask are cleared when its wait ends. One `set` wakes
/// every task whose wait it completes, and each gets the bits as they were at that
/// moment, even if they are cleared again before it runs.
///
/// Where a semaphore counts, these are flags: setting a bit twice is setting it once.
/// Use them for state that several tasks look at ("Wi-Fi is up", "all three sensors
/// have a reading"); for a stream of events to one task, use a queue or notifications.
/// Interrupt handlers set bits with `set_from_isr`.
#[allow(dead_code)]
pub struct EventGroup(kernel::EventGroup);

#[allow(dead_code)]
impl EventGroup {
    pub const fn new() -> Self {
        EventGroup(kernel::EventGroup::new())
    }

    /// Sets `bits`, switching at once if a task this wakes outranks the caller.
    pub fn set(&self, bits: u32) {
        // SAFETY: only tasks set bits, so current is a task id; interrupts are off.
        interrupt::free(|_| unsafe {
            if k().set_bits(&self.0, bits) {
                yield_now();
            }
        });
    }

    /// For interrupt handlers (interrupts are off): sets `bits` and wakes every task whose
    /// wait that completes, here in the handler. If one of them outranks the interrupted
    /// task, the switch is requested for when the handler returns. FreeRTOS hands this
    /// job to its timer task instead (`kernel::Sched::set_bits_from_isr` and the README's
    /// "From an interrupt" have why this one doesn't).
    #[inline(always)]
    pub unsafe fn set_from_isr(&self, bits: u32) {
        unsafe { set_bits_from_isr(&self.0, bits) }
    }

    /// Clears `bits` and returns the bits as they were.
    pub fn clear(&self, bits: u32) -> u32 {
        // SAFETY: interrupts are off.
        interrupt::free(|_| unsafe { self.0.clear(bits) })
    }

    pub fn bits(&self) -> u32 {
        // SAFETY: interrupts are off.
        interrupt::free(|_| unsafe { self.0.bits() })
    }

    /// Waits until the bits meet the condition (any bit of `mask`, or all of them with
    /// `event::ALL`) and returns the bits as they were then. With `event::CLEAR` the bits
    /// of `mask` are cleared.
    pub fn wait(&self, mask: u32, flags: u8) -> u32 {
        assert!(mask != 0, "a wait for no bits never ends");
        // SAFETY: only tasks wait, so current is a task id; interrupts are off.
        interrupt::free(|_| unsafe {
            loop {
                if let Some(bits) = k().wait_bits(&self.0, mask, flags) {
                    return bits;
                }
                yield_now(); // blocked; resumes here once a `set` has woken us
            }
        })
    }

    /// `wait`, giving up after `ms` milliseconds: None if the condition didn't hold in
    /// time. See `deadline`.
    pub fn wait_timeout(&self, mask: u32, flags: u8, ms: u32) -> Option<u32> {
        assert!(mask != 0, "a wait for no bits never ends");
        interrupt::free(|_| unsafe {
            let deadline = deadline(ms);
            loop {
                // SAFETY: as in `wait`.
                match k().wait_bits_until(&self.0, mask, flags, deadline, tick::now()) {
                    Timed::Done(bits) => return Some(bits),
                    Timed::TimedOut => return None,
                    Timed::Waiting => yield_now(),
                }
            }
        })
    }
}

/// The tick at which a wait of `ms` milliseconds from now ends. A tick is 1 ms and the
/// current one is already under way, so the wait lasts between `ms - 1` and `ms` ms
/// (FreeRTOS's tick-counted timeouts behave the same). 0 only tries, without waiting.
fn deadline(ms: u32) -> u32 {
    tick::now().wrapping_add(ms)
}

/// A lock with an owner and priority inheritance.
///
/// Without inheritance, a lock can make the most important task wait for an unrelated
/// one (priority inversion): low takes the lock, high wants it and waits, and then any
/// medium-priority task that becomes Ready preempts low. high now waits for medium too,
/// for as long as medium runs. With inheritance, low runs at high's priority while high
/// waits, so medium can't get in between, and high waits only for low's critical
/// section. `--features inversion` runs exactly that case both ways.
///
/// - The boost follows chains: if the owner is itself waiting for another mutex, that
///   mutex's owner is raised too, and so on.
/// - `unlock` hands the lock straight to the highest-priority waiter (the lowest task
///   id among equals), so a lower-priority task can't take it in between. The caller
///   drops back to its own priority, or to the highest priority still waiting for
///   another mutex it holds.
/// - Only the owner may unlock, and locking a mutex you already hold would wait for
///   itself forever; both are checked.
///
/// FreeRTOS's mutexes inherit too, with two simplifications: the boost goes only to
/// the direct owner, and a task keeps it until it has released every mutex it holds.
pub struct Mutex(kernel::Mutex);

impl Mutex {
    pub const fn new() -> Self {
        Mutex(kernel::Mutex::new())
    }

    pub fn lock(&self) {
        interrupt::free(|_| unsafe {
            // SAFETY: only tasks lock, so current is a task id; mutexes are statics.
            if k().lock(&self.0) {
                // `unlock` makes us the owner and clears our wait before it wakes us.
                block_on(self.0.chan());
            }
        });
    }

    pub fn unlock(&self) {
        interrupt::free(|_| unsafe {
            // SAFETY: as in `lock`.
            if k().unlock(&self.0) {
                yield_now();
            }
        });
    }

    /// `lock`, giving up after `ms` milliseconds: true if it got the lock. While it waits
    /// it lends its priority as `lock` does; if it gives up, the owner (and the chain of
    /// owners below it) gets that priority back at once. See `deadline`.
    #[cfg_attr(not(feature = "inversion"), allow(dead_code))]
    pub fn lock_timeout(&self, ms: u32) -> bool {
        interrupt::free(|_| unsafe {
            let deadline = deadline(ms);
            loop {
                // SAFETY: as in `lock`.
                match k().lock_until(&self.0, deadline, tick::now()) {
                    Timed::Done(()) => return true,
                    Timed::TimedOut => return false,
                    Timed::Waiting => {
                        yield_now();
                        // Only two things wake a mutex waiter: `unlock` handing it the
                        // lock, or the deadline. After the deadline, one last try.
                        if k().holds(&self.0) {
                            return true;
                        }
                    }
                }
            }
        })
    }
}

/// A [`Mutex`] that the task holding it may lock again: a function that takes a lock can
/// then be called by one that already has it. It is released by as many `unlock`s as it
/// was locked with, and only then does a waiter get it. Priority inheritance is the
/// `Mutex`'s: a waiter lends its priority until that last `unlock`. FreeRTOS's
/// `xSemaphoreCreateRecursiveMutex`, `xSemaphoreTakeRecursive` and
/// `xSemaphoreGiveRecursive`.
///
/// Use a `Mutex` where nesting isn't needed: there, locking it twice is a bug, and the
/// kernel says so.
#[cfg_attr(not(feature = "prims"), allow(dead_code))]
pub struct RecursiveMutex(kernel::RecursiveMutex);

#[cfg_attr(not(feature = "prims"), allow(dead_code))]
impl RecursiveMutex {
    pub const fn new() -> Self {
        RecursiveMutex(kernel::RecursiveMutex::new())
    }

    pub fn lock(&self) {
        interrupt::free(|_| unsafe {
            // SAFETY: as in `Mutex::lock`.
            if k().lock_recursive(&self.0) {
                // `unlock` makes us the owner and clears our wait before it wakes us.
                block_on(self.0.mutex().chan());
            }
        });
    }

    /// Takes back one `lock`. The last one releases it.
    pub fn unlock(&self) {
        interrupt::free(|_| unsafe {
            // SAFETY: as in `Mutex::lock`.
            if k().unlock_recursive(&self.0) {
                yield_now();
            }
        });
    }

    /// `lock`, giving up after `ms` milliseconds: true if it got the lock. The owner gets
    /// it at once. See `Mutex::lock_timeout`.
    pub fn lock_timeout(&self, ms: u32) -> bool {
        interrupt::free(|_| unsafe {
            let deadline = deadline(ms);
            loop {
                // SAFETY: as in `Mutex::lock`.
                match k().lock_recursive_until(&self.0, deadline, tick::now()) {
                    Timed::Done(()) => return true,
                    Timed::TimedOut => return false,
                    Timed::Waiting => {
                        yield_now();
                        // Only `unlock` handing it over or the deadline wakes us.
                        if k().holds(self.0.mutex()) {
                            return true;
                        }
                    }
                }
            }
        })
    }
}

/// A first-in, first-out queue of up to `C` items of type `T`, copied in and out: for
/// passing data between tasks, where a semaphore would only say that something
/// happened. `send` waits while the queue is full and `receive` while it is empty; each
/// wakes the tasks waiting on the other side and switches at once if one outranks the
/// caller. FreeRTOS's `xQueueSend`/`xQueueReceive` with an infinite timeout.
pub struct Queue<T, const C: usize>(kernel::Queue<T, C>);

impl<T: Copy, const C: usize> Queue<T, C> {
    pub const fn new() -> Self {
        Queue(kernel::Queue::new())
    }

    pub fn send(&self, item: T) {
        // SAFETY: only tasks send, so current is a task id; interrupts are off.
        interrupt::free(|_| unsafe {
            loop {
                match k().send(&self.0, item) {
                    Some(switch) => {
                        if switch {
                            yield_now();
                        }
                        return;
                    }
                    None => yield_now(), // full; resumes here once a receive has made room
                }
            }
        })
    }

    pub fn receive(&self) -> T {
        // SAFETY: as in `send`.
        interrupt::free(|_| unsafe {
            loop {
                if let Some((item, switch)) = k().receive(&self.0) {
                    if switch {
                        yield_now();
                    }
                    return item;
                }
                yield_now(); // empty; resumes here once a send has woken us
            }
        })
    }

    /// `send`, giving up after `ms` milliseconds if the queue stays full: true if the item
    /// went in. See `deadline`.
    // Not used by the images yet; the kernel's host tests cover it.
    #[allow(dead_code)]
    pub fn send_timeout(&self, item: T, ms: u32) -> bool {
        interrupt::free(|_| unsafe {
            let deadline = deadline(ms);
            loop {
                // SAFETY: as in `send`.
                match k().send_until(&self.0, item, deadline, tick::now()) {
                    Timed::Done(switch) => {
                        if switch {
                            yield_now();
                        }
                        return true;
                    }
                    Timed::TimedOut => return false,
                    Timed::Waiting => yield_now(),
                }
            }
        })
    }

    /// `receive`, giving up after `ms` milliseconds if the queue stays empty. See
    /// `deadline`.
    #[allow(dead_code)]
    pub fn receive_timeout(&self, ms: u32) -> Option<T> {
        interrupt::free(|_| unsafe {
            let deadline = deadline(ms);
            loop {
                // SAFETY: as in `receive`.
                match k().receive_until(&self.0, deadline, tick::now()) {
                    Timed::Done((item, switch)) => {
                        if switch {
                            yield_now();
                        }
                        return Some(item);
                    }
                    Timed::TimedOut => return None,
                    Timed::Waiting => yield_now(),
                }
            }
        })
    }

    /// For interrupt handlers (interrupts are off): puts `item` at the back without
    /// waiting, FreeRTOS's `xQueueSendFromISR`. False if the queue was full: the item is
    /// dropped, because a handler can't wait for room (`send` would block whichever task
    /// the interrupt landed in). If the item wakes a receiver that outranks the interrupted
    /// task, the switch is requested for when the handler returns, as in `wake_from_isr`.
    // Only the demo's UART receives by interrupt; the bench keeps the polled UART.
    #[cfg_attr(feature = "bench", allow(dead_code))]
    #[inline(always)]
    pub unsafe fn send_from_isr(&self, item: T) -> bool {
        unsafe {
            match k().send_from_isr(&self.0, item) {
                None => false,
                Some(wake) => {
                    if wake {
                        wake_from_isr(self.0.not_empty()); // a call: see `wake_from_isr`
                    }
                    true
                }
            }
        }
    }

    /// Whether a task is blocked in `receive`, waiting for an item. Interrupts off.
    #[cfg_attr(feature = "bench", allow(dead_code))]
    #[inline(always)]
    pub unsafe fn receiver_waiting(&self) -> bool {
        unsafe { self.0.waiters().0 != 0 }
    }
}

/// A first-in, first-out buffer of up to `C` bytes, written and read in pieces of any size:
/// FreeRTOS's `xStreamBufferCreate`, `xStreamBufferSend`, `xStreamBufferReceive` and
/// `xStreamBufferSendFromISR`. A reader that finds it empty sleeps until `trigger` bytes are
/// in; one that finds any takes them at once. One writer and one reader: with more, their
/// pieces interleave.
#[cfg_attr(not(feature = "prims"), allow(dead_code))]
pub struct StreamBuffer<const C: usize>(kernel::StreamBuffer<C>);

#[cfg_attr(not(feature = "prims"), allow(dead_code))]
impl<const C: usize> StreamBuffer<C> {
    pub const fn new(trigger: usize) -> Self {
        StreamBuffer(kernel::StreamBuffer::new(trigger))
    }

    /// Sends all of `data`, waiting for room as often as it takes.
    pub fn send(&self, mut data: &[u8]) {
        interrupt::free(|_| unsafe {
            loop {
                // SAFETY: only tasks send, so current is a task id; interrupts are off.
                let (n, switch) = k().stream_send(&self.0, data);
                data = &data[n..];
                if switch {
                    yield_now(); // if full: resumes here once a receive has made room
                }
                if data.is_empty() {
                    return;
                }
            }
        })
    }

    /// `send`, giving up after `ms` milliseconds: returns how many bytes went in.
    pub fn send_timeout(&self, data: &[u8], ms: u32) -> usize {
        interrupt::free(|_| unsafe {
            let deadline = deadline(ms);
            let mut sent = 0;
            loop {
                // SAFETY: as in `send`.
                let (n, outcome) = k().stream_send_until(&self.0, &data[sent..], deadline, tick::now());
                sent += n;
                match outcome {
                    Timed::Done(switch) => {
                        if switch {
                            yield_now();
                        }
                        return sent;
                    }
                    Timed::TimedOut => return sent,
                    Timed::Waiting => yield_now(),
                }
            }
        })
    }

    /// Reads into `buf` and returns how many bytes: at once if any are in, otherwise after
    /// waiting for the trigger level.
    pub fn receive(&self, buf: &mut [u8]) -> usize {
        interrupt::free(|_| unsafe {
            loop {
                // SAFETY: as in `send`.
                if let Some((n, switch)) = k().stream_receive(&self.0, buf) {
                    if switch {
                        yield_now();
                    }
                    return n;
                }
                yield_now(); // empty; resumes here once a send has reached the level
            }
        })
    }

    /// `receive`, giving up after `ms` milliseconds with whatever is in, which may be
    /// nothing.
    pub fn receive_timeout(&self, buf: &mut [u8], ms: u32) -> usize {
        interrupt::free(|_| unsafe {
            let deadline = deadline(ms);
            loop {
                // SAFETY: as in `send`.
                match k().stream_receive_until(&self.0, buf, deadline, tick::now()) {
                    Timed::Done((n, switch)) => {
                        if switch {
                            yield_now();
                        }
                        return n;
                    }
                    Timed::TimedOut => return 0,
                    Timed::Waiting => yield_now(),
                }
            }
        })
    }

    /// For interrupt handlers (interrupts are off): puts in what fits without waiting and
    /// returns how much; the rest is dropped.
    ///
    /// # Safety
    /// Interrupts must be off, as in a handler.
    #[inline(always)]
    pub unsafe fn send_from_isr(&self, data: &[u8]) -> usize {
        unsafe {
            let (n, wake) = k().stream_send_from_isr(&self.0, data);
            if wake {
                wake_from_isr(self.0.not_empty()); // a call: see `wake_from_isr`
            }
            n
        }
    }
}

/// Task notifications: 32 bits per task that other tasks and interrupt handlers set and
/// only the task itself waits for (FreeRTOS's task notifications, used `eSetBits`-style).
/// A notify names its task, so there is no object to keep and no scan over the tasks to
/// find who waits: it is the cheapest way to wake one known task. A task waits for a
/// mask of its bits, and only those wake it, so one task's bits can serve several
/// users that each keep to their own (the UART's transmit side uses `uart::NOTIFY_ROOM`).
/// Setting a bit that is already set does nothing more: they don't count.
///
/// Sets `bits` for `task`, switching at once if it was waiting for one of them and
/// outranks the caller.
#[allow(dead_code)]
pub fn notify(task: usize, bits: u32) {
    assert!(task < TASKS, "no such task");
    // SAFETY: only tasks notify this way, so current is a task id; interrupts are off.
    interrupt::free(|_| unsafe {
        if k().notify(task, bits) {
            yield_now();
        }
    });
}

/// Waits until one of the bits in `mask` is set in the running task's notification
/// bits, and returns those bits, clearing them. Bits outside `mask` stay set.
pub fn notify_wait(mask: u32) -> u32 {
    assert!(mask != 0, "a wait for no bits never ends");
    // SAFETY: only tasks wait, so current is a task id; interrupts are off.
    interrupt::free(|_| unsafe {
        loop {
            if let Some(bits) = k().notify_wait(mask) {
                return bits;
            }
            yield_now(); // blocked; resumes here once a notify has woken us
        }
    })
}

/// `notify_wait`, giving up after `ms` milliseconds: None if none of the bits came. See
/// `deadline`.
#[allow(dead_code)]
pub fn notify_wait_timeout(mask: u32, ms: u32) -> Option<u32> {
    notify_wait_until(mask, deadline(ms))
}

/// `notify_wait`, giving up once tick `at` has come (`tick::now()` is `at` or later).
/// For a task that wakes at set times whatever happens in between, as the timer daemon
/// does.
#[allow(dead_code)]
pub fn notify_wait_until(mask: u32, at: u32) -> Option<u32> {
    assert!(mask != 0, "a wait for no bits never ends");
    interrupt::free(|_| unsafe {
        loop {
            // SAFETY: as in `notify_wait`.
            match k().notify_wait_until(mask, at, tick::now()) {
                Timed::Done(bits) => return Some(bits),
                Timed::TimedOut => return None,
                Timed::Waiting => yield_now(),
            }
        }
    })
}

/// `notify` for interrupt handlers (interrupts are off): if `task` was waiting for one
/// of `bits` and outranks the interrupted task, asks for a switch once the handler has
/// returned, as `wake_from_isr` does. Out of line for the same reason: the handler
/// shouldn't save this path's registers on every run.
///
/// # Safety
/// Interrupts off, and `task` a task id.
#[inline(never)]
pub unsafe fn notify_from_isr(task: usize, bits: u32) {
    unsafe {
        if k().notify_from_isr(task, bits) {
            tick::cut_stretch();
            request_switch();
        }
    }
}

/// `EventGroup::set_from_isr`, out of line like `notify_from_isr`: the scan over the
/// waiters needs registers the handler would otherwise save on every run.
#[cfg_attr(not(feature = "prims"), allow(dead_code))]
#[inline(never)]
unsafe fn set_bits_from_isr(g: &kernel::EventGroup, bits: u32) {
    unsafe {
        if k().set_bits_from_isr(g, bits) {
            tick::cut_stretch();
            request_switch();
        }
    }
}

/// Blocks the running task on wait channel `chan` until something calls `wake` for the
/// same address. Interrupts must be off: the caller has just found that it has to wait,
/// and nothing may wake it between that check and this call. It resumes still inside
/// its critical section and should check its condition again.
pub unsafe fn block_on(chan: *const ()) {
    unsafe {
        // SAFETY: only tasks block, so `current` is a task id.
        k().block(chan);
        yield_now();
    }
}

/// For interrupt handlers (interrupts are off): wakes the tasks blocked on `chan`, and
/// if one outranks the interrupted task, asks for a switch as soon as the handler has
/// returned (see the top of this file).
///
/// One function, out of line, for both UART handlers: the scan over the tasks and
/// `cut_stretch` need registers that the handlers would otherwise save on every byte.
/// As two separate calls (the scan, then `cut_stretch`), each with its own register saves,
/// `shell` was chosen 1.4 us later after a receive interrupt and 1.25 us later after a
/// transmit one (analyser medians).
#[inline(never)]
pub unsafe fn wake_from_isr(chan: *const ()) {
    unsafe {
        if k().wake_from_isr(chan) {
            // The CPU may have been idle in a stretched tick period. The woken task needs
            // the right time and its 1 ms ticks, so end the stretch at the next ms.
            tick::cut_stretch();
            request_switch();
        }
    }
}

/// Stops task `id` until `resume`. What it was doing goes on: a sleep's or a wait's
/// deadline still passes and a wake-up still reaches it, but it doesn't run. A mutex it
/// holds stays held, and a watched task stops checking in, which the task watchdog will
/// notice. A task may suspend itself.
#[allow(dead_code)]
pub fn suspend(id: usize) {
    assert!(id < TASKS, "no such task");
    // SAFETY: only tasks call this, so current is a task id; interrupts are off, and
    // every mutex is a `static`.
    interrupt::free(|_| unsafe {
        if k().suspend(id) {
            yield_now();
        }
    });
}

/// Lets a suspended task run again, at once if it outranks the caller. Nothing for a
/// task that isn't suspended: calls don't count.
#[allow(dead_code)]
pub fn resume(id: usize) {
    assert!(id < TASKS, "no such task");
    // SAFETY: as in `suspend`.
    interrupt::free(|_| unsafe {
        if k().resume(id) {
            yield_now();
        }
    });
}

/// Ends task `id` for good: it leaves whatever it waited for and never runs again, and
/// the task watchdog stops watching it. A mutex it holds is never released, so delete a
/// task only when it holds none. A task may delete itself; the call then never returns.
#[allow(dead_code)]
pub fn delete(id: usize) {
    assert!(id < TASKS, "no such task");
    // SAFETY: as in `suspend`.
    interrupt::free(|_| unsafe {
        #[cfg(not(feature = "bench"))]
        crate::watchdog::forget(id);
        if k().delete(id) {
            yield_now();
        }
    });
}

/// Context switches so far. With preemption a task can be interrupted halfway
/// through reading these four bytes, so the read needs a critical section.
pub fn switches() -> u32 {
    interrupt::free(|_| unsafe { SWITCHES })
}

/// Task `id`'s priority and state, for `top`.
pub fn task_info(id: usize) -> (u8, State) {
    interrupt::free(|_| { let k = k(); (k.prio[id], k.state[id]) })
}

/// The task running now.
pub fn current() -> usize {
    interrupt::free(|_| k().current)
}

/// Per-task CPU time, FreeRTOS's "run-time stats": Timer3 runs at F_CPU/64, the same 4 µs
/// counts as Timer1, and every switch charges the outgoing task for the counts since the
/// last charge. Interrupt handlers count towards whichever task they interrupted.
///
/// The counter is 16 bits, so it wraps every 65 536 counts (262 ms); each task has to be
/// charged more often than that. A running task is charged at least once per slice (its
/// last tick calls `next_task`), and idle, which can sleep through stretched tick periods,
/// before every sleep: no stretch is longer than 255 · 250 counts. Not in the benchmarks,
/// which keep Timer3 as a cycle counter and measure the bare switch.
#[cfg(not(feature = "bench"))]
mod run_clock {
    use super::TASKS;
    use arduino_hal::pac::TC3;

    /// Counts charged to each task, plus a slot for the boot context (MAIN).
    pub static mut RUN: [u32; TASKS + 1] = [0; TASKS + 1];
    /// Timer3's count when the running task was last charged.
    static mut SINCE: u16 = 0;

    pub fn start(tc3: TC3) {
        tc3.tccr3a().write(|w| unsafe { w.bits(0) }); // normal mode: count up, wrap at 65535
        tc3.tccr3b().write(|w| w.cs3().prescale_64());
    }

    /// Charges `current`, the running task, for the counts since it was last charged.
    /// Interrupts off.
    #[inline(always)]
    pub unsafe fn charge(current: usize) {
        unsafe {
            // SAFETY: `start` configured Timer3; the 16-bit read needs interrupts off.
            let now = TC3::steal().tcnt3().read().bits();
            core::hint::assert_unchecked(current <= TASKS);
            RUN[current] = RUN[current].wrapping_add(now.wrapping_sub(SINCE) as u32);
            SINCE = now;
        }
    }
}

#[cfg(not(feature = "bench"))]
pub use run_clock::start as start_run_clock;

/// CPU time each task has used so far, in 4 µs counts (wraps after about 4.8 hours),
/// all read at the same moment. The caller is charged up to now first, so its own
/// figure is current too.
#[cfg(not(feature = "bench"))]
pub fn cpu_counts() -> [u32; TASKS] {
    interrupt::free(|_| unsafe {
        run_clock::charge(k().current);
        let run = &*addr_of!(run_clock::RUN);
        core::array::from_fn(|id| run[id])
    })
}

/// Deepest stack use of task `id` so far, found by counting untouched paint bytes
/// from the bottom of its stack.
pub fn stack_used(id: usize) -> usize {
    let base = unsafe { *addr_of!(BASE[id]) };
    let mut untouched = 0;
    while untouched < STACK_SIZE && unsafe { *base.add(untouched) } == PAINT {
        untouched += 1;
    }
    STACK_SIZE - untouched
}
