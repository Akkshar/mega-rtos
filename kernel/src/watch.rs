//! The task watchdog's bookkeeping: which tasks asked to be watched, and by which tick each
//! must check in again. FreeRTOS has no task watchdog; ESP-IDF's (`esp_task_wdt_add`,
//! `esp_task_wdt_reset`, `esp_task_wdt_delete`) is the nearest counterpart. The hardware
//! watchdog only knows whether *something* still runs; this table says *which* task stopped:
//! one stuck on a lock nobody gives back, waiting for an event that never comes, or starved by
//! a busier task of higher priority. The firmware's `watchdog` module asks `overdue` every
//! 100 ms or so and keeps the hardware watchdog quiet only while the answer is `None`.

pub struct Watch<const N: usize> {
    /// Ticks a watched task may go between check-ins.
    period: [u32; N],
    /// The tick by which it must check in again: its last check-in plus `period`.
    deadline: [u32; N],
    on: [bool; N],
}

impl<const N: usize> Watch<N> {
    pub const fn new() -> Self {
        Watch { period: [0; N], deadline: [0; N], on: [false; N] }
    }

    /// Starts watching task `t` at tick `now`: from now on it must check in at least every
    /// `period` ticks. Watching it again starts the count afresh with the new period.
    pub fn watch(&mut self, t: usize, period: u32, now: u32) {
        debug_assert!(period > 0 && period < 1 << 30, "a period of 1 to 2^30 - 1 ticks");
        self.period[t] = period;
        self.deadline[t] = now.wrapping_add(period);
        self.on[t] = true;
    }

    /// Task `t` checks in at tick `now`: its next deadline is a period from now. Does nothing
    /// for a task that isn't watched.
    pub fn check_in(&mut self, t: usize, now: u32) {
        if self.on[t] {
            self.deadline[t] = now.wrapping_add(self.period[t]);
        }
    }

    /// Stops watching task `t`, as before it blocks on purpose for longer than its period.
    pub fn unwatch(&mut self, t: usize) {
        self.on[t] = false;
    }

    pub fn watched(&self, t: usize) -> bool {
        self.on[t]
    }

    /// At tick `now`: the watched task whose deadline passed longest ago, with that deadline,
    /// or `None` if every watched task is on time. A deadline is missed once `now` is past it,
    /// so a task that checks in on the very tick of its deadline is on time. Deadlines are
    /// compared by their signed difference, as everywhere in this crate, so this keeps
    /// working across the u32 wrap (periods are below 2^30 ticks, about 12 days).
    pub fn overdue(&self, now: u32) -> Option<(usize, u32)> {
        let mut worst: Option<(usize, u32)> = None;
        for t in 0..N {
            let d = self.deadline[t];
            if !self.on[t] || now.wrapping_sub(d) as i32 <= 0 {
                continue;
            }
            match worst {
                Some((_, w)) if d.wrapping_sub(w) as i32 >= 0 => {}
                _ => worst = Some((t, d)),
            }
        }
        worst
    }
}

impl<const N: usize> Default for Watch<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_that_checks_in_in_time_is_never_overdue() {
        let mut w = Watch::<4>::new();
        w.watch(1, 100, 0);
        for now in (0..1_000).step_by(100) {
            assert_eq!(w.overdue(now), None, "at {now}");
            w.check_in(1, now);
        }
    }

    #[test]
    fn a_task_is_overdue_from_the_tick_after_its_deadline() {
        let mut w = Watch::<4>::new();
        w.watch(2, 100, 50);
        assert_eq!(w.overdue(150), None);
        assert_eq!(w.overdue(151), Some((2, 150)));
        w.check_in(2, 151); // late, but a check-in all the same
        assert_eq!(w.overdue(251), None);
        assert_eq!(w.overdue(252), Some((2, 251)));
    }

    #[test]
    fn unwatched_tasks_are_never_overdue() {
        let mut w = Watch::<4>::new();
        assert_eq!(w.overdue(1_000_000), None);
        w.check_in(3, 0); // checking in doesn't start a watch
        assert!(!w.watched(3));
        assert_eq!(w.overdue(1_000_000), None);
        w.watch(3, 10, 0);
        w.unwatch(3);
        assert_eq!(w.overdue(1_000), None);
    }

    #[test]
    fn the_task_that_missed_its_deadline_first_comes_first() {
        let mut w = Watch::<4>::new();
        w.watch(0, 300, 0);
        w.watch(1, 100, 0);
        w.watch(3, 200, 0);
        assert_eq!(w.overdue(150), Some((1, 100)));
        assert_eq!(w.overdue(400), Some((1, 100)));
        w.check_in(1, 400);
        assert_eq!(w.overdue(400), Some((3, 200)));
        // Equal deadlines: the lower id.
        let mut w = Watch::<4>::new();
        w.watch(2, 10, 0);
        w.watch(1, 10, 0);
        assert_eq!(w.overdue(11), Some((1, 10)));
    }

    #[test]
    fn watching_again_starts_the_count_afresh() {
        let mut w = Watch::<4>::new();
        w.watch(1, 100, 0);
        w.watch(1, 500, 90);
        assert_eq!(w.overdue(200), None);
        assert_eq!(w.overdue(591), Some((1, 590)));
    }

    #[test]
    fn deadlines_work_across_the_u32_wrap() {
        let mut w = Watch::<4>::new();
        let start = u32::MAX - 49;
        w.watch(0, 100, start);
        assert_eq!(w.overdue(start.wrapping_add(100)), None);
        assert_eq!(w.overdue(start.wrapping_add(101)), Some((0, start.wrapping_add(100))));
        w.watch(1, 30, start); // deadline before the wrap, task 0's after it
        assert_eq!(w.overdue(start.wrapping_add(101)), Some((1, start.wrapping_add(30))));
    }
}
