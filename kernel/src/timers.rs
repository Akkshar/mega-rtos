//! Software timers' bookkeeping: which of `M` timers are running, when each expires and
//! whether it repeats. The firmware's `timers` module runs the callbacks in a task of
//! their own (FreeRTOS's timer daemon) and asks this table what is due and how long it
//! may sleep.
//!
//! An auto-reload timer's next expiry is its last one plus the period, not the time the
//! daemon got round to it, so a late daemon delays a callback but never shifts the ones
//! after it. If the daemon falls more than a period behind, `pop_due` hands the timer
//! back once for each period missed, as FreeRTOS (10.5 on) calls the callback for each.

use crate::passed;

pub struct Timers<const M: usize> {
    /// Ticks between expiries; 0 for a one-shot timer.
    period: [u32; M],
    /// The tick of the next expiry, while `active`.
    expiry: [u32; M],
    active: [bool; M],
    /// `earliest`'s last answer (`soonest == M`: no timer runs), kept while `fresh`. The
    /// daemon scans after each callback to learn how long it may sleep; when it wakes
    /// at that time and nothing has started or stopped a timer meanwhile, the table
    /// holds what that scan saw, so `pop_due` uses its answer instead of scanning again.
    /// Every change to the table clears `fresh`, which is why the fields are private.
    soonest: u8,
    soonest_at: u32,
    fresh: bool,
}

impl<const M: usize> Timers<M> {
    pub const fn new() -> Self {
        Timers {
            period: [0; M],
            expiry: [0; M],
            active: [false; M],
            soonest: M as u8,
            soonest_at: 0,
            fresh: false,
        }
    }

    /// Whether timer `id` runs.
    pub fn active(&self, id: usize) -> bool {
        self.active[id]
    }

    /// Starts timer `id`, or restarts it if it runs: it expires at tick `at`, then every
    /// `period` ticks, or only once if `period` is 0. `at` is absolute, so a caller can
    /// line a timer up with other deadlines (`now + period` gives FreeRTOS's behaviour).
    pub fn start(&mut self, id: usize, at: u32, period: u32) {
        self.expiry[id] = at;
        self.period[id] = period;
        self.active[id] = true;
        self.fresh = false;
    }

    /// Stops timer `id`; nothing happens if it isn't running.
    pub fn stop(&mut self, id: usize) {
        self.active[id] = false;
        self.fresh = false;
    }

    /// The tick of the earliest expiry among the running timers, if any runs.
    pub fn next(&self) -> Option<u32> {
        let (id, at) = self.earliest();
        (usize::from(id) < M).then_some(at)
    }

    /// What the daemon does next at tick `now`. If a timer is due, the one that expired
    /// first (the lower id on a tie) moves on by its period, or stops if it is a
    /// one-shot, and comes back as `Due::Run` for the caller to run its callback and ask
    /// again. Otherwise the answer is how long the daemon may sleep: the same scan
    /// found the earliest expiry, so the daemon needn't ask `next` (one scan fewer on
    /// every wake). And when the daemon comes back at that tick with the table unchanged,
    /// this call doesn't scan at all (`fresh`): one scan per callback instead of two.
    pub fn pop_due(&mut self, now: u32) -> Due {
        if !self.fresh {
            (self.soonest, self.soonest_at) = self.earliest();
            self.fresh = true;
        }
        let (id, at) = (usize::from(self.soonest), self.soonest_at);
        if id >= M {
            return Due::Idle;
        }
        if !passed(now, at) {
            return Due::At(at);
        }
        // This timer moves on or stops, so the next call has to scan.
        self.fresh = false;
        if self.period[id] == 0 {
            self.active[id] = false;
        } else {
            self.expiry[id] = at.wrapping_add(self.period[id]);
        }
        Due::Run(id)
    }

    /// The running timer with the earliest expiry, and that expiry. Expiries are
    /// compared by their signed difference, like the sleeper list's deadlines, so this
    /// keeps working across the u32 wrap as long as they lie within ~24 days of each
    /// other. The best expiry so far stays in registers: reloading it from the table on
    /// every step made a scan cost about 140 cycles on the Mega. `(M, 0)` when no timer
    /// runs, rather than an `Option`: `pop_due` stores the answer as it is, and turning
    /// `None` into that pair took three compare-and-selects (about 2 us). Ids are bytes,
    /// as in `Sched::pick`, so `best == M` is one compare instead of two.
    fn earliest(&self) -> (u8, u32) {
        const { assert!(M < u8::MAX as usize, "timer ids must fit in a byte") };
        let m = M as u8;
        let (mut best, mut best_at) = (m, 0);
        for id in 0..m {
            let i = id as usize;
            let at = self.expiry[i];
            if self.active[i] && (best == m || (at.wrapping_sub(best_at) as i32) < 0) {
                (best, best_at) = (id, at);
            }
        }
        (best, best_at)
    }
}

/// `Timers::pop_due`'s answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Due {
    /// This timer expired: run its callback, then call `pop_due` again.
    Run(usize),
    /// Nothing is due before this tick.
    At(u32),
    /// No timer runs.
    Idle,
}

