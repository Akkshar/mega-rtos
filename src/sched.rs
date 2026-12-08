//! M5: a preemptive fixed-priority scheduler with sleep, semaphores, mutexes and an idle
//! task.
//!
//! Every task is Ready, Sleeping (until a tick count) or Blocked (on a semaphore, a
//! mutex or another wait channel). The scheduler always runs the highest-priority Ready
//! task; tasks of equal priority take turns, `SLICE` ticks each. The idle task has
//! priority 0 and never blocks, so there is always something to run, and it puts the
//! CPU to sleep until the next interrupt.
//!
//! A task's priority is the one it was spawned with, except while a higher-priority
//! task waits for a `Mutex` it holds: then it runs at the waiter's priority (priority
//! inheritance, see `Mutex`).
//!
//! A switch pushes the outgoing task's entire CPU state onto its own stack, stores the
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
//! Both ways into a switch build that same frame, and both leave it the same way:
//! restore SREG, then `ret`. Either can resume a task the other one suspended.
//!
//! - `yield_now()`: the task calls it; the frame's return address is the caller.
//! - the tick ISR: `__vector_17` saves the frame itself, so its return address is the
//!   PC the CPU pushed when the interrupt hit. The CPU cleared I to enter the handler,
//!   so the SREG it saved has I clear; `on_tick` sets I in that saved copy, because the
//!   task had interrupts on (or the tick couldn't have fired). Restoring SREG gives the
//!   task its interrupts back, and the handler ends in `ret`, never `reti`.
//!
//! Until 2026-12-08 the handler was FreeRTOS's AVR arrangement: `call preempt; reti`,
//! so a preempted task resumed through `yield_now`'s `ret` into that `reti`. On this
//! board's ATmega2560 at 16 MHz, that path crashed whenever the resumed task's first
//! instruction was `cli` or `sei` (a preemption just after a critical section, followed
//! straight away by the next one). At 8 MHz the same firmware survived it every time,
//! so it is a timing margin in the chip, not a race in this code. README, "The bench
//! reset bug", has the hunt.
//!
//! `sleep_until`, `Semaphore::take` and `Semaphore::give` change task states and then
//! yield *inside* `interrupt::free`. The yield saves SREG with I clear, so when the task
//! is switched back in it is still inside its critical section, and the tick can't
//! slip in between "mark myself sleeping" and "switch away".
//!
//! Interrupt handlers can wake tasks too (`wake_from_isr`, used by the UART). If the
//! woken task outranks the interrupted one, the handler calls `yield_now` itself: the
//! frame goes on top of the handler's own registers on the interrupted task's stack, and
//! when that task is resumed it finishes the handler, whose `reti` returns it to wherever
//! it was interrupted. FreeRTOS's `portYIELD_FROM_ISR` works the same way on AVR. That
//! is still a `yield_now` resume ending in a `reti`, the shape of the 2026-12-08 crash,
//! though the handler's own epilogue runs in between; only the demo's UART uses it.

use crate::{probe, tick};
use arduino_hal::pac::CPU;
use avr_device::interrupt;
use core::arch::{asm, naked_asm};
use core::cell::UnsafeCell;
use core::ptr::{addr_of, null};

/// Each task's stack. Besides the task's own use, it has to hold whatever an interrupt
/// pushes on top: the tick's full frame (~60 B with `next_task`), or a UART handler's
/// registers plus a full frame when it switches tasks (~80 B).
pub const STACK_SIZE: usize = 320;
pub type Stack = [u8; STACK_SIZE];

/// The demo runs six tasks; the `bench` build runs idle plus a ping-pong pair, and the
/// `inversion` build idle plus low, medium and high.
pub const TASKS: usize = if cfg!(feature = "bench") {
    3
} else if cfg!(feature = "inversion") {
    4
} else {
    6
};
/// Task 0 must be `idle`, spawned at priority 0.
pub const IDLE: usize = 0;
/// Ticks a task may run before an equal-priority task gets a turn.
pub const SLICE: u8 = 5;
const MAIN: usize = TASKS; // the boot context; parked forever once `start` runs
const FRAME: usize = 38;
const PAINT: u8 = 0xA5;

#[derive(Clone, Copy, PartialEq)]
pub enum State {
    Ready,
    Sleeping,
    Blocked,
}

static mut STACKS: [Stack; TASKS] = [[0; STACK_SIZE]; TASKS];

