//! mega-rtos's scheduling decisions as plain code over plain data: which task runs next,
//! the sorted list of sleepers, wait channels, semaphore counts, mutex ownership with
//! priority inheritance, message queues, deadlines on every blocking call, task
//! notifications, event groups and software timers' bookkeeping (`timers`). Interrupt
//! handlers have their own queue send, semaphore give, notify and event set (`_from_isr`).
//! Nothing here touches registers, interrupts or stacks, so it builds and is unit-tested
//! on a PC (`cargo test`, see the README).
//!
//! The firmware's `sched` module keeps one [`Sched`] in a static and calls into it with
//! interrupts off. It does the mechanism itself: critical sections, saving and restoring
//! registers, and switching stacks whenever a function here says a switch is due.
//!
//! The hot paths (`pick`, the tick's `wake_due`, the semaphore and mutex fast paths) are
//! `#[inline(always)]`: inlined against the firmware's static, they compile to absolute
//! loads and stores, as the separate statics before them did. Moving here cost the bench
//! nothing measurable (README, "The kernel crate").
#![cfg_attr(not(test), no_std)]

use core::cell::UnsafeCell;
use core::hint::assert_unchecked;
use core::mem::MaybeUninit;
use core::ptr::null;

pub mod timers;
pub use timers::{Due, Timers};
pub mod watch;
pub mod control;
pub use watch::Watch;

/// Ends the sleeper list; an unowned mutex's owner.
pub const NONE: usize = usize::MAX;
/// Task 0 is the idle task, the only one at priority 0.
pub const IDLE: usize = 0;
/// About 24.8 days of ticks: the furthest ahead a wrapping `u32` comparison can see.
pub const FAR: u32 = i32::MAX as u32;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Ready,
    Sleeping,
    Blocked,
}

/// What a blocking call with a deadline did (`take_until`, `lock_until`, `send_until`,
/// `receive_until`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Timed<T> {
    /// It went through, with what the call without a deadline returns.
    Done(T),
    /// The current task now waits: Blocked, and on the sleeper list until the deadline.
    /// The caller switches away and, once woken by either, calls again.
    Waiting,
    /// It couldn't go through and the deadline has come: give up.
    TimedOut,
}

/// Whether tick `deadline` has come at tick `now`. Like the sleeper list, this takes the
/// signed difference, so it keeps working across the u32 wrap.
#[inline(always)]
pub fn passed(now: u32, deadline: u32) -> bool {
    now.wrapping_sub(deadline) as i32 >= 0
}

/// The scheduler's state for `N` tasks. Task ids are `0..N`; `current == N` means the
/// boot context, before the first switch.
///
/// The methods marked `unsafe` rely on the invariants this type keeps: `current` is a
/// task id or `N`, the sleeper list links only task ids, and a mutex somebody waits for
/// has an owner. They use those as hints that remove bounds checks on the AVR; the
/// fields are public for the firmware's `spawn` and `top`, which must keep them.
pub struct Sched<const N: usize> {
    pub current: usize,
    pub state: [State; N],
    /// The priority each task runs at: its own (`base_prio`), or higher while it holds a
    /// mutex a higher-priority task is waiting for.
    pub prio: [u8; N],
    pub base_prio: [u8; N],
    /// The mutex each task is blocked on, or null. `lock` follows these from owner to
    /// owner to pass a priority boost down a chain of locks.
    pub wants: [*const Mutex; N],
    /// What each Blocked task waits for: any address works as a wait channel (a
    /// semaphore, a UART buffer), as with Unix's sleep/wakeup.
    pub waiting_on: [*const (); N],
    pub wake_at: [u32; N],
    /// The sleeping tasks as a linked list sorted by deadline, soonest first (FreeRTOS
    /// keeps its delayed tasks the same way): `sleepers` is the first, `next_sleeper[t]`
    /// the one after `t`, `NONE` ends the list. `sleep` inserts in order, in the task's
    /// own time, so the tick only ever looks at the head.
    pub sleepers: usize,
    pub next_sleeper: [usize; N],
    /// The head's deadline, or `FAR` ticks ahead when nobody sleeps. The tick compares
    /// the time with this one value and does nothing else unless it has come. It is
    /// never later than the head's deadline, but it can be earlier: when a wake-up takes
    /// the last task off the list (`cancel_timeout`), it stays, and the tick finds the
    /// list empty at that time and sets it `FAR` ahead.
    pub next_wake: u32,
    /// Whether each Blocked task also has a deadline (a `*_until` call). Then it is on the
    /// sleeper list too, and whichever comes first takes it off both: a wake-up cancels
    /// the deadline (`cancel_timeout`), and the deadline undoes the wait (`time_out`).
    pub timed: [bool; N],
    /// Each task's notification bits: set by `notify`, taken (and cleared) by the task's
    /// own `notify_wait`. FreeRTOS's notification value, used with `eSetBits`.
    pub notify_bits: [u32; N],
    /// The bits a task blocked in `notify_wait` or `wait_bits` waits for. One array serves
    /// both: a task waits for one thing at a time, and each reads it only for the tasks
    /// it knows wait on it (`notify_waiting`, an event group's channel).
    pub wait_mask: [u32; N],
    /// For a task in `wait_bits`: `event::ALL` and `event::CLEAR` as it asked, plus
    /// `GOT` once `set_bits` has woken it with its result in `wait_got`.
    pub wait_flags: [u8; N],
    /// The event group's bits when the task's condition held, before any clearing:
    /// what `wait_bits` returns once the task runs again. The bits may have changed by
    /// then (FreeRTOS keeps the same value for the same reason).
    pub wait_got: [u32; N],
    /// 1 while the task waits in `notify_wait`, else 0. A waiter count with at most one
    /// waiter, so that, like every object's, its address is the wait channel and a
    /// timeout can take the task out of it (`time_out`).
    pub notify_waiting: [u8; N],
}

impl<const N: usize> Sched<N> {
    pub const fn new() -> Self {
        Sched {
            current: N,
            state: [State::Ready; N],
            prio: [0; N],
            base_prio: [0; N],
            wants: [null(); N],
            waiting_on: [null(); N],
            wake_at: [0; N],
            sleepers: NONE,
            next_sleeper: [NONE; N],
            next_wake: FAR,
            timed: [false; N],
            notify_bits: [0; N],
            wait_mask: [0; N],
            notify_waiting: [0; N],
            wait_flags: [0; N],
            wait_got: [0; N],
        }
    }

    /// Registers task `id` at priority `prio`, Ready. Only the idle task may have
    /// priority 0, because `pick` falls back to it.
    pub fn add(&mut self, id: usize, prio: u8) {
        assert!((id == IDLE) == (prio == 0), "idle, and only idle, has priority 0");
        self.prio[id] = prio;
        self.base_prio[id] = prio;
        self.state[id] = State::Ready;
    }

    /// The highest-priority Ready task. Equal priorities are scanned starting just after
    /// the current task, so they rotate; the current task itself comes last.
    ///
    /// Idle is always Ready and is the only task at priority 0, so it is the starting
    /// answer and any Ready task with a higher priority replaces it. Only a strictly
    /// higher one replaces the best so far, so among equals the first in scan order wins.
    ///
    /// M6 history: the first version wrapped a single index with `(first + i) % TASKS`.
    /// The AVR has no divide instruction, and that became a call to the 32-bit software
    /// multiply `__mulsi3` on every pass: 416 of the 502 cycles `next_task` took. Two
    /// plain range loops avoid the wrap entirely, and because `t` comes from `a..N`, the
    /// compiler can see it is in bounds and drops the per-access bounds checks too.
    #[inline(always)]
    pub fn pick(&self) -> usize {
        // Byte-wide indices (N is at most 255, checked at compile time): with usize ones
        // the AVR build kept a 16-bit index and a pointer live together and had to save
        // four more registers on every switch.
        const { assert!(N <= u8::MAX as usize, "task ids must fit in a byte") };
        let n = N as u8;
        // The boot context is N, so "boot context or the last task" both start at 0.
        let start = if self.current + 1 >= N { 0 } else { self.current as u8 + 1 };
        let mut best = IDLE as u8;
        let mut best_prio = 0;
        let mut consider = |t: u8| {
            let t_ = t as usize;
            if self.state[t_] == State::Ready && self.prio[t_] > best_prio {
                best = t;
                best_prio = self.prio[t_];
            }
        };
        for t in start..n {
            consider(t);
        }
        for t in 0..start {
            consider(t);
        }
        best as usize
    }

    /// Puts the current task to sleep until tick `deadline`. The caller has checked that
    /// the deadline hasn't passed, and switches away afterwards.
    ///
    /// # Safety
    /// `current` must be a task id.
    #[inline(always)]
    pub unsafe fn sleep(&mut self, deadline: u32) {
        let id = self.current;
        unsafe { assert_unchecked(id < N) };
        self.wake_at[id] = deadline;
        self.state[id] = State::Sleeping;
        unsafe { self.insert_sleeper(id, deadline) };
    }