impl<const M: usize> Default for Timers<M> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fired(t: &mut Timers<4>, now: u32) -> Vec<usize> {
        // At most 64, so a broken table that is always due fails instead of hanging.
        core::iter::from_fn(|| match t.pop_due(now) {
            Due::Run(id) => Some(id),
            _ => None,
        })
        .take(64)
        .collect()
    }

    #[test]
    fn a_one_shot_fires_once_at_its_expiry() {
        let mut t = Timers::<4>::new();
        t.start(1, 100, 0);
        assert_eq!(t.next(), Some(100));
        assert_eq!(fired(&mut t, 99), vec![]);
        assert_eq!(fired(&mut t, 100), vec![1]);
        assert_eq!((t.active[1], t.next()), (false, None));
        assert_eq!(fired(&mut t, 1000), vec![]);
    }

    #[test]
    fn when_nothing_is_due_pop_due_says_until_when() {
        let mut t = Timers::<4>::new();
        assert_eq!(t.pop_due(0), Due::Idle);
        t.start(2, 30, 0);
        t.start(1, 20, 10);
        assert_eq!(t.pop_due(19), Due::At(20));
        assert_eq!(t.pop_due(25), Due::Run(1));
        assert_eq!(t.pop_due(25), Due::At(30), "timer 1 moved on to 30, timer 2 is at 30");
        assert_eq!(t.pop_due(30), Due::Run(1));
        assert_eq!(t.pop_due(30), Due::Run(2));
        assert_eq!(t.pop_due(30), Due::At(40));
        t.stop(1);
        assert_eq!(t.pop_due(1000), Due::Idle);
    }

    #[test]
    fn an_auto_reload_timer_keeps_its_phase_when_the_daemon_is_late() {
        let mut t = Timers::<4>::new();
        t.start(0, 250, 250);
        assert_eq!(fired(&mut t, 260), vec![0]);
        assert_eq!(t.next(), Some(500), "from its last expiry, not from 260");
        assert_eq!(fired(&mut t, 500), vec![0]);
        assert_eq!(t.next(), Some(750));
    }

    #[test]
    fn a_daemon_that_missed_periods_gets_the_timer_once_per_period() {
        let mut t = Timers::<4>::new();
        t.start(2, 10, 10);
        assert_eq!(fired(&mut t, 35), vec![2, 2, 2], "10, 20 and 30");
        assert_eq!(t.next(), Some(40));
    }

    #[test]
    fn due_timers_come_earliest_first_and_ties_by_lower_id() {
        let mut t = Timers::<4>::new();
        t.start(3, 20, 0);
        t.start(1, 30, 0);
        t.start(2, 20, 0);
        t.start(0, 40, 0);
        assert_eq!(t.next(), Some(20));
        assert_eq!(fired(&mut t, 30), vec![2, 3, 1]);
        assert_eq!(t.next(), Some(40));
    }

    /// The daemon scans at 0, learns that timer 0 is due at 10 and sleeps; each change
    /// to the table before it comes back must be seen instead of that scan's answer.
    #[test]
    fn a_change_after_a_scan_is_seen() {
        let mut t = Timers::<4>::new();
        t.start(0, 10, 0);
        assert_eq!(t.pop_due(0), Due::At(10));
        t.stop(0);
        assert_eq!(t.pop_due(10), Due::Idle);

        t.start(0, 10, 0);
        assert_eq!(t.pop_due(0), Due::At(10));
        t.start(0, 20, 0); // restarted, later
        assert_eq!(t.pop_due(10), Due::At(20));

        t.start(1, 5, 0); // another, earlier
        assert_eq!(t.pop_due(5), Due::Run(1));
        assert_eq!(t.pop_due(5), Due::At(20));
        // Nothing changes now: the answer from that scan stands.
        assert_eq!(t.pop_due(20), Due::Run(0));
        assert_eq!(t.pop_due(20), Due::Idle);
    }

    #[test]
    fn stop_and_restart() {
        let mut t = Timers::<4>::new();
        t.start(0, 50, 50);
        t.start(1, 60, 0);
        t.stop(0);
        assert_eq!(t.next(), Some(60));
        assert_eq!(fired(&mut t, 100), vec![1]);
        t.stop(1); // already stopped: nothing changes
        assert_eq!(t.next(), None);
        t.start(0, 120, 50);
        t.start(0, 130, 50); // a restart replaces the expiry
        assert_eq!(fired(&mut t, 129), vec![]);
        assert_eq!(fired(&mut t, 130), vec![0]);
    }

    #[test]
    fn expiries_work_across_the_u32_wrap() {
        let mut t = Timers::<4>::new();
        t.start(0, u32::MAX - 5, 10); // the next one is at 4, after the wrap
        t.start(1, 2, 0);
        assert_eq!(t.next(), Some(u32::MAX - 5), "before 2, though numerically larger");
        assert_eq!(fired(&mut t, u32::MAX), vec![0]);
        assert_eq!(fired(&mut t, 4), vec![1, 0]);
    }
}