// Written only by `spawn` (before interrupts are enabled) or with interrupts off
// (the tick ISR, the yield path, and the critical sections below).
static mut SAVED_SP: [u16; TASKS + 1] = [0; TASKS + 1];
static mut BASE: [*const u8; TASKS] = [null(); TASKS];
/// The priority each task runs at: its own (BASE_PRIO), or higher while it holds a
/// `Mutex` a higher-priority task is waiting for.
static mut PRIO: [u8; TASKS] = [0; TASKS];
static mut BASE_PRIO: [u8; TASKS] = [0; TASKS];
/// The mutex each task is blocked on, or null. `Mutex::lock` follows these from owner to
/// owner to pass a priority boost down a chain of locks.
static mut WANTS: [*const Mutex; TASKS] = [null(); TASKS];
static mut STATE: [State; TASKS] = [State::Ready; TASKS];
static mut WAKE_AT: [u32; TASKS] = [0; TASKS];
/// What each Blocked task waits for: any address works as a wait channel (a semaphore,
/// a UART buffer), as with Unix's sleep/wakeup.
static mut WAITING_ON: [*const (); TASKS] = [null(); TASKS];
static mut CURRENT: usize = MAIN;
static mut SLICE_LEFT: u8 = SLICE;
static mut SWITCHES: u32 = 0;
/// The sleeping tasks as a linked list sorted by deadline, soonest first (FreeRTOS keeps
/// its delayed tasks the same way): SLEEPERS is the first, NEXT_SLEEPER[t] the one
/// after t, NONE ends the list. `sleep_until` inserts in order, in the task's own time,
/// so the tick only ever looks at the head.
static mut SLEEPERS: usize = NONE;
static mut NEXT_SLEEPER: [usize; TASKS] = [NONE; TASKS];
const NONE: usize = usize::MAX;
/// The head's deadline, or `FAR` ticks ahead when nobody sleeps. The tick compares the
/// time with this one value and does nothing else unless it has come.
static mut NEXT_WAKE: u32 = FAR;
/// About 24.8 days of ticks: the furthest ahead a wrapping `u32` comparison can see.
const FAR: u32 = i32::MAX as u32;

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

/// Loads the stack pointer returned in r25:r24 and pops the frame in reverse.
/// Interrupts are off until SREG is restored, so the two-byte SP write is atomic.
macro_rules! restore_context {
    () => {
        concat!(
            "out 0x3d, r24\n", "out 0x3e, r25\n",
            "pop r0\n", "out 0x3c, r0\n",
            "pop r0\n", "out 0x3b, r0\n",
            "pop r31\n", "pop r30\n", "pop r29\n", "pop r28\n", "pop r27\n", "pop r26\n",
            "pop r25\n", "pop r24\n", "pop r23\n", "pop r22\n", "pop r21\n", "pop r20\n",
            "pop r19\n", "pop r18\n", "pop r17\n", "pop r16\n", "pop r15\n", "pop r14\n",
            "pop r13\n", "pop r12\n", "pop r11\n", "pop r10\n", "pop r9\n", "pop r8\n",
            "pop r7\n", "pop r6\n", "pop r5\n", "pop r4\n", "pop r3\n", "pop r2\n", "pop r1\n",
            "pop r0\n", "out 0x3f, r0\n", "pop r0\n",
        )
    };
}

/// Prepares task `id` (on stack `STACKS[id]`) so the first switch to it "returns"
/// into `entry`. Higher `prio` wins. Every id below `TASKS` must be spawned, and only
/// the idle task may have priority 0 (`pick` relies on that).
///
/// SAFETY: must run before interrupts are enabled, once per id.
pub unsafe fn spawn(id: usize, prio: u8, entry: extern "C" fn() -> !) {
    assert!((id == IDLE) == (prio == 0), "idle, and only idle, has priority 0");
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
        PRIO[id] = prio;
        BASE_PRIO[id] = prio;
        STATE[id] = State::Ready;
    }
}

/// Starts the highest-priority task. The boot context (`main`) is never resumed.
pub fn start() -> ! {
    yield_now();
    unreachable!()
}

/// Gives up the CPU to an equal- or higher-priority Ready task, if there is one.
#[unsafe(naked)]
pub extern "C" fn yield_now() {
    naked_asm!(save_context!(), "call {f}", restore_context!(), "ret", f = sym next_task);
}