    /// Links task `id` into the sleeper list in deadline order, after any task with the
    /// same deadline.
    ///
    /// Every pending deadline lies less than FAR ticks ahead, so the signed difference of
    /// two of them says which comes first, even across the u32 wrap, without reading the
    /// time.
    ///
    /// # Safety
    /// The list may link only task ids (`Sched` keeps that).
    #[inline(always)]
    unsafe fn insert_sleeper(&mut self, id: usize, deadline: u32) {
        let mut prev = NONE;
        let mut next = self.sleepers;
        while next != NONE {
            unsafe { assert_unchecked(next < N) };
            if (self.wake_at[next].wrapping_sub(deadline) as i32) > 0 {
                break;
            }
            prev = next;
            next = self.next_sleeper[next];
        }
        self.next_sleeper[id] = next;
        if prev == NONE {
            self.sleepers = id;
            self.next_wake = deadline; // the new head
        } else {
            unsafe { assert_unchecked(prev < N) };
            self.next_sleeper[prev] = id;
        }
    }

    /// At tick `now`: pops every task whose deadline has come off the front of the
    /// sleeper list and makes it Ready, then points `next_wake` at the new head. A Blocked
    /// task whose deadline came first has its wait undone (`time_out`). True if a woken
    /// task outranks `prio`, the running task's.
    ///
    /// # Safety
    /// The list may link only task ids (`Sched` keeps that), and `current` must be a task
    /// id.
    #[inline(always)]
    pub unsafe fn wake_due(&mut self, now: u32, prio: u8) -> bool {
        let mut outranked = false;
        let mut timed_out = false;
        while self.sleepers != NONE {
            let t = self.sleepers;
            unsafe { assert_unchecked(t < N) };
            if (now.wrapping_sub(self.wake_at[t]) as i32) < 0 {
                break; // sorted: everyone after this one is due later still
            }
            self.sleepers = self.next_sleeper[t];
            if self.timed[t] {
                // A deadline: undone after the loop. A call in here would make this loop
                // keep its values in callee-saved registers, which every tick that wakes
                // a sleeper would then save and restore (3 more, measured).
                timed_out = true;
            } else {
                self.state[t] = State::Ready;
                outranked |= self.prio[t] > prio;
            }
        }
        self.next_wake = if self.sleepers == NONE {
            now.wrapping_add(FAR)
        } else {
            unsafe { assert_unchecked(self.sleepers < N) };
            self.wake_at[self.sleepers]
        };
        if timed_out {
            outranked = unsafe { self.time_out_due(now) };
        }
        outranked
    }

    /// For `wake_due`, which found deadlines of Blocked tasks among the due ones and has
    /// taken them off the list: undoes those waits (`time_out`). They are exactly the
    /// Blocked tasks with a deadline (`timed`) that has passed. Every task still on the
    /// list is due later, and a task popped earlier no longer has `timed` set. Then says
    /// whether a Ready task outranks the current one. A timeout can take a lent priority
    /// back from the running task itself, so the priority `wake_due` was given may be
    /// out of date.
    ///
    /// # Safety
    /// `current` must be a task id; as for `time_out`.
    #[inline(never)]
    #[cold]
    unsafe fn time_out_due(&mut self, now: u32) -> bool {
        for t in 0..N {
            if self.timed[t] && self.state[t] == State::Blocked && passed(now, self.wake_at[t]) {
                unsafe { self.time_out(t) };
            }
        }
        unsafe { self.outranked() }
    }

    /// Marks the current task Blocked on wait channel `chan`. The caller switches away
    /// afterwards, and checks its condition again when it is woken.
    ///
    /// # Safety
    /// `current` must be a task id.
    #[inline(always)]
    pub unsafe fn block(&mut self, chan: *const ()) {
        let id = self.current;
        unsafe { assert_unchecked(id < N) };
        self.state[id] = State::Blocked;
        self.waiting_on[id] = chan;
    }

    /// Like `block`, but only until tick `deadline`: the task goes on the sleeper list
    /// too. `chan` must be the address of the waiter count the task has just counted
    /// itself in (every kernel object waits on its own count's address), because a
    /// timeout takes it back out of that count (`time_out`).
    ///
    /// # Safety
    /// `current` must be a task id.
    #[inline(always)]
    unsafe fn block_until(&mut self, chan: *const (), deadline: u32) {
        let id = self.current;
        unsafe { assert_unchecked(id < N) };
        self.state[id] = State::Blocked;
        self.waiting_on[id] = chan;
        self.wake_at[id] = deadline;
        self.timed[id] = true;
        unsafe { self.insert_sleeper(id, deadline) };
    }

    /// Makes every task blocked on `chan` Ready. True if one of them has a higher
    /// priority than `prio`.
    #[inline(always)]
    pub fn wake(&mut self, chan: *const (), prio: u8) -> bool {
        let mut outranked = false;
        for t in 0..N {
            if self.state[t] == State::Blocked && self.waiting_on[t] == chan {
                self.state[t] = State::Ready;
                self.waiting_on[t] = null();
                if self.timed[t] {
                    unsafe { self.cancel_timeout(t) };
                }
                outranked |= self.prio[t] > prio;
            }
        }
        outranked
    }

    /// Task `t` got what it waited for before its deadline: takes it off the sleeper
    /// list. Out of line, so the wake-ups of tasks without a deadline (all of them, until
    /// something calls a `*_until`) pay only for the check of `timed`.
    ///
    /// # Safety
    /// `t` must be a task id on the sleeper list.
    #[inline(never)]
    #[cold]
    unsafe fn cancel_timeout(&mut self, t: usize) {
        self.timed[t] = false;
        let next = self.next_sleeper[t];
        if self.sleepers == t {
            self.sleepers = next;
            if next != NONE {
                unsafe { assert_unchecked(next < N) };
                self.next_wake = self.wake_at[next];
            }
            return;
        }
        let mut p = self.sleepers;
        while p != NONE {
            unsafe { assert_unchecked(p < N) };
            if self.next_sleeper[p] == t {
                self.next_sleeper[p] = next;
                return;
            }
            p = self.next_sleeper[p];
        }
    }

    /// Task `t`'s deadline came before what it waited for: undoes its wait and makes it
    /// Ready. It leaves the waiter count it was counted in (its channel's address, see
    /// `block_until`). It is still counted there: a `give` or a `send` that had reset the
    /// count would have woken it and cancelled the deadline. A task that waited for a
    /// mutex also stops lending its priority, all the way down the chain of owners
    /// (`give_back`). FreeRTOS does that for the direct owner only
    /// (`vTaskPriorityDisinheritAfterTimeout`).
    ///
    /// # Safety
    /// `t` must be a task id that is Blocked with a deadline (`timed`).
    #[inline(always)]
    unsafe fn time_out(&mut self, t: usize) {
        self.timed[t] = false;
        self.state[t] = State::Ready;
        let chan = self.waiting_on[t];
        self.waiting_on[t] = null();
        let m = self.wants[t];
        unsafe {
            *(chan as *mut u8) -= 1;
            if !m.is_null() {
                self.wants[t] = null();
                self.give_back(m);
            }
        }
    }

    /// After a waiter for `m` gave up: sets `m`'s owner to the priority it is still due
    /// (its own, or the highest of the tasks still waiting for a mutex it holds), then
    /// does the same for the owner of the mutex *that* task waits for, and so on. It stops
    /// at the first owner whose priority doesn't change: everything further down the
    /// chain depends only on the priorities above it.
    ///
    /// # Safety
    /// Every mutex in `wants` must still exist; a mutex somebody waits for has an owner.
    unsafe fn give_back(&mut self, m: *const Mutex) {
        let mut m = m;
        loop {
            unsafe {
                let owner = *(*m).owner.get();
                // Freed while every task waiting for it was suspended (`unlock`).
                if owner == NONE {
                    return;
                }
                assert_unchecked(owner < N);
                if self.suspended(owner) {
                    return; // it stays at 0: `resume` works its priority out afresh
                }
                let mut due = self.base_prio[owner];
                for t in 0..N {
                    let w = self.wants[t];
                    if !w.is_null() && *(*w).owner.get() == owner && self.prio[t] > due {
                        due = self.prio[t];
                    }
                }
                if due == self.prio[owner] {
                    return;
                }
                self.prio[owner] = due;
                m = self.wants[owner];
            }
            if m.is_null() {
                return;
            }
        }
    }

    /// Whether a Ready task outranks the current one.
    ///
    /// # Safety
    /// `current` must be a task id.
    #[inline(always)]
    unsafe fn outranked(&self) -> bool {
        let me = unsafe { self.current_prio() };
        (0..N).any(|t| self.state[t] == State::Ready && self.prio[t] > me)
    }

