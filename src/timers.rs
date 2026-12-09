//! Software timers (FreeRTOS's `xTimerCreate` family): a callback that runs once at a
//! given time, or every period, in a task of its own, the timer daemon.
//!
//! Callbacks run one after another in the daemon, with interrupts on, so they may take
//! locks, send to queues, notify, and start or stop timers (their own too). They must
//! not block: while one waits, every other timer is late. A slow callback makes the
//! timers after it late, but an auto-reload timer keeps its phase (`kernel::timers`).
//!
//! FreeRTOS sends the daemon commands through a queue. Here `start` and `stop` change
//! the table themselves, with interrupts off, and notify the daemon (bit `WAKE`) so it
//! works out again how long it may sleep. A notification that comes while the daemon is
//! still busy stays set, so the daemon sees it before it sleeps. Interrupt handlers do
//! the same with `start_from_isr` and `stop_from_isr` (FreeRTOS's `xTimerStartFromISR`
//! and `xTimerStopFromISR`).

use crate::sched::{self, TASKS};
use crate::tick;
use avr_device::interrupt;
use kernel::{Due, Timers};

/// How many timers an image can have. Each costs 9 bytes of table plus its callback,
/// and the daemon's scan grows with it, so only the prims image, which tests six, has
/// more than the demo's four.
pub const MAX: usize = if cfg!(feature = "prims") { 6 } else { 4 };
/// The daemon's notification bit.
const WAKE: u32 = 1;

static mut TABLE: Timers<MAX> = Timers::new();
/// Each running timer's callback, copied from its `Timer` by `start`.
static mut CALLBACKS: [fn(); MAX] = [|| {}; MAX];
static mut DAEMON: usize = TASKS;

/// Timer `id` (below `MAX`) and the callback it runs when it expires, usually in a
/// static: `static BLINK: Timer = Timer::new(0, blink);`. Give each id to one timer.
pub struct Timer {
    id: usize,
    callback: fn(),
}

#[allow(dead_code)]
impl Timer {
    pub const fn new(id: usize, callback: fn()) -> Timer {
        assert!(id < MAX, "no such timer");
        Timer { id, callback }
    }

    /// Starts the timer, or restarts it if it runs: it expires `after` ms from now, then
    /// every `period` ms, or only once if `period` is 0.
    pub fn start(&self, after: u32, period: u32) {
        self.start_at(tick::now().wrapping_add(after), period);
    }

    /// `start`, expiring first at tick `at`: for lining a timer up with other
    /// deadlines, as the demo's blink does.
    pub fn start_at(&self, at: u32, period: u32) {
        // SAFETY: interrupts are off; only this module touches TABLE and CALLBACKS.
        interrupt::free(|_| unsafe {
            CALLBACKS[self.id] = self.callback;
            (*&raw mut TABLE).start(self.id, at, period);
        });
        wake_daemon();
    }

    pub fn stop(&self) {
        // SAFETY: as in `start_at`.
        interrupt::free(|_| unsafe { (*&raw mut TABLE).stop(self.id) });
        // The daemon may now sleep longer than it needs to; waking it early for this
        // would cost a switch and change nothing.
    }

    pub fn active(&self) -> bool {
        // SAFETY: as in `start_at`.
        interrupt::free(|_| unsafe { (*&raw const TABLE).active[self.id] })
    }

    /// For interrupt handlers (interrupts are off): `start`. If that wakes the daemon and
    /// it outranks the interrupted task, the switch is requested for when the handler
    /// returns, as for every `_from_isr` call.
    pub unsafe fn start_from_isr(&self, after: u32, period: u32) {
        unsafe { start_from_isr(self.id, self.callback, after, period) }
    }

    /// For interrupt handlers (interrupts are off): `stop`. Like `stop`, it doesn't wake
    /// the daemon.
    #[inline(always)]
    pub unsafe fn stop_from_isr(&self) {
        // SAFETY: interrupts are off; only this module touches TABLE.
        unsafe { (*&raw mut TABLE).stop(self.id) }
    }
}

/// `Timer::start_from_isr`, out of line like the other `_from_isr` calls.
///
/// A handler can't take `now()` as it is. If it woke the CPU from idle in a stretched
/// tick period (tickless idle), `now()` is still the tick the stretch began on, up to
/// 255 ms ago, and a timer started from it would expire early, or at once. So it ends the
/// stretch first (`tick::cut_stretch`, which credits the whole milliseconds that have
/// passed), as the handlers that wake a task do.
#[cfg_attr(not(feature = "prims"), allow(dead_code))]
#[inline(never)]
unsafe fn start_from_isr(id: usize, callback: fn(), after: u32, period: u32) {
    tick::cut_stretch();
    let at = tick::now().wrapping_add(after);
    // SAFETY: interrupts are off; only this module touches TABLE, CALLBACKS and DAEMON.
    unsafe {
        CALLBACKS[id] = callback;
        (*&raw mut TABLE).start(id, at, period);
        if DAEMON < TASKS {
            sched::notify_from_isr(DAEMON, WAKE);
        }
    }
}

/// Lets the daemon know the table changed. Before the scheduler starts (from `spawn`)
/// there is nothing to do: the daemon reads the table when it first runs.
fn wake_daemon() {
    // SAFETY: DAEMON is set once, before interrupts are enabled.
    let daemon = unsafe { DAEMON };
    if daemon < TASKS && sched::current() < TASKS {
        sched::notify(daemon, WAKE);
    }
}

/// Spawns the daemon as task `id` at priority `prio`. Its priority is the callbacks':
/// a timer is late by however long higher-priority tasks keep the daemon waiting.
///
/// # Safety
/// As for `sched::spawn`.
pub unsafe fn spawn(id: usize, prio: u8) {
    unsafe {
        DAEMON = id;
        sched::spawn(id, prio, daemon);
    }
}

extern "C" fn daemon() -> ! {
    loop {
        // One timer at a time: the table is only touched with interrupts off, and the
        // callback runs with them on, so it can start and stop timers itself.
        // SAFETY: as in `Timer::start_at`.
        match interrupt::free(|_| unsafe { (*&raw mut TABLE).pop_due(tick::now()) }) {
            Due::Run(id) => interrupt::free(|_| unsafe { CALLBACKS[id] })(),
            // Until the next expiry or a `start`, whichever comes first.
            Due::At(at) => {
                sched::notify_wait_until(WAKE, at);
            }
            Due::Idle => {
                sched::notify_wait(WAKE);
            }
        }
    }
}