/// Timer1 compare match A (vector 17). It replaces the weak default from the C
/// runtime. The CPU has pushed the interrupted PC and cleared I before getting here.
/// The first instruction raises the awake pin (D26 = PA4, see probe.rs): the tick is
/// the only interrupt enabled, so it is what ends every idle sleep.
///
/// It saves and restores the frame exactly as `yield_now` does and ends in `ret`, not
/// `reti`: `on_tick` has set I in the saved SREG, so the restore turns interrupts back
/// on. A task the tick suspended therefore resumes the same way from either path, with
/// no `reti` (see the top of this file for why that matters on this chip).
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn __vector_17() {
    naked_asm!(
        "sbi 0x02, 4", save_context!(), "call {f}", restore_context!(), "ret",
        f = sym on_tick
    );
}

/// Where `save_context` leaves the saved SREG: `sp` points at the next free byte and
/// the 35 pushed bytes sit at `sp + 1 ..= sp + 35`, r0 (pushed first) at the top, SREG
/// just below it.
const SAVED_SREG: usize = 34;
const SREG_I: u8 = 0x80;

/// Runs with interrupts off and the interrupted task's state on its stack.
extern "C" fn on_tick(sp: u16) -> u16 {
    // SAFETY: `sp` is what `save_context` just left, so this is the saved SREG byte.
    // The task had I set (the tick fired); give it back when the frame is restored.
    unsafe { *((sp as usize + SAVED_SREG) as *mut u8) |= SREG_I };
    tick::advance();
    probe::toggle_tick();
    unsafe {
        if CURRENT == MAIN {
            return sp; // `start` hasn't switched to the first task yet
        }

        // Most ticks wake nobody: one comparison instead of scanning every task.
        let mut switch = false;
        if tick::reached(NEXT_WAKE) {
            // SAFETY: CURRENT isn't MAIN (checked above), so it is a task id from `pick`.
            core::hint::assert_unchecked(CURRENT < TASKS);
            switch = wake_sleepers(PRIO[CURRENT]);
        }
        SLICE_LEFT = SLICE_LEFT.saturating_sub(1);
        // At the end of a slice, `next_task` hands over to an equal-priority task if
        // there is one and otherwise picks this task again with a fresh slice.
        if switch || SLICE_LEFT == 0 {
            return next_task(sp);
        }
    }
    sp // same task carries on: restore exactly what we saved
}

/// Pops every task whose deadline has come off the front of SLEEPERS and makes it
/// Ready, then points NEXT_WAKE at the new head. True if a woken task outranks
/// `prio`, the running task's.
///
/// Out of line so that the ticks that wake nobody (most of them) don't pay for the
/// registers this needs: inlined, the old scan over every task made each tick save
/// and restore up to 16 of them (M6).
#[inline(never)]
unsafe fn wake_sleepers(prio: u8) -> bool {
    unsafe {
        let now = tick::now();
        let mut outranked = false;
        while SLEEPERS != NONE {
            let t = SLEEPERS;
            // SAFETY: only task ids are ever linked into the list.
            core::hint::assert_unchecked(t < TASKS);
            if (now.wrapping_sub(WAKE_AT[t]) as i32) < 0 {
                break; // sorted: everyone after this one is due later still
            }
            SLEEPERS = NEXT_SLEEPER[t];
            STATE[t] = State::Ready;
            outranked |= PRIO[t] > prio;
        }
        NEXT_WAKE = if SLEEPERS == NONE {
            now.wrapping_add(FAR)
        } else {
            core::hint::assert_unchecked(SLEEPERS < TASKS);
            WAKE_AT[SLEEPERS]
        };
        outranked
    }
}