    /// The current task takes one from `s` if its count isn't 0 (false: done). Otherwise
    /// it blocks on `s` and counts itself as a waiter (true): the caller switches away and
    /// calls this again once a `give` has woken it.
    ///
    /// # Safety
    /// `current` must be a task id, and nothing else may touch `s` meanwhile.
    #[inline(always)]
    pub unsafe fn take(&mut self, s: &Semaphore) -> bool {
        unsafe {
            if s.try_take() {
                return false;
            }
            *s.waiters.get() += 1;
            self.block(s.chan());
        }
        true
    }

    /// Adds one to `s` and wakes the tasks waiting for it. True if one of them outranks
    /// the current task, which should then switch.
    ///
    /// With nobody waiting there is nothing to wake, and the scan over the tasks is
    /// skipped (the mutex's shortcut). `wake` readies every waiter, so the count goes back
    /// to 0; a woken task that finds the semaphore taken again counts itself again.
    ///
    /// # Safety
    /// `current` must be a task id, and nothing else may touch `s` meanwhile.
    #[inline(always)]
    pub unsafe fn give(&mut self, s: &Semaphore) -> bool {
        unsafe {
            s.add();
            if *s.waiters.get() == 0 {
                return false;
            }
            *s.waiters.get() = 0;
            self.wake(s.chan(), self.current_prio())
        }
    }

    /// `take` with a deadline: takes one from `s` if it can (`Done`). If it can't and tick
    /// `deadline` has come at tick `now`, `TimedOut`. Otherwise the current task blocks on
    /// `s` until `deadline` at the latest (`Waiting`): the caller switches away and calls
    /// again once woken, by a `give` or by the deadline.
    ///
    /// # Safety
    /// As for `take`.
    #[inline(always)]
    pub unsafe fn take_until(&mut self, s: &Semaphore, deadline: u32, now: u32) -> Timed<()> {
        unsafe {
            if s.try_take() {
                return Timed::Done(());
            }
            if passed(now, deadline) {
                return Timed::TimedOut;
            }
            *s.waiters.get() += 1;
            self.block_until(s.chan(), deadline);
        }
        Timed::Waiting
    }

    /// The current task's priority.
    ///
    /// # Safety
    /// `current` must be a task id.
    #[inline(always)]
    pub unsafe fn current_prio(&self) -> u8 {
        unsafe { assert_unchecked(self.current < N) };
        self.prio[self.current]
    }

    /// The current task takes `m` if it is free (false: done). If another task holds it,
    /// lends that owner the current task's priority and records the wait (true): the
    /// caller then blocks on `m.chan()`, and `unlock` makes it the owner before waking it.
    ///
    /// # Safety
    /// `current` must be a task id, and every mutex in `wants` must still exist.
    #[inline(always)]
    pub unsafe fn lock(&mut self, m: &Mutex) -> bool {
        let me = self.current;
        unsafe {
            assert_unchecked(me < N);
            let owner = *m.owner.get();
            if owner == NONE {
                *m.owner.get() = me;
                return false;
            }
            assert!(owner != me, "locking a mutex this task already holds");
            self.lend(m, self.prio[me]);
            *m.waiters.get() += 1;
        }
        self.wants[me] = m;
        true
    }

    /// `lock` with a deadline: takes `m` if it is free (`Done`). If another task holds it
    /// and tick `deadline` has come at tick `now`, `TimedOut`. Otherwise it lends the owner
    /// the current task's priority, as `lock` does, and blocks until `deadline` at the
    /// latest (`Waiting`). The caller switches away. Once it runs again it holds `m`
    /// (`holds`: `unlock` handed it over) or the deadline came first (`time_out` undid the
    /// wait and the priority lending); then it may call again for a last try.
    ///
    /// # Safety
    /// As for `lock`.
    #[inline(always)]
    pub unsafe fn lock_until(&mut self, m: &Mutex, deadline: u32, now: u32) -> Timed<()> {
        unsafe {
            let owner = *m.owner.get();
            if owner != NONE && passed(now, deadline) {
                assert!(owner != self.current, "locking a mutex this task already holds");
                return Timed::TimedOut;
            }
            if !self.lock(m) {
                return Timed::Done(());
            }
            self.block_until(m.chan(), deadline);
        }
        Timed::Waiting
    }

    /// Whether the current task holds `m`.
    ///
    /// # Safety
    /// Nothing else may touch `m` meanwhile.
    #[inline(always)]
    pub unsafe fn holds(&self, m: &Mutex) -> bool {
        unsafe { *m.owner.get() == self.current }
    }

    /// Raises `m`'s owner to `prio`, then the owner of the mutex *that* task is waiting
    /// for, and so on down the chain. It stops at the first owner already at `prio` or
    /// above: every owner further down is at least as high, because each one was raised
    /// to its waiter's priority when that waiter blocked. So the walk ends, even around a
    /// deadlock cycle, with every task raised at most once.
    unsafe fn lend(&mut self, m: &Mutex, prio: u8) {
        let mut m: *const Mutex = m;
        loop {
            unsafe {
                let owner = *(*m).owner.get();
                // A mutex someone waits for has an owner, a task id.
                assert_unchecked(owner < N);
                if self.suspended(owner) || self.prio[owner] >= prio {
                    return;
                }
                self.prio[owner] = prio;
                m = self.wants[owner];
            }
            if m.is_null() {
                return;
            }
        }
    }

    /// The current task releases `m`. It goes straight to the highest-priority waiter
    /// (the lowest task id among equals), which becomes Ready, so a lower-priority task
    /// can't take it in between. The caller drops back to its own priority, or to the
    /// highest priority still waiting for another mutex it holds. True if the new owner
    /// now outranks the caller, which should then switch to it.
    ///
    /// # Safety
    /// `current` must be a task id, and every mutex in `wants` must still exist.
    #[inline(always)]
    pub unsafe fn unlock(&mut self, m: &Mutex) -> bool {
        let me = self.current;
        unsafe {
            assert_unchecked(me < N);
            assert!(*m.owner.get() == me, "unlocking a mutex this task doesn't hold");
            // Nobody waiting: nobody to hand over to, and no priority to give back. Any
            // boost we have comes from waiters on our other mutexes, who still wait.
            if *m.waiters.get() == 0 {
                *m.owner.get() = NONE;
                return false;
            }
        }
        // One pass over the tasks finds both the next owner (the highest-priority waiter
        // for this mutex) and the priority we keep: our own, or that of a task still
        // waiting for another mutex we hold.
        let (mut next, mut next_prio) = (NONE, 0);
        let mut keep = self.base_prio[me];
        for t in 0..N {
            let w = self.wants[t];
            if w.is_null() {
                continue;
            }
            if w == m as *const Mutex {
                if self.prio[t] > next_prio {
                    (next, next_prio) = (t, self.prio[t]);
                }
            } else if unsafe { *(*w).owner.get() } == me && self.prio[t] > keep {
                keep = self.prio[t];
            }
        }
        self.prio[me] = keep;
        // NONE also if only suspended tasks wait (priority 0, never above `next_prio`):
        // the mutex is left free, and `resume` gives it to them.
        unsafe { *m.owner.get() = next };
        if next == NONE {
            return false;
        }
        unsafe {
            assert_unchecked(next < N);
            self.hand_over(m, next);
        }
        next_prio > keep
    }

    /// Makes `next`, which waits for `m`, its owner and Ready.
    ///
    /// # Safety
    /// `next` must be a task id counted in `m`'s waiters.
    #[inline(always)]
    unsafe fn hand_over(&mut self, m: &Mutex, next: usize) {
        unsafe {
            *m.owner.get() = next;
            *m.waiters.get() -= 1;
        }
        self.wants[next] = null();
        self.waiting_on[next] = null();
        self.state[next] = State::Ready;
        if self.timed[next] {
            unsafe { self.cancel_timeout(next) };
        }
    }

    /// Whether task `t` is suspended or deleted. Only idle has priority 0 of its own, so
    /// any other task at 0 is out of the running: `pick` passes over it, and waking it
    /// outranks nobody, so neither needs a check of its own.
    #[inline(always)]
    pub fn suspended(&self, t: usize) -> bool {
        t != IDLE && self.prio[t] == 0
    }

    /// Stops task `t` from running until `resume`, as FreeRTOS's `vTaskSuspend` does.
    /// What it was doing goes on: a sleep's or a wait's deadline still passes, and a
    /// wake-up still reaches it. Mutexes it holds stay held. A mutex it waits for stops
    /// getting its priority. True if the current task must now switch away: it is `t`, or
    /// taking that priority back left a Ready task above it.
    ///
    /// # Safety
    /// `current` must be a task id, and every mutex in `wants` must still exist.
    pub unsafe fn suspend(&mut self, t: usize) -> bool {
        assert!(t != IDLE, "idle can't be suspended");
        self.prio[t] = 0;
        let m = self.wants[t];
        if m.is_null() {
            return t == self.current;
        }
        unsafe {
            self.give_back(m);
            t == self.current || self.outranked()
        }
    }

    /// Lets a suspended task run again (`vTaskResume`). Nothing for a task that isn't
    /// suspended: calls don't count. A mutex it was waiting for, freed meanwhile, is now
    /// its own. True if a task now outranks the current one, which should then switch.
    ///
    /// # Safety
    /// As for `suspend`.
    pub unsafe fn resume(&mut self, t: usize) -> bool {
        if !self.suspended(t) || self.base_prio[t] == 0 {
            return false;
        }
        // Its own priority, or that of a task waiting for a mutex it holds.
        let mut prio = self.base_prio[t];
        for w in 0..N {
            let m = self.wants[w];
            if !m.is_null() && unsafe { *(*m).owner.get() } == t && self.prio[w] > prio {
                prio = self.prio[w];
            }
        }
        self.prio[t] = prio;
        let m = self.wants[t];
        if !m.is_null() {
            unsafe {
                if *(*m).owner.get() == NONE {
                    self.hand_over(&*m, t);
                } else {
                    self.lend(&*m, prio);
                }
            }
        }
        // Before the first switch there is no running task to outrank.
        self.current < N && unsafe { self.outranked() }
    }

    /// Stops task `t` for good (`vTaskDelete`): it also leaves whatever it was waiting
    /// for, and `resume` won't bring it back. As in FreeRTOS, a mutex it holds is never
    /// released, so delete a task only when it holds none. True if the current task must
    /// switch away (never to return, if it is `t`).
    ///
    /// # Safety
    /// As for `suspend`.
    pub unsafe fn delete(&mut self, t: usize) -> bool {
        let switch = unsafe { self.suspend(t) };
        unsafe {
            match self.state[t] {
                State::Ready => {}
                State::Sleeping => self.cancel_timeout(t), // off the sleeper list
                State::Blocked => {
                    if self.timed[t] {
                        self.cancel_timeout(t);
                    }
                    // Every wait channel is the address of the count the task is in.
                    *(self.waiting_on[t] as *mut u8) -= 1;
                    self.waiting_on[t] = null();
                    self.wants[t] = null();
                }
            }
        }
        self.state[t] = State::Ready;
        self.base_prio[t] = 0;
        switch
    }

    /// A slot a new task can have: the lowest-numbered one that was deleted or never
    /// used, both of which have no priority of their own. None if every slot is taken.
    pub fn free_slot(&self) -> Option<usize> {
        (0..N).find(|&t| t != IDLE && self.base_prio[t] == 0)
    }

    /// Gives free slot `t` to a new task at priority `prio` (FreeRTOS's `xTaskCreate` after
    /// a `vTaskDelete`). The task starts suspended, so the slot is taken but nothing runs
    /// on its stack while the firmware builds a fresh one; `resume` then starts it.
    ///
    /// `delete` already took the old task out of every wait and off the sleeper list, and
    /// each wait sets its other fields afresh. Two things are left over: notification bits,
    /// as other tasks can still notify a deleted task, and the event result `set_bits` saved
    /// for a task that was deleted before it ran again.
    pub fn reuse(&mut self, t: usize, prio: u8) {
        assert!(t != IDLE && self.base_prio[t] == 0, "that slot isn't free");
        self.notify_bits[t] = 0;
        self.wait_flags[t] = 0; // a result `set_bits` saved for the old task (`event::GOT`)
        self.add(t, prio); // Ready, its own priority `prio`; asserts that isn't 0
        self.prio[t] = 0; // suspended until `resume`
    }

    /// `lock` for a recursive mutex: if the current task already holds it, counts one more
    /// lock (false: done), else as `lock`.
    ///
    /// # Safety
    /// As for `lock`.
    #[inline(always)]
    pub unsafe fn lock_recursive(&mut self, r: &RecursiveMutex) -> bool {
        unsafe {
            if self.holds(&r.mutex) {
                r.count_another();
                return false;
            }
            self.lock(&r.mutex)
        }
    }

    /// `lock_until` for a recursive mutex. A task that already holds it gets one more lock
    /// at once, whatever the deadline says: there is nobody to wait for.
    ///
    /// # Safety
    /// As for `lock`.
    #[inline(always)]
    pub unsafe fn lock_recursive_until(&mut self, r: &RecursiveMutex, deadline: u32, now: u32) -> Timed<()> {
        unsafe {
            if self.holds(&r.mutex) {
                r.count_another();
                return Timed::Done(());
            }
            self.lock_until(&r.mutex, deadline, now)
        }
    }

    /// Takes back one lock. The mutex is released, as by `unlock`, only when the current
    /// task has unlocked it as often as it locked it; until then nobody else can get it,
    /// and any priority it has been lent stays. True if the caller should now switch.
    ///
    /// # Safety
    /// As for `unlock`.
    #[inline(always)]
    pub unsafe fn unlock_recursive(&mut self, r: &RecursiveMutex) -> bool {
        unsafe {
            let again = r.again.get();
            if *again > 0 && self.holds(&r.mutex) {
                *again -= 1;
                return false;
            }
            // Also catches a task that doesn't hold it: `unlock` checks the owner.
            self.unlock(&r.mutex)
        }
    }

    /// The current task puts `item` at the back of `q`. `Some(switch)` once it is in,
    /// with `switch` true if that woke a receiver that outranks the current task, which
    /// should then switch to it. `None` if `q` is full: the task is now blocked until a
    /// `receive` makes room, and the caller switches away and calls this again with the
    /// same item once woken.
    ///
    /// # Safety
    /// `current` must be a task id, and nothing else may touch `q` meanwhile.
    #[inline(always)]
    pub unsafe fn send<T: Copy, const C: usize>(&mut self, q: &Queue<T, C>, item: T) -> Option<bool> {
        unsafe {
            if !q.try_send(item) {
                *q.senders.get() += 1;
                self.block(q.not_full());
                return None;
            }
            Some(self.wake_waiters(&q.receivers))
        }
    }

    /// The current task takes the item at the front of `q`. `Some((item, switch))` if
    /// there was one, with `switch` true if taking it woke a sender that outranks the
    /// current task. `None` if `q` is empty: the task is now blocked until a `send`, and
    /// the caller switches away and calls this again once woken.
    ///
    /// # Safety
    /// `current` must be a task id, and nothing else may touch `q` meanwhile.
    #[inline(always)]
    pub unsafe fn receive<T: Copy, const C: usize>(&mut self, q: &Queue<T, C>) -> Option<(T, bool)> {
        unsafe {
            let Some(item) = q.try_receive() else {
                *q.receivers.get() += 1;
                self.block(q.not_empty());
                return None;
            };
            Some((item, self.wake_waiters(&q.senders)))
        }
    }

    /// `send` with a deadline: `Done(switch)` once `item` is in, as `send` returns it;
    /// `TimedOut` if `q` is full and tick `deadline` has come at tick `now`; otherwise
    /// `Waiting`, blocked until a `receive` makes room or `deadline` comes, whichever is
    /// first. The caller switches away and then calls again with the same item.
    ///
    /// # Safety
    /// As for `send`.
    #[inline(always)]
    pub unsafe fn send_until<T: Copy, const C: usize>(
        &mut self,
        q: &Queue<T, C>,
        item: T,
        deadline: u32,
        now: u32,
    ) -> Timed<bool> {
        unsafe {
            if q.try_send(item) {
                return Timed::Done(self.wake_waiters(&q.receivers));
            }
            if passed(now, deadline) {
                return Timed::TimedOut;
            }
            *q.senders.get() += 1;
            self.block_until(q.not_full(), deadline);
        }
        Timed::Waiting
    }

    /// `receive` with a deadline: `Done((item, switch))`, as `receive` returns them;
    /// `TimedOut` if `q` is empty and tick `deadline` has come at tick `now`; otherwise
    /// `Waiting`, blocked until a `send` or `deadline`, whichever is first.
    ///
    /// # Safety
    /// As for `receive`.
    #[inline(always)]
    pub unsafe fn receive_until<T: Copy, const C: usize>(
        &mut self,
        q: &Queue<T, C>,
        deadline: u32,
        now: u32,
    ) -> Timed<(T, bool)> {
        unsafe {
            if let Some(item) = q.try_receive() {
                return Timed::Done((item, self.wake_waiters(&q.senders)));
            }
            if passed(now, deadline) {
                return Timed::TimedOut;
            }
            *q.receivers.get() += 1;
            self.block_until(q.not_empty(), deadline);
        }
        Timed::Waiting
    }