/// Stores the outgoing SP, picks the next task and returns its SP. Called with
/// interrupts off, from the yield path or the tick.
extern "C" fn next_task(sp: u16) -> u16 {
    #[cfg(feature = "bench-detail")]
    let t0 = detail::now();
    unsafe {
        // SAFETY: CURRENT only ever holds MAIN or a task id from `pick`, and `pick`
        // returns IDLE or an index from a `..TASKS` range. The compiler can't see
        // either across calls and statics, so these hints remove two bounds checks.
        core::hint::assert_unchecked(CURRENT <= MAIN);
        SAVED_SP[CURRENT] = sp;
        #[cfg(not(feature = "bench"))]
        run_clock::charge();
        #[cfg(feature = "bench-detail")]
        let p0 = detail::now();
        let next = pick();
        core::hint::assert_unchecked(next < TASKS);
        #[cfg(feature = "bench-detail")]
        detail::record(&raw mut detail::PICK, p0);
        if next != CURRENT {
            SWITCHES = SWITCHES.wrapping_add(1);
            CURRENT = next;
            probe::show_task(next);
        }
        SLICE_LEFT = SLICE;
        #[cfg(feature = "bench-detail")]
        detail::record(&raw mut detail::NEXT_TASK, t0);
        // `next`, not CURRENT: a `static mut` is re-read from RAM after every store.
        SAVED_SP[next]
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

/// The highest-priority Ready task. Equal priorities are scanned starting just after
/// the current task, so they rotate; the current task itself comes last.
///
/// Idle is always Ready and is the only task at priority 0 (`spawn` checks), so it is
/// the starting answer and any Ready task with a higher priority replaces it. Only a
/// strictly higher one replaces the best so far, so among equals the first in scan
/// order wins.
///
/// M6 history: the first version wrapped a single index with `(first + i) % TASKS`. The
/// AVR has no divide instruction, and that became a call to the 32-bit software
/// multiply `__mulsi3` on every pass: 416 of the 502 cycles `next_task` took. Two plain
/// range loops avoid the wrap entirely, and because `t` comes from `a..TASKS`, the
/// compiler can see it is in bounds and drops the per-access bounds checks too.
unsafe fn pick() -> usize {
    unsafe {
        // MAIN is TASKS, so "MAIN or the last task" both start the scan at 0.
        let start = if CURRENT + 1 >= TASKS { 0 } else { CURRENT + 1 };
        let mut best = IDLE;
        let mut best_prio = 0;
        let mut consider = |t: usize| {
            if STATE[t] == State::Ready && PRIO[t] > best_prio {
                best = t;
                best_prio = PRIO[t];
            }
        };
        for t in start..TASKS {
            consider(t);
        }
        for t in 0..start {
            consider(t);
        }
        best
    }
}

/// Sleeps until tick `deadline`, letting lower-priority tasks run meanwhile.
/// Returns at once if the deadline has already passed.
pub fn sleep_until(deadline: u32) {
    interrupt::free(|_| unsafe {
        if tick::reached(deadline) {
            return;
        }
        WAKE_AT[CURRENT] = deadline;
        STATE[CURRENT] = State::Sleeping;
        insert_sleeper(CURRENT, deadline);
        yield_now(); // resumes here, still inside the critical section, once woken
    });
}

/// Links task `id` into SLEEPERS in deadline order, after any task with the same
/// deadline. Interrupts are off.
///
/// Every pending deadline lies less than FAR ticks ahead, so the signed difference of
/// two of them says which comes first, even across the u32 wrap, without reading the
/// time.
unsafe fn insert_sleeper(id: usize, deadline: u32) {
    unsafe {
        let mut prev = NONE;
        let mut next = SLEEPERS;
        while next != NONE {
            // SAFETY: only task ids are ever linked into the list.
            core::hint::assert_unchecked(next < TASKS);
            if (WAKE_AT[next].wrapping_sub(deadline) as i32) > 0 {
                break;
            }
            prev = next;
            next = NEXT_SLEEPER[next];
        }
        NEXT_SLEEPER[id] = next;
        if prev == NONE {
            SLEEPERS = id;
            NEXT_WAKE = deadline; // the new head
        } else {
            core::hint::assert_unchecked(prev < TASKS);
            NEXT_SLEEPER[prev] = id;
        }
    }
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
        // Interrupts off from reading NEXT_WAKE to `sleep`, so the tick can't change it
        // or end the period in between. Then lower the awake pin (D26) and sleep: the AVR
        // always executes the instruction after `sei` before it takes an interrupt, so a
        // tick can't land between `cbi` and `sleep` and leave the pin low while the CPU
        // is awake.
        // SAFETY: interrupts are on again before `sleep`, so a wake-up will come; the
        // `asm!` blocks are compiler barriers, so the NEXT_WAKE read stays between them.
        unsafe {
            asm!("cli");
            // Idle can run through many interrupts without a switch; charging it here
            // keeps its gaps shorter than the run clock's wrap (see `run_clock`).
            #[cfg(not(feature = "bench"))]
            run_clock::charge();
            tick::stretch_until(NEXT_WAKE);
            asm!("cbi 0x02, 4", "sei", "sleep");
        }
    }
}

/// A counting semaphore. `take` blocks while the count is 0; `give` increments it and
/// wakes the tasks waiting on it, switching at once if one outranks the caller.
/// For signalling between tasks. With an initial count of 1 it works as a lock, but one
/// without an owner (any task may `give`), so it can't lend priorities: use `Mutex`.
pub struct Semaphore {
    count: UnsafeCell<u8>,
}

// SAFETY: `count` is only touched inside interrupt::free.
unsafe impl Sync for Semaphore {}

impl Semaphore {
    pub const fn new(count: u8) -> Self {
        Semaphore { count: UnsafeCell::new(count) }
    }

    fn chan(&self) -> *const () {
        self as *const Self as *const ()
    }

    pub fn take(&self) {
        interrupt::free(|_| unsafe {
            while *self.count.get() == 0 {
                block_on(self.chan()); // resumes here once a `give` has woken us
            }
            *self.count.get() -= 1;
        });
    }

    pub fn give(&self) {
        interrupt::free(|_| unsafe {
            *self.count.get() = (*self.count.get()).saturating_add(1);
            // SAFETY: only tasks give, so CURRENT is a task id.
            core::hint::assert_unchecked(CURRENT < TASKS);
            if wake(self.chan(), PRIO[CURRENT]) {
                yield_now();
            }
        });
    }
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
pub struct Mutex {
    /// The owning task's id, or NONE.
    owner: UnsafeCell<usize>,
    /// How many tasks are blocked on it. With none, `unlock` has nothing to hand over
    /// and no priority to give back, and skips its scan over the tasks.
    waiters: UnsafeCell<u8>,
}

// SAFETY: both fields are only touched inside interrupt::free.
unsafe impl Sync for Mutex {}

impl Mutex {
    pub const fn new() -> Self {
        Mutex { owner: UnsafeCell::new(NONE), waiters: UnsafeCell::new(0) }
    }

    fn chan(&self) -> *const () {
        self as *const Self as *const ()
    }

    pub fn lock(&self) {
        interrupt::free(|_| unsafe {
            // SAFETY: only tasks lock, so CURRENT is a task id.
            core::hint::assert_unchecked(CURRENT < TASKS);
            let me = CURRENT;
            let owner = *self.owner.get();
            if owner == NONE {
                *self.owner.get() = me;
                return;
            }
            assert!(owner != me, "locking a mutex this task already holds");
            self.lend(PRIO[me]);
            *self.waiters.get() += 1;
            WANTS[me] = self;
            // `unlock` makes us the owner and clears WANTS before it wakes us.
            block_on(self.chan());
        });
    }

    /// Raises this mutex's owner to `prio`, then the owner of the mutex *that* task is
    /// waiting for, and so on down the chain. It stops at the first owner already at
    /// `prio` or above: every owner further down is at least as high, because each one
    /// was raised to its waiter's priority when that waiter blocked. So the walk ends,
    /// even around a deadlock cycle, with every task raised at most once.
    unsafe fn lend(&self, prio: u8) {
        unsafe {
            let mut m: *const Mutex = self;
            loop {
                let owner = *(*m).owner.get();
                // SAFETY: a mutex someone waits for has an owner, a task id.
                core::hint::assert_unchecked(owner < TASKS);
                if PRIO[owner] >= prio {
                    return;
                }
                PRIO[owner] = prio;
                m = WANTS[owner];
                if m.is_null() {
                    return;
                }
            }
        }
    }

    pub fn unlock(&self) {
        interrupt::free(|_| unsafe {
            // SAFETY: only tasks unlock, so CURRENT is a task id.
            core::hint::assert_unchecked(CURRENT < TASKS);
            let me = CURRENT;
            assert!(*self.owner.get() == me, "unlocking a mutex this task doesn't hold");
            // Nobody waiting: nobody to hand over to, and no priority to give back. Any
            // boost we have comes from waiters on our other mutexes, who still wait.
            if *self.waiters.get() == 0 {
                *self.owner.get() = NONE;
                return;
            }
            // One pass over the tasks finds both the next owner (the highest-priority
            // waiter for this mutex) and the priority we keep: our own, or that of a
            // task still waiting for another mutex we hold.
            let (mut next, mut next_prio) = (NONE, 0);
            let mut keep = BASE_PRIO[me];
            for t in 0..TASKS {
                let m = WANTS[t];
                if m.is_null() {
                    continue;
                }
                if m == self as *const Mutex {
                    if PRIO[t] > next_prio {
                        (next, next_prio) = (t, PRIO[t]);
                    }
                } else if *(*m).owner.get() == me && PRIO[t] > keep {
                    keep = PRIO[t];
                }
            }
            PRIO[me] = keep;
            *self.owner.get() = next;
            if next != NONE {
                core::hint::assert_unchecked(next < TASKS);
                *self.waiters.get() -= 1;
                WANTS[next] = null();
                WAITING_ON[next] = null();
                STATE[next] = State::Ready;
                if next_prio > keep {
                    yield_now();
                }
            }
        });
    }
}

/// Blocks the running task on wait channel `chan` until something calls `wake` for the
/// same address. Interrupts must be off: the caller has just found that it has to wait,
/// and nothing may wake it between that check and this call. It resumes still inside
/// its critical section and should check its condition again.
pub unsafe fn block_on(chan: *const ()) {
    unsafe {
        // SAFETY: only tasks block, so CURRENT is a task id.
        core::hint::assert_unchecked(CURRENT < TASKS);
        STATE[CURRENT] = State::Blocked;
        WAITING_ON[CURRENT] = chan;
        yield_now();
    }
}

/// Makes every task blocked on `chan` Ready. True if one of them has a higher priority
/// than `prio`. Interrupts must be off.
unsafe fn wake(chan: *const (), prio: u8) -> bool {
    unsafe {
        let mut outranked = false;
        for t in 0..TASKS {
            if STATE[t] == State::Blocked && WAITING_ON[t] == chan {
                STATE[t] = State::Ready;
                WAITING_ON[t] = null();
                outranked |= PRIO[t] > prio;
            }
        }
        outranked
    }
}

/// For interrupt handlers (interrupts are off): wakes the tasks blocked on `chan`, and
/// if one outranks the interrupted task, switches to it right away (see the top of this
/// file for how a switch from inside a handler works).
pub unsafe fn wake_from_isr(chan: *const ()) {
    unsafe {
        if CURRENT == MAIN {
            wake(chan, u8::MAX); // before `start`, which will pick the best task anyway
            return;
        }
        core::hint::assert_unchecked(CURRENT < TASKS);
        if wake(chan, PRIO[CURRENT]) {
            // The CPU may have been idle in a stretched tick period. The woken task needs
            // the right time and its 1 ms ticks, so end the stretch at the next ms.
            tick::cut_stretch();
            yield_now();
        }
    }
}

/// Context switches so far. With preemption a task can be interrupted halfway
/// through reading these four bytes, so the read needs a critical section.
pub fn switches() -> u32 {
    interrupt::free(|_| unsafe { SWITCHES })
}

/// Task `id`'s priority and state, for `top`.
pub fn task_info(id: usize) -> (u8, State) {
    interrupt::free(|_| unsafe { (PRIO[id], STATE[id]) })
}

/// The task running now.
pub fn current() -> usize {
    interrupt::free(|_| unsafe { CURRENT })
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
    use super::{CURRENT, TASKS};
    use arduino_hal::pac::TC3;

    /// Counts charged to each task, plus a slot for the boot context (MAIN).
    pub static mut RUN: [u32; TASKS + 1] = [0; TASKS + 1];
    /// Timer3's count when the running task was last charged.
    static mut SINCE: u16 = 0;

    pub fn start(tc3: TC3) {
        tc3.tccr3a().write(|w| unsafe { w.bits(0) }); // normal mode: count up, wrap at 65535
        tc3.tccr3b().write(|w| w.cs3().prescale_64());
    }

    /// Charges the running task for the counts since it was last charged. Interrupts off.
    #[inline(always)]
    pub unsafe fn charge() {
        unsafe {
            // SAFETY: `start` configured Timer3; the 16-bit read needs interrupts off.
            let now = TC3::steal().tcnt3().read().bits();
            core::hint::assert_unchecked(CURRENT <= TASKS);
            RUN[CURRENT] = RUN[CURRENT].wrapping_add(now.wrapping_sub(SINCE) as u32);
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
        run_clock::charge();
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