    /// The current task puts as much of `data` into `sb` as fits. `(n, switch)`: `n` bytes
    /// went in, and `switch` says to switch away, because a woken reader outranks the
    /// current task or because, with `n` short of `data.len()`, the buffer is full and the
    /// current task is now blocked until a receive makes room. The caller then switches and
    /// calls again with the rest.
    ///
    /// # Safety
    /// As for `send`.
    #[inline(always)]
    pub unsafe fn stream_send<const C: usize>(&mut self, sb: &StreamBuffer<C>, data: &[u8]) -> (usize, bool) {
        unsafe {
            let n = sb.try_send(data);
            let mut switch = self.wake_reader(sb);
            if n < data.len() {
                *sb.senders.get() += 1;
                self.block(sb.not_full());
                switch = true;
            }
            (n, switch)
        }
    }

    /// `stream_send` with a deadline. `(n, outcome)`, with `n` the bytes that went in on
    /// this call: `Done(switch)` when there is nothing more to wait for (all of `data` is
    /// in, or some of it is and tick `deadline` has come at tick `now`); `TimedOut` if the
    /// deadline has come and nothing fits; otherwise `Waiting`, blocked until a receive or
    /// the deadline, and the caller switches away and calls again with the rest.
    ///
    /// # Safety
    /// As for `send`.
    #[inline(always)]
    pub unsafe fn stream_send_until<const C: usize>(
        &mut self,
        sb: &StreamBuffer<C>,
        data: &[u8],
        deadline: u32,
        now: u32,
    ) -> (usize, Timed<bool>) {
        unsafe {
            let n = sb.try_send(data);
            let switch = self.wake_reader(sb);
            if n == data.len() {
                return (n, Timed::Done(switch));
            }
            if passed(now, deadline) {
                return (n, if n == 0 { Timed::TimedOut } else { Timed::Done(switch) });
            }
            *sb.senders.get() += 1;
            self.block_until(sb.not_full(), deadline);
            (n, Timed::Waiting)
        }
    }

    /// The current task takes up to `buf.len()` bytes from the front of `sb`, however far
    /// below the trigger level it is. `Some((n, switch))`, with `switch` true if making
    /// room woke a sender that outranks the current task. `None` if `sb` is empty: the task
    /// is now blocked until the trigger level is reached, and the caller switches away and
    /// calls again once woken.
    ///
    /// # Safety
    /// As for `receive`.
    #[inline(always)]
    pub unsafe fn stream_receive<const C: usize>(
        &mut self,
        sb: &StreamBuffer<C>,
        buf: &mut [u8],
    ) -> Option<(usize, bool)> {
        unsafe {
            if *sb.len.get() == 0 && !buf.is_empty() {
                *sb.receivers.get() += 1;
                self.block(sb.not_empty());
                return None;
            }
            Some(self.take_bytes(sb, buf))
        }
    }

    /// `stream_receive` with a deadline: `Done((n, switch))`, as `stream_receive` returns
    /// them; `TimedOut` if `sb` is empty and tick `deadline` has come at tick `now`;
    /// otherwise `Waiting`. A reader that times out below the trigger level calls again and
    /// takes what there is.
    ///
    /// # Safety
    /// As for `receive`.
    #[inline(always)]
    pub unsafe fn stream_receive_until<const C: usize>(
        &mut self,
        sb: &StreamBuffer<C>,
        buf: &mut [u8],
        deadline: u32,
        now: u32,
    ) -> Timed<(usize, bool)> {
        unsafe {
            if *sb.len.get() == 0 && !buf.is_empty() {
                if passed(now, deadline) {
                    return Timed::TimedOut;
                }
                *sb.receivers.get() += 1;
                self.block_until(sb.not_empty(), deadline);
                return Timed::Waiting;
            }
            Timed::Done(self.take_bytes(sb, buf))
        }
    }

    /// For interrupt handlers: puts as much of `data` as fits into `sb` without ever
    /// waiting (FreeRTOS's `xStreamBufferSendFromISR`). `(n, wake)`: the rest is dropped.
    /// `wake` is true if a reader was waiting and the trigger level is now reached; it is no
    /// longer counted, and the handler wakes it with `wake_from_isr(sb.not_empty())`, as
    /// after `send_from_isr`.
    ///
    /// # Safety
    /// As for `send_from_isr`.
    #[inline(always)]
    pub unsafe fn stream_send_from_isr<const C: usize>(
        &mut self,
        sb: &StreamBuffer<C>,
        data: &[u8],
    ) -> (usize, bool) {
        unsafe {
            let n = sb.try_send(data);
            if *sb.len.get() < sb.trigger || *sb.receivers.get() == 0 {
                return (n, false);
            }
            *sb.receivers.get() = 0;
            (n, true)
        }
    }

    /// Wakes the waiting reader once the trigger level is reached.
    #[inline(always)]
    unsafe fn wake_reader<const C: usize>(&mut self, sb: &StreamBuffer<C>) -> bool {
        unsafe { *sb.len.get() >= sb.trigger && self.wake_waiters(&sb.receivers) }
    }

    #[inline(always)]
    unsafe fn take_bytes<const C: usize>(&mut self, sb: &StreamBuffer<C>, buf: &mut [u8]) -> (usize, bool) {
        unsafe {
            let n = sb.try_receive(buf);
            (n, n > 0 && self.wake_waiters(&sb.senders))
        }
    }

    /// For interrupt handlers: puts `item` at the back of `q` without ever waiting
    /// (FreeRTOS's `xQueueSendFromISR`). An interrupt is not a task. It can't block, and
    /// `current` is whichever task it happened to interrupt, so unlike `send` this never
    /// marks `current` as anything. `None` if `q` is full: the item is dropped and nothing
    /// changes. `Some(wake)` once it is in, with `wake` true if receivers were waiting.
    /// They are no longer counted, and the handler wakes them with
    /// `wake_from_isr(q.not_empty())`, which says whether to ask for a switch.
    ///
    /// The wake is left to the caller so that it can run out of line: an interrupt handler
    /// saves every register it uses on every run, and the scan over the tasks needs six
    /// more than the rest of the UART's receive handler. Inlined there, they cost 24
    /// cycles on every byte; behind a call, only on the bytes that wake somebody.
    ///
    /// # Safety
    /// Nothing else may touch `q` meanwhile (on the AVR: interrupts off, as in a handler).
    #[inline(always)]
    pub unsafe fn send_from_isr<T: Copy, const C: usize>(&mut self, q: &Queue<T, C>, item: T) -> Option<bool> {
        unsafe {
            if !q.try_send(item) {
                return None;
            }
            if *q.receivers.get() == 0 {
                return Some(false);
            }
            *q.receivers.get() = 0;
            Some(true)
        }
    }

    /// For interrupt handlers: makes every task blocked on `chan` Ready. True if one of
    /// them outranks the task the interrupt landed in (FreeRTOS's
    /// `pxHigherPriorityTaskWoken`), so the handler should ask for a switch. Before the
    /// first switch (`current == N`) never: starting the scheduler picks the best task
    /// anyway.
    #[inline(always)]
    pub fn wake_from_isr(&mut self, chan: *const ()) -> bool {
        self.wake(chan, self.interrupted_prio())
    }

    /// The priority the `_from_isr` calls compare a woken task with: that of the task the
    /// interrupt landed in. The boot context (`current == N`) has none, so nothing outranks
    /// it: starting the scheduler picks the best task anyway.
    #[inline(always)]
    fn interrupted_prio(&self) -> u8 {
        if self.current < N { self.prio[self.current] } else { u8::MAX }
    }

    /// For interrupt handlers: adds one to `s` (FreeRTOS's `xSemaphoreGiveFromISR`). Like
    /// `send_from_isr`, it never marks `current` as anything, and it leaves the wake to the
    /// caller, so that the scan can run out of line. True if tasks were waiting: they are
    /// no longer counted, and the handler wakes them with `wake_from_isr(s.chan())`, which
    /// says whether to ask for a switch.
    ///
    /// # Safety
    /// Nothing else may touch `s` meanwhile (on the AVR: interrupts off, as in a handler).
    #[inline(always)]
    pub unsafe fn give_from_isr(&mut self, s: &Semaphore) -> bool {
        unsafe {
            s.add();
            if *s.waiters.get() == 0 {
                return false;
            }
            *s.waiters.get() = 0;
        }
        true
    }

    /// Sets `bits` in task `t`'s notification bits (FreeRTOS's `xTaskNotify` with
    /// `eSetBits`). If `t` is waiting for any of them, it becomes Ready. That takes no scan
    /// over the tasks: a notification is addressed to one task, which is what makes it
    /// cheaper than a semaphore. True if `t` outranks the current task.
    ///
    /// # Safety
    /// `current` must be a task id; `t` must be one.
    #[inline(always)]
    pub unsafe fn notify(&mut self, t: usize, bits: u32) -> bool {
        unsafe { self.notify_at(t, bits, self.current_prio()) }
    }

    /// `notify` for interrupt handlers (FreeRTOS's `xTaskNotifyFromISR`): true if `t`
    /// outranks the task the interrupt landed in, so the handler should ask for a switch.
    /// Never before the first switch, as with `wake_from_isr`.
    ///
    /// # Safety
    /// `t` must be a task id.
    #[inline(always)]
    pub unsafe fn notify_from_isr(&mut self, t: usize, bits: u32) -> bool {
        unsafe { self.notify_at(t, bits, self.interrupted_prio()) }
    }

    /// # Safety
    /// `t` must be a task id.
    #[inline(always)]
    unsafe fn notify_at(&mut self, t: usize, bits: u32, prio: u8) -> bool {
        unsafe { assert_unchecked(t < N) };
        self.notify_bits[t] |= bits;
        if self.notify_waiting[t] == 0 || self.notify_bits[t] & self.wait_mask[t] == 0 {
            return false;
        }
        self.notify_waiting[t] = 0;
        self.state[t] = State::Ready;
        self.waiting_on[t] = null();
        if self.timed[t] {
            unsafe { self.cancel_timeout(t) };
        }
        self.prio[t] > prio
    }

    /// The current task takes the bits of `mask` that are set in its notification bits and
    /// clears them (`Some`, never 0). Bits outside `mask` stay set for a later wait. With
    /// none of them set, it blocks until a notify sets one (`None`): the caller switches
    /// away and calls again. FreeRTOS's `xTaskNotifyWait` clears on exit too, but it
    /// returns on any notification; waiting for a mask lets two users of one task's bits
    /// (a driver and the application) leave each other's bits alone.
    ///
    /// # Safety
    /// `current` must be a task id. `mask` must not be 0: nothing could end the wait.
    #[inline(always)]
    pub unsafe fn notify_wait(&mut self, mask: u32) -> Option<u32> {
        let me = self.current;
        unsafe { assert_unchecked(me < N) };
        debug_assert!(mask != 0, "a wait for no bits never ends");
        let got = self.notify_bits[me] & mask;
        if got != 0 {
            self.notify_bits[me] &= !got;
            return Some(got);
        }
        self.wait_mask[me] = mask;
        self.notify_waiting[me] = 1;
        unsafe { self.block(self.notify_chan(me)) };
        None
    }

    /// `notify_wait` with a deadline: `Done(bits)`, `TimedOut` if none of `mask` is set
    /// and tick `deadline` has come at tick `now`, or `Waiting` until a notify or the
    /// deadline, whichever is first.
    ///
    /// # Safety
    /// As for `notify_wait`.
    #[inline(always)]
    pub unsafe fn notify_wait_until(&mut self, mask: u32, deadline: u32, now: u32) -> Timed<u32> {
        let me = self.current;
        unsafe { assert_unchecked(me < N) };
        debug_assert!(mask != 0, "a wait for no bits never ends");
        let got = self.notify_bits[me] & mask;
        if got != 0 {
            self.notify_bits[me] &= !got;
            return Timed::Done(got);
        }
        if passed(now, deadline) {
            return Timed::TimedOut;
        }
        self.wait_mask[me] = mask;
        self.notify_waiting[me] = 1;
        unsafe { self.block_until(self.notify_chan(me), deadline) };
        Timed::Waiting
    }

    /// Task `t`'s wait channel for its notifications: the address of its `notify_waiting`.
    pub fn notify_chan(&self, t: usize) -> *const () {
        &self.notify_waiting[t] as *const u8 as *const ()
    }

    /// Sets `bits` in `g` (FreeRTOS's `xEventGroupSetBits`) and wakes every waiter whose
    /// condition now holds. True if one of them outranks the current task. With nobody
    /// waiting that is all; otherwise `settle` scans the tasks.
    ///
    /// # Safety
    /// `current` must be a task id, and nothing else may touch `g` meanwhile.
    #[inline(always)]
    pub unsafe fn set_bits(&mut self, g: &EventGroup, bits: u32) -> bool {
        unsafe {
            *g.bits.get() |= bits;
            if *g.waiters.get() == 0 {
                return false;
            }
            self.settle(g, self.current_prio())
        }
    }

    /// For interrupt handlers: `set_bits`, waking every waiter whose condition now holds
    /// right here. True if one of them outranks the task the interrupt landed in, so the
    /// handler should ask for a switch (never from the boot context, as with
    /// `wake_from_isr`). Like the other `_from_isr` calls it never marks `current`.
    ///
    /// FreeRTOS's `xEventGroupSetBitsFromISR` doesn't do this in the handler: it queues the
    /// set for its timer task, because walking the waiters takes a time that grows with
    /// their number. FreeRTOS walks them with interrupts on (the scheduler suspended), so
    /// handing the walk to a task keeps interrupt latency bounded. Here every kernel call
    /// runs with interrupts off, so the walk blocks interrupts wherever it runs, and the
    /// scan is bounded by `N` anyway; the README ("From an interrupt") has the measured
    /// comparison.
    ///
    /// # Safety
    /// Nothing else may touch `g` meanwhile (on the AVR: interrupts off, as in a handler).
    #[inline(always)]
    pub unsafe fn set_bits_from_isr(&mut self, g: &EventGroup, bits: u32) -> bool {
        unsafe {
            *g.bits.get() |= bits;
            if *g.waiters.get() == 0 {
                return false;
            }
            self.settle(g, self.interrupted_prio())
        }
    }

    /// Wakes each task waiting on `g` whose condition holds for `g`'s bits, giving it
    /// those bits (`wait_got`), and only then clears the bits of the woken waiters that
    /// asked for `event::CLEAR`. So two such waiters for the same bit both get it, as in
    /// FreeRTOS: each task's condition is judged against the bits as they were set. True
    /// if a woken task's priority is above `me`: the setter's, or the interrupted task's.
    ///
    /// # Safety
    /// Nothing else may touch `g` meanwhile.
    unsafe fn settle(&mut self, g: &EventGroup, me: u8) -> bool {
        let chan = g.chan();
        let bits = unsafe { *g.bits.get() };
        let mut clear = 0;
        let mut outranked = false;
        for t in 0..N {
            if self.state[t] != State::Blocked || self.waiting_on[t] != chan {
                continue;
            }
            let (mask, flags) = (self.wait_mask[t], self.wait_flags[t]);
            if !event::met(bits, mask, flags) {
                continue;
            }
            if flags & event::CLEAR != 0 {
                clear |= mask;
            }
            self.wait_got[t] = bits;
            self.wait_flags[t] = flags | event::GOT;
            self.state[t] = State::Ready;
            self.waiting_on[t] = null();
            unsafe { *g.waiters.get() -= 1 };
            if self.timed[t] {
                unsafe { self.cancel_timeout(t) };
            }
            outranked |= self.prio[t] > me;
        }
        unsafe { *g.bits.get() = bits & !clear };
        outranked
    }

    /// The current task waits until `g`'s bits meet its condition: any bit of `mask`, or
    /// all of them with `event::ALL` (FreeRTOS's `xEventGroupWaitBits`). `Some(bits)`
    /// with the group's bits when it held (before clearing); with `event::CLEAR` the
    /// bits of `mask` are cleared then. Otherwise it blocks on `g` and counts itself as a
    /// waiter (`None`): the caller switches away and calls again with the same arguments,
    /// and gets what `set_bits` saved for it.
    ///
    /// # Safety
    /// `current` must be a task id, and nothing else may touch `g` meanwhile. `mask`
    /// must not be 0.
    #[inline(always)]
    pub unsafe fn wait_bits(&mut self, g: &EventGroup, mask: u32, flags: u8) -> Option<u32> {
        let me = self.current;
        unsafe { assert_unchecked(me < N) };
        if let Some(bits) = unsafe { self.bits_now(g, mask, flags) } {
            return Some(bits);
        }
        self.wait_mask[me] = mask;
        self.wait_flags[me] = flags;
        unsafe {
            *g.waiters.get() += 1;
            self.block(g.chan());
        }
        None
    }

    /// `wait_bits` with a deadline: `Done(bits)`, `TimedOut` once tick `deadline` has come
    /// at tick `now` without the condition holding, or `Waiting`.
    ///
    /// # Safety
    /// As for `wait_bits`.
    #[inline(always)]
    pub unsafe fn wait_bits_until(&mut self, g: &EventGroup, mask: u32, flags: u8, deadline: u32, now: u32) -> Timed<u32> {
        let me = self.current;
        unsafe { assert_unchecked(me < N) };
        if let Some(bits) = unsafe { self.bits_now(g, mask, flags) } {
            return Timed::Done(bits);
        }
        if passed(now, deadline) {
            return Timed::TimedOut;
        }
        self.wait_mask[me] = mask;
        self.wait_flags[me] = flags;
        unsafe {
            *g.waiters.get() += 1;
            self.block_until(g.chan(), deadline);
        }
        Timed::Waiting
    }

    /// For `wait_bits`: what `set_bits` saved for the current task, or `g`'s bits if they
    /// meet its condition now (clearing `mask` with `event::CLEAR`), or None.
    ///
    /// # Safety
    /// `current` must be a task id.
    #[inline(always)]
    unsafe fn bits_now(&mut self, g: &EventGroup, mask: u32, flags: u8) -> Option<u32> {
        let me = self.current;
        unsafe { assert_unchecked(me < N) };
        debug_assert!(mask != 0, "a wait for no bits never ends");
        if self.wait_flags[me] & event::GOT != 0 {
            self.wait_flags[me] = 0;
            return Some(self.wait_got[me]);
        }
        let bits = unsafe { *g.bits.get() };
        if !event::met(bits, mask, flags) {
            return None;
        }
        if flags & event::CLEAR != 0 {
            unsafe { *g.bits.get() = bits & !mask };
        }
        Some(bits)
    }

    /// Wakes the tasks counted in `waiters`, which are blocked on the counter's own
    /// address, and sets the count back to 0, as `give` does. With nobody counted it
    /// skips the scan over the tasks. True if a woken task outranks the current one.
    ///
    /// # Safety
    /// `current` must be a task id, and nothing else may touch the count meanwhile.
    #[inline(always)]
    unsafe fn wake_waiters(&mut self, waiters: &UnsafeCell<u8>) -> bool {
        unsafe {
            if *waiters.get() == 0 {
                return false;
            }
            *waiters.get() = 0;
            self.wake(waiters.get() as *const (), self.current_prio())
        }
    }
}

impl<const N: usize> Default for Sched<N> {
    fn default() -> Self {
        Self::new()
    }
}

/// Flags for [`Sched::wait_bits`].
pub mod event {
    /// Wait for all the bits of the mask, not just one of them.
    pub const ALL: u8 = 1;
    /// Clear the bits of the mask once the wait is over (FreeRTOS's `xClearOnExit`).
    pub const CLEAR: u8 = 2;
    /// Kernel-internal: `set_bits` has woken the task and saved its result.
    pub(crate) const GOT: u8 = 4;

    /// Whether `bits` meet a wait for `mask` with `flags`.
    #[inline(always)]
    pub(crate) fn met(bits: u32, mask: u32, flags: u8) -> bool {
        if flags & ALL != 0 { bits & mask == mask } else { bits & mask != 0 }
    }
}

/// An event group: 32 bits that tasks set, clear and wait for, and its waiter count
/// (FreeRTOS's event groups, which keep 24 bits for the application). Where a semaphore
/// counts, these are flags: setting one twice is setting it once, and a set can wake
/// several tasks waiting for different things. [`Sched::set_bits`] and
/// [`Sched::wait_bits`] do the waking and waiting.
pub struct EventGroup {
    bits: UnsafeCell<u32>,
    waiters: UnsafeCell<u8>,
}

// SAFETY: both fields are only touched with interrupts off (the `unsafe` methods say so).
unsafe impl Sync for EventGroup {}

impl EventGroup {
    pub const fn new() -> Self {
        EventGroup { bits: UnsafeCell::new(0), waiters: UnsafeCell::new(0) }
    }

    /// Its wait channel: the address of its waiter count (see `Sched::block_until`).
    pub fn chan(&self) -> *const () {
        self.waiters.get() as *const ()
    }

    /// Clears `bits` and returns the bits as they were (FreeRTOS's
    /// `xEventGroupClearBits`). Clearing wakes nobody, so it needs no `Sched`.
    ///
    /// # Safety
    /// Nothing else may touch the bits meanwhile (on the AVR: interrupts off).
    #[inline(always)]
    pub unsafe fn clear(&self, bits: u32) -> u32 {
        unsafe {
            let was = *self.bits.get();
            *self.bits.get() = was & !bits;
            was
        }
    }

    /// # Safety
    /// As for `clear`.
    pub unsafe fn bits(&self) -> u32 {
        unsafe { *self.bits.get() }
    }

    /// # Safety
    /// As for `clear`.
    pub unsafe fn waiters(&self) -> u8 {
        unsafe { *self.waiters.get() }
    }
}

impl Default for EventGroup {
    fn default() -> Self {
        Self::new()
    }
}

/// A counting semaphore's count and waiter count. [`Sched::take`] and [`Sched::give`]
/// do the rest; the firmware's `sched::Semaphore` wraps them with the switching.
pub struct Semaphore {
    count: UnsafeCell<u8>,
    /// How many tasks are blocked on it. With none, `give` skips its scan over the tasks.
    waiters: UnsafeCell<u8>,
}

// SAFETY: both fields are only touched with interrupts off (the `unsafe` methods say so).
unsafe impl Sync for Semaphore {}

impl Semaphore {
    pub const fn new(count: u8) -> Self {
        Semaphore { count: UnsafeCell::new(count), waiters: UnsafeCell::new(0) }
    }

    /// Its wait channel: the address of its waiter count (see `Sched::block_until`).
    pub fn chan(&self) -> *const () {
        self.waiters.get() as *const ()
    }

    /// Takes one if the count isn't 0.
    ///
    /// # Safety
    /// Nothing else may touch the count meanwhile (on the AVR: interrupts off).
    #[inline(always)]
    pub unsafe fn try_take(&self) -> bool {
        unsafe {
            if *self.count.get() == 0 {
                return false;
            }
            *self.count.get() -= 1;
        }
        true
    }

    /// Adds one, stopping at 255.
    ///
    /// # Safety
    /// Nothing else may touch the count meanwhile (on the AVR: interrupts off).
    #[inline(always)]
    pub unsafe fn add(&self) {
        unsafe { *self.count.get() = (*self.count.get()).saturating_add(1) };
    }

    /// The count now (for tests and `top`).
    ///
    /// # Safety
    /// Nothing else may touch the count meanwhile.
    pub unsafe fn count(&self) -> u8 {
        unsafe { *self.count.get() }
    }

    /// How many tasks wait for it (for tests).
    ///
    /// # Safety
    /// Nothing else may touch the semaphore meanwhile.
    pub unsafe fn waiters(&self) -> u8 {
        unsafe { *self.waiters.get() }
    }
}

/// A lock's owner and waiter count. [`Sched::lock`] and [`Sched::unlock`] do the rest:
/// priority inheritance along chains of locks, and handing the lock straight to the
/// highest-priority waiter. The firmware's `sched::Mutex` wraps it with the blocking.
pub struct Mutex {
    /// The owning task's id, or NONE.
    owner: UnsafeCell<usize>,
    /// How many tasks are blocked on it. With none, `unlock` has nothing to hand over
    /// and no priority to give back, and skips its scan over the tasks.
    waiters: UnsafeCell<u8>,
}

// SAFETY: both fields are only touched with interrupts off (the `unsafe` methods say so).
unsafe impl Sync for Mutex {}

impl Mutex {
    pub const fn new() -> Self {
        Mutex { owner: UnsafeCell::new(NONE), waiters: UnsafeCell::new(0) }
    }

    /// Its wait channel: the address of its waiter count (see `Sched::block_until`).
    pub fn chan(&self) -> *const () {
        self.waiters.get() as *const ()
    }

    /// The owner's task id, or `NONE`.
    ///
    /// # Safety
    /// Nothing else may touch the mutex meanwhile.
    pub unsafe fn owner(&self) -> usize {
        unsafe { *self.owner.get() }
    }

    /// How many tasks wait for it.
    ///
    /// # Safety
    /// Nothing else may touch the mutex meanwhile.
    pub unsafe fn waiters(&self) -> u8 {
        unsafe { *self.waiters.get() }
    }
}

impl Default for Mutex {
    fn default() -> Self {
        Self::new()
    }
}

/// A [`Mutex`] its owner may lock again (FreeRTOS's recursive mutex), so a function that
/// takes a lock can be called by one that already holds it. It is released when it has
/// been unlocked as often as it was locked. Priority inheritance and handover are the
/// mutex's own ([`Sched::lock_recursive`], [`Sched::unlock_recursive`]).
pub struct RecursiveMutex {
    mutex: Mutex,
    /// The owner's locks beyond the first: 0 while the mutex is free or locked once. So a
    /// handover (only from 0) and a timeout have nothing to do here.
    again: UnsafeCell<u8>,
}

// SAFETY: as for `Mutex`.
unsafe impl Sync for RecursiveMutex {}

impl RecursiveMutex {
    pub const fn new() -> Self {
        RecursiveMutex { mutex: Mutex::new(), again: UnsafeCell::new(0) }
    }

    /// The lock underneath: for its owner, waiter count and wait channel. Locking or
    /// unlocking it directly would bypass the count.
    pub fn mutex(&self) -> &Mutex {
        &self.mutex
    }

    /// How many unlocks release it: 0 if free.
    ///
    /// # Safety
    /// Nothing else may touch the mutex meanwhile.
    pub unsafe fn depth(&self) -> u16 {
        unsafe { if self.mutex.owner() == NONE { 0 } else { 1 + *self.again.get() as u16 } }
    }

    /// The owner locks it once more.
    ///
    /// # Safety
    /// Only the owner may call it, and nothing else may touch the mutex meanwhile.
    unsafe fn count_another(&self) {
        unsafe {
            let again = self.again.get();
            assert!(*again < u8::MAX, "a recursive mutex locked too many times");
            *again += 1;
        }
    }
}

impl Default for RecursiveMutex {
    fn default() -> Self {
        Self::new()
    }
}

/// A first-in, first-out queue of up to `C` items, copied in and copied out (FreeRTOS's
/// queues work the same way). A semaphore says that something happened; a queue also
/// says what. [`Sched::send`] and [`Sched::receive`] do the blocking: a sender waits
/// while it is full, a receiver while it is empty. The firmware's `sched::Queue` wraps
/// them with the switching.
pub struct Queue<T, const C: usize> {
    items: UnsafeCell<[MaybeUninit<T>; C]>,
    /// Where the oldest item is, where the next one goes, and how many there are. Both
    /// indices wrap by hand: `%` would be a call on the AVR (see `pick`).
    head: UnsafeCell<u8>,
    tail: UnsafeCell<u8>,
    len: UnsafeCell<u8>,
    /// How many tasks are blocked in `receive` (it was empty) and in `send` (it was
    /// full). With none, the other side skips its scan over the tasks. Their addresses
    /// are the two wait channels, so the two kinds of waiter are woken separately.
    receivers: UnsafeCell<u8>,
    senders: UnsafeCell<u8>,
}

// SAFETY: every field is only touched with interrupts off (the `unsafe` methods say so),
// and items move between tasks, hence `T: Send`.
unsafe impl<T: Send, const C: usize> Sync for Queue<T, C> {}

impl<T: Copy, const C: usize> Queue<T, C> {
    pub const fn new() -> Self {
        const { assert!(C >= 1 && C <= u8::MAX as usize, "a queue holds 1 to 255 items") };
        Queue {
            items: UnsafeCell::new([const { MaybeUninit::uninit() }; C]),
            head: UnsafeCell::new(0),
            tail: UnsafeCell::new(0),
            len: UnsafeCell::new(0),
            receivers: UnsafeCell::new(0),
            senders: UnsafeCell::new(0),
        }
    }

    /// The wait channel of tasks waiting for an item.
    pub fn not_empty(&self) -> *const () {
        self.receivers.get() as *const ()
    }

    /// The wait channel of tasks waiting for room.
    pub fn not_full(&self) -> *const () {
        self.senders.get() as *const ()
    }

    /// Puts `item` at the back, unless the queue is full (false).
    ///
    /// # Safety
    /// Nothing else may touch the queue meanwhile (on the AVR: interrupts off).
    #[inline(always)]
    pub unsafe fn try_send(&self, item: T) -> bool {
        unsafe {
            if *self.len.get() as usize == C {
                return false;
            }
            let tail = *self.tail.get() as usize;
            assert_unchecked(tail < C);
            (*self.items.get())[tail].write(item);
            *self.tail.get() = if tail + 1 == C { 0 } else { tail as u8 + 1 };
            *self.len.get() += 1;
        }
        true
    }

    /// Takes the item at the front, if there is one.
    ///
    /// # Safety
    /// Nothing else may touch the queue meanwhile (on the AVR: interrupts off).
    #[inline(always)]
    pub unsafe fn try_receive(&self) -> Option<T> {
        unsafe {
            if *self.len.get() == 0 {
                return None;
            }
            let head = *self.head.get() as usize;
            assert_unchecked(head < C);
            // Written by `try_send`: `len` counts the slots from `head` that hold items.
            let item = (*self.items.get())[head].assume_init();
            *self.head.get() = if head + 1 == C { 0 } else { head as u8 + 1 };
            *self.len.get() -= 1;
            Some(item)
        }
    }

    /// How many items it holds (for tests).
    ///
    /// # Safety
    /// Nothing else may touch the queue meanwhile.
    pub unsafe fn len(&self) -> u8 {
        unsafe { *self.len.get() }
    }

    /// How many tasks wait for an item and for room (for tests, and for the UART's
    /// receive interrupt, which stamps the time when it is about to wake a reader).
    ///
    /// # Safety
    /// Nothing else may touch the queue meanwhile.
    #[inline(always)]
    pub unsafe fn waiters(&self) -> (u8, u8) {
        unsafe { (*self.receivers.get(), *self.senders.get()) }
    }
}

impl<T: Copy, const C: usize> Default for Queue<T, C> {
    fn default() -> Self {
        Self::new()
    }
}

/// A first-in, first-out buffer of up to `C` bytes, written and read in pieces of any size
/// (FreeRTOS's stream buffers): a `Queue` of bytes would copy one at a time and wake its
/// reader for each. A reader that finds it empty sleeps until it holds the trigger level;
/// a writer that finds it full sleeps until there is room. [`Sched::stream_send`] and
/// [`Sched::stream_receive`] do the blocking.
///
/// One writer and one reader, as in FreeRTOS: with more, their pieces interleave.
pub struct StreamBuffer<const C: usize> {
    bytes: UnsafeCell<[u8; C]>,
    head: UnsafeCell<u8>,
    tail: UnsafeCell<u8>,
    len: UnsafeCell<u8>,
    trigger: u8,
    /// How many tasks are blocked waiting for bytes and for room, and, as in `Queue`, the
    /// two wait channels.
    receivers: UnsafeCell<u8>,
    senders: UnsafeCell<u8>,
}

// SAFETY: every field is only touched with interrupts off (the `unsafe` methods say so).
unsafe impl<const C: usize> Sync for StreamBuffer<C> {}

impl<const C: usize> StreamBuffer<C> {
    /// `trigger` is how many bytes it takes to wake a sleeping reader, 1 to `C`.
    pub const fn new(trigger: usize) -> Self {
        const { assert!(C >= 1 && C <= u8::MAX as usize, "a stream buffer holds 1 to 255 bytes") };
        assert!(trigger >= 1 && trigger <= C, "a trigger level is 1 byte to the buffer's size");
        StreamBuffer {
            bytes: UnsafeCell::new([0; C]),
            head: UnsafeCell::new(0),
            tail: UnsafeCell::new(0),
            len: UnsafeCell::new(0),
            trigger: trigger as u8,
            receivers: UnsafeCell::new(0),
            senders: UnsafeCell::new(0),
        }
    }

    /// The wait channel of tasks waiting for bytes.
    pub fn not_empty(&self) -> *const () {
        self.receivers.get() as *const ()
    }

    /// The wait channel of tasks waiting for room.
    pub fn not_full(&self) -> *const () {
        self.senders.get() as *const ()
    }

    /// Copies as much of `data` to the back as fits, and returns how much.
    ///
    /// # Safety
    /// Nothing else may touch the buffer meanwhile (on the AVR: interrupts off).
    #[inline(always)]
    pub unsafe fn try_send(&self, data: &[u8]) -> usize {
        unsafe {
            let len = *self.len.get() as usize;
            let n = data.len().min(C - len);
            let mut tail = *self.tail.get() as usize;
            for &byte in &data[..n] {
                assert_unchecked(tail < C);
                (*self.bytes.get())[tail] = byte;
                tail = if tail + 1 == C { 0 } else { tail + 1 };
            }
            *self.tail.get() = tail as u8;
            *self.len.get() = (len + n) as u8;
            n
        }
    }

    /// Moves up to `buf.len()` bytes from the front into `buf`, and returns how many.
    ///
    /// # Safety
    /// As for `try_send`.
    #[inline(always)]
    pub unsafe fn try_receive(&self, buf: &mut [u8]) -> usize {
        unsafe {
            let len = *self.len.get() as usize;
            let n = buf.len().min(len);
            let mut head = *self.head.get() as usize;
            for byte in &mut buf[..n] {
                assert_unchecked(head < C);
                *byte = (*self.bytes.get())[head];
                head = if head + 1 == C { 0 } else { head + 1 };
            }
            *self.head.get() = head as u8;
            *self.len.get() = (len - n) as u8;
            n
        }
    }

    /// How many bytes it holds (for tests).
    ///
    /// # Safety
    /// Nothing else may touch the buffer meanwhile.
    pub unsafe fn len(&self) -> u8 {
        unsafe { *self.len.get() }
    }

    /// How many tasks wait for bytes and for room (for tests).
    ///
    /// # Safety
    /// Nothing else may touch the buffer meanwhile.
    pub unsafe fn waiters(&self) -> (u8, u8) {
        unsafe { (*self.receivers.get(), *self.senders.get()) }
    }
}

#[cfg(test)]
mod tests;
