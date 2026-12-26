//! Host-side tests of the scheduling decisions. Each sets up a `Sched` the way the
//! firmware would (tasks added, some asleep or blocked), runs one decision and checks
//! the state it leaves.

use super::*;

/// Six tasks: idle (0) and then the given priorities for tasks 1..=5.
fn sched(prios: [u8; 5]) -> Sched<6> {
    let mut s = Sched::new();
    s.add(IDLE, 0);
    for (i, p) in prios.into_iter().enumerate() {
        s.add(i + 1, p);
    }
    s
}

fn run(s: &mut Sched<6>, id: usize) {
    s.current = id;
}

// --- pick ---------------------------------------------------------------------------

#[test]
fn pick_takes_the_highest_ready_priority() {
    let mut s = sched([1, 3, 2, 3, 1]);
    run(&mut s, 1);
    assert_eq!(s.pick(), 2, "first of the priority-3 tasks after the current one");
    s.state[2] = State::Sleeping;
    s.state[4] = State::Blocked;
    assert_eq!(s.pick(), 3, "the 3s are away, so the 2");
}

#[test]
fn pick_falls_back_to_idle() {
    let mut s = sched([1, 1, 1, 1, 1]);
    run(&mut s, 3);
    for t in 1..6 {
        s.state[t] = State::Blocked;
    }
    assert_eq!(s.pick(), IDLE);
}

#[test]
fn equal_priorities_take_turns_and_the_current_task_comes_last() {
    let mut s = sched([2, 2, 2, 1, 1]);
    let mut order = vec![];
    run(&mut s, 1);
    for _ in 0..4 {
        let next = s.pick();
        order.push(next);
        run(&mut s, next);
    }
    assert_eq!(order, [2, 3, 1, 2]);
    // Alone at the top priority, the current task is picked again.
    s.state[1] = State::Sleeping;
    s.state[3] = State::Sleeping;
    run(&mut s, 2);
    assert_eq!(s.pick(), 2);
}

#[test]
fn the_boot_context_starts_the_scan_at_task_0() {
    let s = sched([2, 2, 1, 1, 1]);
    assert_eq!(s.current, 6, "Sched::new starts in the boot context");
    assert_eq!(s.pick(), 1);
}

#[test]
#[should_panic(expected = "idle, and only idle")]
fn only_idle_may_have_priority_0() {
    let mut s: Sched<6> = Sched::new();
    s.add(3, 0);
}

// --- sleepers ------------------------------------------------------------------------

/// The sleeper list from head to tail.
fn sleepers(s: &Sched<6>) -> Vec<usize> {
    let mut out = vec![];
    let mut t = s.sleepers;
    while t != NONE {
        out.push(t);
        t = s.next_sleeper[t];
    }
    out
}

fn sleep(s: &mut Sched<6>, id: usize, deadline: u32) {
    run(s, id);
    unsafe { s.sleep(deadline) };
}

#[test]
fn sleepers_stay_sorted_by_deadline_and_equal_deadlines_queue_in_order() {
    let mut s = sched([1, 1, 1, 1, 1]);
    sleep(&mut s, 1, 50);
    sleep(&mut s, 2, 20);
    sleep(&mut s, 3, 50);
    sleep(&mut s, 4, 35);
    sleep(&mut s, 5, 20);
    assert_eq!(sleepers(&s), [2, 5, 4, 1, 3]);
    assert_eq!(s.next_wake, 20);
    for t in 1..6 {
        assert_eq!(s.state[t], State::Sleeping);
    }
}

#[test]
fn only_a_new_head_moves_next_wake() {
    let mut s = sched([1, 1, 1, 1, 1]);
    sleep(&mut s, 1, 30);
    assert_eq!(s.next_wake, 30);
    sleep(&mut s, 2, 40);
    assert_eq!(s.next_wake, 30, "behind the head: the tick's target is unchanged");
    sleep(&mut s, 3, 10);
    assert_eq!(s.next_wake, 10);
}

#[test]
fn wake_due_pops_only_the_due_head_and_reports_an_outranking_task() {
    let mut s = sched([1, 3, 1, 1, 1]);
    sleep(&mut s, 1, 10);
    sleep(&mut s, 2, 10);
    sleep(&mut s, 3, 25);
    // Tick 9: nobody yet.
    assert!(!unsafe { s.wake_due(9, 1) });
    assert_eq!(sleepers(&s), [1, 2, 3]);
    // Tick 10: tasks 1 and 2. Task 2 (priority 3) outranks a running priority-1 task.
    assert!(unsafe { s.wake_due(10, 1) });
    assert_eq!((s.state[1], s.state[2], s.state[3]), (State::Ready, State::Ready, State::Sleeping));
    assert_eq!(sleepers(&s), [3]);
    assert_eq!(s.next_wake, 25);
    // Tick 30 (late): task 3, which doesn't outrank priority 1. The list is empty and
    // the tick's target goes FAR ahead.
    assert!(!unsafe { s.wake_due(30, 1) });
    assert_eq!(s.state[3], State::Ready);
    assert_eq!(s.sleepers, NONE);
    assert_eq!(s.next_wake, 30u32.wrapping_add(FAR));
}

#[test]
fn deadlines_compare_correctly_across_the_u32_wrap() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let near_end = u32::MAX - 5;
    sleep(&mut s, 1, near_end.wrapping_add(10)); // 4, after the wrap
    sleep(&mut s, 2, near_end + 2);
    assert_eq!(sleepers(&s), [2, 1], "the pre-wrap deadline comes first");
    assert!(!unsafe { s.wake_due(near_end + 1, 1) });
    unsafe { s.wake_due(near_end + 3, 1) };
    assert_eq!(sleepers(&s), [1]);
    unsafe { s.wake_due(3, 1) }; // wrapped, one tick early
    assert_eq!(sleepers(&s), [1]);
    unsafe { s.wake_due(4, 1) };
    assert_eq!(s.sleepers, NONE);
}

// --- wait channels and semaphores ----------------------------------------------------

#[test]
fn wake_readies_only_the_tasks_on_that_channel() {
    let mut s = sched([1, 2, 3, 1, 1]);
    let (a, b) = (Semaphore::new(0), Semaphore::new(0));
    for (t, chan) in [(1, a.chan()), (2, a.chan()), (3, b.chan())] {
        run(&mut s, t);
        unsafe { s.block(chan) };
    }
    assert!(!s.wake(a.chan(), 2), "priorities 1 and 2 don't outrank 2");
    assert_eq!((s.state[1], s.state[2], s.state[3]), (State::Ready, State::Ready, State::Blocked));
    assert!(s.waiting_on[1].is_null() && s.waiting_on[2].is_null());
    assert!(s.wake(b.chan(), 2), "priority 3 does");
    assert!(!s.wake(b.chan(), 0), "nobody left on b");
}

#[test]
fn semaphore_counts_and_stops_at_255() {
    let sem = Semaphore::new(1);
    unsafe {
        assert!(sem.try_take());
        assert!(!sem.try_take());
        assert_eq!(sem.count(), 0);
        for _ in 0..300 {
            sem.add();
        }
        assert_eq!(sem.count(), 255);
    }
}

/// The current task tries to take `sem`, as the firmware's `Semaphore::take` does.
/// True if it got one at once; false if it blocked.
fn take(s: &mut Sched<6>, id: usize, sem: &Semaphore) -> bool {
    run(s, id);
    !unsafe { s.take(sem) }
}

fn give(s: &mut Sched<6>, id: usize, sem: &Semaphore) -> bool {
    run(s, id);
    unsafe { s.give(sem) }
}

#[test]
fn take_blocks_at_zero_and_give_wakes_the_waiter() {
    let mut s = sched([1, 3, 1, 1, 1]);
    let sem = Semaphore::new(1);
    assert!(take(&mut s, 1, &sem), "the count was 1");
    assert!(!take(&mut s, 2, &sem), "now it is 0: task 2 waits");
    assert_eq!((s.state[2], s.waiting_on[2], unsafe { sem.waiters() }), (State::Blocked, sem.chan(), 1));
    assert!(give(&mut s, 1, &sem), "task 2 (priority 3) outranks task 1");
    assert_eq!((s.state[2], unsafe { sem.waiters() }, unsafe { sem.count() }), (State::Ready, 0, 1));
    assert!(take(&mut s, 2, &sem), "woken, task 2 takes the one given");
}

#[test]
fn give_with_nobody_waiting_only_counts() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let sem = Semaphore::new(0);
    // A task blocked on the semaphore's channel without counting itself as a waiter
    // can't happen through `take`; here it shows that `give` doesn't scan for one.
    run(&mut s, 3);
    unsafe { s.block(sem.chan()) };
    assert!(!give(&mut s, 1, &sem));
    assert_eq!((s.state[3], unsafe { sem.count() }), (State::Blocked, 1));
}

#[test]
fn a_woken_waiter_that_finds_it_taken_waits_and_counts_again() {
    let mut s = sched([1, 2, 2, 1, 1]);
    let sem = Semaphore::new(0);
    assert!(!take(&mut s, 2, &sem));
    assert!(!take(&mut s, 3, &sem));
    assert_eq!(unsafe { sem.waiters() }, 2);
    assert!(give(&mut s, 1, &sem), "both waiters are woken; they outrank task 1");
    assert_eq!((s.state[2], s.state[3], unsafe { sem.waiters() }), (State::Ready, State::Ready, 0));
    assert!(take(&mut s, 2, &sem), "task 2 runs first and takes the one given");
    assert!(!take(&mut s, 3, &sem), "task 3 finds 0 again and waits");
    assert_eq!(unsafe { sem.waiters() }, 1);
    assert!(give(&mut s, 2, &sem) == false, "task 3 has the same priority as task 2");
    assert_eq!(s.state[3], State::Ready);
}

// --- mutexes -------------------------------------------------------------------------

/// The current task tries to lock `m`; if it has to wait, it blocks on `m` the way the
/// firmware does. True if it got the lock at once.
fn lock(s: &mut Sched<6>, id: usize, m: &Mutex) -> bool {
    run(s, id);
    let wait = unsafe { s.lock(m) };
    if wait {
        unsafe { s.block(m.chan()) };
    }
    !wait
}

fn unlock(s: &mut Sched<6>, id: usize, m: &Mutex) -> bool {
    run(s, id);
    unsafe { s.unlock(m) }
}

#[test]
fn an_uncontended_lock_and_unlock_touch_only_the_mutex() {
    let mut s = sched([1, 2, 3, 1, 1]);
    let m = Mutex::new();
    assert!(lock(&mut s, 2, &m));
    assert_eq!(unsafe { m.owner() }, 2);
    assert!(!unlock(&mut s, 2, &m));
    assert_eq!(unsafe { m.owner() }, NONE);
    assert_eq!(s.prio, [0, 1, 2, 3, 1, 1]);
}

#[test]
fn a_waiter_lends_its_priority_and_the_lock_goes_straight_to_it() {
    let mut s = sched([1, 2, 3, 1, 1]); // low = 1, medium = 2, high = 3
    let m = Mutex::new();
    assert!(lock(&mut s, 1, &m));
    assert!(!lock(&mut s, 3, &m), "high has to wait");
    assert_eq!(s.prio[1], 3, "low runs at high's priority, so medium can't preempt it");
    assert_eq!(s.state[3], State::Blocked);
    assert_eq!(unsafe { m.waiters() }, 1);
    // low unlocks: high owns it now and is Ready, low is back to 1, and high outranks it.
    assert!(unlock(&mut s, 1, &m));
    assert_eq!(unsafe { m.owner() }, 3);
    assert_eq!((s.state[3], s.prio[1]), (State::Ready, 1));
    assert!(s.wants[3].is_null() && s.waiting_on[3].is_null());
    assert_eq!(unsafe { m.waiters() }, 0);
}

#[test]
fn unlock_hands_over_to_the_highest_waiter_and_the_lowest_id_among_equals() {
    let mut s = sched([1, 2, 3, 3, 1]);
    let m = Mutex::new();
    assert!(lock(&mut s, 1, &m));
    for t in [2, 4, 3] {
        assert!(!lock(&mut s, t, &m));
    }
    assert!(unlock(&mut s, 1, &m));
    assert_eq!(unsafe { m.owner() }, 3, "3 and 4 tie at priority 3; 3 has the lower id");
    assert_eq!(unsafe { m.waiters() }, 2);
    assert!(!unlock(&mut s, 3, &m), "4 (priority 3) doesn't outrank 3's own 3");
    assert_eq!(unsafe { m.owner() }, 4);
    assert!(!unlock(&mut s, 4, &m), "2 (priority 2) is below 4");
    assert_eq!(unsafe { m.owner() }, 2);
}

#[test]
fn the_boost_follows_a_chain_of_owners() {
    // 1 holds b; 2 holds a and waits for b; 4 (priority 5) waits for a.
    let mut s = sched([1, 2, 1, 5, 1]);
    let (a, b) = (Mutex::new(), Mutex::new());
    assert!(lock(&mut s, 1, &b));
    assert!(lock(&mut s, 2, &a));
    assert!(!lock(&mut s, 2, &b));
    assert_eq!(s.prio[1], 2);
    assert!(!lock(&mut s, 4, &a));
    assert_eq!((s.prio[2], s.prio[1]), (5, 5), "both owners on the way run at 5");
}

#[test]
fn the_chain_walk_stops_at_an_owner_already_high_enough() {
    let mut s = sched([1, 4, 1, 3, 1]);
    let (a, b) = (Mutex::new(), Mutex::new());
    assert!(lock(&mut s, 1, &b));
    assert!(lock(&mut s, 2, &a));
    assert!(!lock(&mut s, 2, &b)); // 1 goes to 4
    s.prio[1] = 1; // pretend: if the walk went past 2 (already at 4), we'd see 1 raised
    assert!(!lock(&mut s, 4, &a)); // priority 3 asks: 2 is at 4 already
    assert_eq!((s.prio[2], s.prio[1]), (4, 1));
}

#[test]
fn unlocking_keeps_the_boost_owed_to_waiters_on_other_mutexes() {
    // 1 holds a and b. 3 (priority 3) waits for a, 4 (priority 4) waits for b.
    let mut s = sched([1, 2, 3, 4, 1]);
    let (a, b) = (Mutex::new(), Mutex::new());
    assert!(lock(&mut s, 1, &a));
    assert!(lock(&mut s, 1, &b));
    assert!(!lock(&mut s, 3, &a));
    assert!(!lock(&mut s, 4, &b));
    assert_eq!(s.prio[1], 4);
    // Releasing a hands it to 3; 1 still owes 4 for b, so it stays at 4, above 3.
    assert!(!unlock(&mut s, 1, &a));
    assert_eq!((unsafe { a.owner() }, s.prio[1]), (3, 4));
    // Releasing b too: back to its own 1, and 4 outranks it.
    assert!(unlock(&mut s, 1, &b));
    assert_eq!((unsafe { b.owner() }, s.prio[1]), (4, 1));
}

#[test]
fn the_chain_walk_ends_around_a_deadlock_cycle() {
    // 1 holds a and waits for b; 2 holds b and waits for a. Both stay blocked (that's
    // the deadlock), but the lending terminates and raises each task at most once.
    let mut s = sched([2, 3, 1, 1, 1]);
    let (a, b) = (Mutex::new(), Mutex::new());
    assert!(lock(&mut s, 1, &a));
    assert!(lock(&mut s, 2, &b));
    assert!(!lock(&mut s, 1, &b));
    assert!(!lock(&mut s, 2, &a));
    assert_eq!((s.prio[1], s.prio[2]), (3, 3));
}

#[test]
#[should_panic(expected = "already holds")]
fn relocking_a_held_mutex_is_caught() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let m = Mutex::new();
    lock(&mut s, 1, &m);
    lock(&mut s, 1, &m);
}

#[test]
#[should_panic(expected = "doesn't hold")]
fn unlocking_someone_elses_mutex_is_caught() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let m = Mutex::new();
    lock(&mut s, 1, &m);
    unlock(&mut s, 2, &m);
}

// --- recursive mutexes ----------------------------------------------------------------

/// `lock_recursive` the way the firmware does it: true if it got the lock at once.
fn lock_r(s: &mut Sched<6>, id: usize, r: &RecursiveMutex) -> bool {
    run(s, id);
    let wait = unsafe { s.lock_recursive(r) };
    if wait {
        unsafe { s.block(r.mutex().chan()) };
    }
    !wait
}

fn unlock_r(s: &mut Sched<6>, id: usize, r: &RecursiveMutex) -> bool {
    run(s, id);
    unsafe { s.unlock_recursive(r) }
}

fn owner_and_depth(r: &RecursiveMutex) -> (usize, u16) {
    unsafe { (r.mutex().owner(), r.depth()) }
}

#[test]
fn a_recursive_mutex_is_released_by_the_last_unlock() {
    let mut s = sched([1, 3, 1, 1, 1]);
    let r = RecursiveMutex::new();
    for _ in 0..3 {
        assert!(lock_r(&mut s, 1, &r), "the owner gets it again at once");
    }
    assert_eq!(owner_and_depth(&r), (1, 3));
    assert!(!lock_r(&mut s, 2, &r), "another task waits");
    assert_eq!(s.prio[1], 3);
    // Two of the three unlocks: still held, the waiter still waiting and still lending.
    for depth in [2, 1] {
        assert!(!unlock_r(&mut s, 1, &r), "no switch: it is still held");
        assert_eq!((owner_and_depth(&r), s.prio[1], s.state[2]), ((1, depth), 3, State::Blocked));
    }
    assert!(unlock_r(&mut s, 1, &r), "the last one hands it over, and 2 outranks 1");
    assert_eq!((owner_and_depth(&r), s.prio[1], s.state[2]), ((2, 1), 1, State::Ready));
    // The new owner starts at one lock, not the old owner's count.
    assert!(!unlock_r(&mut s, 2, &r));
    assert_eq!(owner_and_depth(&r), (NONE, 0));
}

#[test]
fn an_owner_never_times_out_on_its_recursive_mutex() {
    let mut s = sched([1, 3, 1, 1, 1]);
    let r = RecursiveMutex::new();
    run(&mut s, 1);
    assert_eq!(unsafe { s.lock_recursive_until(&r, 5, 5) }, Timed::Done(()));
    assert_eq!(unsafe { s.lock_recursive_until(&r, 5, 5) }, Timed::Done(()), "already mine");
    run(&mut s, 2);
    assert_eq!(unsafe { s.lock_recursive_until(&r, 5, 5) }, Timed::TimedOut);
    assert_eq!(unsafe { s.lock_recursive_until(&r, 9, 5) }, Timed::Waiting);
    assert_eq!((owner_and_depth(&r), s.prio[1]), ((1, 2), 3));
    // Its deadline comes: the lent priority goes back, the count stays as it was.
    assert!(tick(&mut s, 1, 9));
    assert_eq!((owner_and_depth(&r), s.prio[1], s.state[2]), ((1, 2), 1, State::Ready));
}

#[test]
fn a_recursive_mutex_counts_up_to_256_locks() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let r = RecursiveMutex::new();
    for _ in 0..256 {
        assert!(lock_r(&mut s, 1, &r));
    }
    assert_eq!(owner_and_depth(&r), (1, 256));
    for _ in 0..256 {
        unlock_r(&mut s, 1, &r);
    }
    assert_eq!(owner_and_depth(&r), (NONE, 0));
}

#[test]
#[should_panic(expected = "too many times")]
fn the_257th_lock_of_a_recursive_mutex_is_caught() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let r = RecursiveMutex::new();
    for _ in 0..257 {
        lock_r(&mut s, 1, &r);
    }
}

#[test]
#[should_panic(expected = "doesn't hold")]
fn unlocking_someone_elses_recursive_mutex_is_caught() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let r = RecursiveMutex::new();
    lock_r(&mut s, 1, &r);
    lock_r(&mut s, 1, &r); // held twice: the count must not let task 2 through
    unlock_r(&mut s, 2, &r);
}

// --- queues --------------------------------------------------------------------------

/// The current task sends `item`, as the firmware's `Queue::send` does: `Some(switch)`
/// once it is in, `None` if the queue was full and the task blocked.
fn send(s: &mut Sched<6>, id: usize, q: &Queue<u16, 3>, item: u16) -> Option<bool> {
    run(s, id);
    unsafe { s.send(q, item) }
}

/// `Some((item, switch))`, or `None` if the queue was empty and the task blocked.
fn receive(s: &mut Sched<6>, id: usize, q: &Queue<u16, 3>) -> Option<(u16, bool)> {
    run(s, id);
    unsafe { s.receive(q) }
}

#[test]
fn items_come_out_in_order_across_the_wrap() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let q = Queue::new();
    let mut out = vec![];
    // Two in, one out, twice, then one more in: the queue is full, and the next send
    // has wrapped past the end of the three slots; draining it wraps the front too.
    for i in 0..2 {
        assert_eq!(send(&mut s, 1, &q, 2 * i), Some(false));
        assert_eq!(send(&mut s, 1, &q, 2 * i + 1), Some(false));
        out.push(receive(&mut s, 2, &q).unwrap().0);
    }
    assert_eq!(send(&mut s, 1, &q, 4), Some(false));
    assert_eq!(unsafe { q.len() }, 3);
    while unsafe { q.len() } > 0 {
        out.push(receive(&mut s, 2, &q).unwrap().0);
    }
    assert_eq!(out, [0, 1, 2, 3, 4]);
}

#[test]
fn receive_waits_on_an_empty_queue_and_send_wakes_it() {
    let mut s = sched([1, 3, 1, 1, 1]);
    let q = Queue::new();
    assert_eq!(receive(&mut s, 2, &q), None, "empty: task 2 waits");
    assert_eq!((s.state[2], s.waiting_on[2], unsafe { q.waiters() }), (State::Blocked, q.not_empty(), (1, 0)));
    assert_eq!(send(&mut s, 1, &q, 7), Some(true), "task 2 (priority 3) outranks task 1");
    assert_eq!((s.state[2], unsafe { q.waiters() }), (State::Ready, (0, 0)));
    assert_eq!(receive(&mut s, 2, &q), Some((7, false)), "woken, task 2 gets the item");
}

#[test]
fn send_waits_on_a_full_queue_and_receive_makes_room() {
    let mut s = sched([3, 1, 1, 1, 1]);
    let q = Queue::new();
    for i in 0..3 {
        assert_eq!(send(&mut s, 1, &q, i), Some(false));
    }
    assert_eq!(send(&mut s, 1, &q, 3), None, "full: task 1 waits, still holding its item");
    assert_eq!((s.state[1], s.waiting_on[1], unsafe { q.waiters() }), (State::Blocked, q.not_full(), (0, 1)));
    assert_eq!(receive(&mut s, 2, &q), Some((0, true)), "the oldest item; task 1 (priority 3) outranks task 2");
    assert_eq!((s.state[1], unsafe { q.waiters() }), (State::Ready, (0, 0)));
    assert_eq!(send(&mut s, 1, &q, 3), Some(false), "woken, task 1 sends the same item again");
    let rest: Vec<u16> = (0..3).map(|_| receive(&mut s, 2, &q).unwrap().0).collect();
    assert_eq!(rest, [1, 2, 3], "nothing lost, nothing out of order");
}

#[test]
fn every_waiting_receiver_wakes_and_one_that_finds_it_empty_waits_again() {
    let mut s = sched([1, 2, 2, 1, 1]);
    let q = Queue::new();
    assert_eq!(receive(&mut s, 2, &q), None);
    assert_eq!(receive(&mut s, 3, &q), None);
    assert_eq!(unsafe { q.waiters() }, (2, 0));
    assert_eq!(send(&mut s, 1, &q, 9), Some(true), "both are woken; they outrank task 1");
    assert_eq!((s.state[2], s.state[3]), (State::Ready, State::Ready));
    assert_eq!(receive(&mut s, 2, &q), Some((9, false)), "task 2 runs first and takes it");
    assert_eq!(receive(&mut s, 3, &q), None, "task 3 finds it empty and waits again");
    assert_eq!(unsafe { q.waiters() }, (1, 0));
}

#[test]
fn each_queue_and_each_direction_has_its_own_wait_channel() {
    let mut s = sched([1, 2, 2, 1, 1]);
    let (a, b) = (Queue::new(), Queue::new());
    assert_ne!(a.not_empty(), a.not_full());
    assert_eq!(receive(&mut s, 2, &a), None);
    assert_eq!(receive(&mut s, 3, &b), None);
    assert_eq!(send(&mut s, 1, &b, 5), Some(true), "wakes task 3, which waits on b");
    assert_eq!((s.state[2], s.state[3]), (State::Blocked, State::Ready));
}

#[test]
fn send_with_nobody_waiting_skips_the_scan() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let q = Queue::new();
    // As with the semaphore: a task blocked on the channel without being counted can't
    // happen through `receive`; here it shows that `send` doesn't look for one.
    run(&mut s, 3);
    unsafe { s.block(q.not_empty()) };
    assert_eq!(send(&mut s, 1, &q, 1), Some(false));
    assert_eq!((s.state[3], unsafe { q.len() }), (State::Blocked, 1));
}

// --- sending from an interrupt -----------------------------------------------------------

/// An interrupt that lands while task `id` runs sends `item`, as the UART's receive
/// interrupt does (the firmware's `Queue::send_from_isr`): it wakes the receivers if
/// `send_from_isr` says some wait. `Some(switch)`, or `None` if the queue was full and
/// the item dropped.
fn send_from_isr(s: &mut Sched<6>, id: usize, q: &Queue<u16, 3>, item: u16) -> Option<bool> {
    run(s, id);
    let wake = unsafe { s.send_from_isr(q, item) }?;
    Some(wake && s.wake_from_isr(q.not_empty()))
}

#[test]
fn send_from_isr_wakes_the_receiver_and_compares_it_with_the_interrupted_task() {
    let mut s = sched([1, 2, 3, 1, 1]);
    let q = Queue::new();
    assert_eq!(send_from_isr(&mut s, 1, &q, 1), Some(false), "nobody waits: no scan, no switch");
    assert_eq!(receive(&mut s, 2, &q), Some((1, false)));
    assert_eq!(receive(&mut s, 2, &q), None, "empty: task 2 (priority 2) waits");
    assert_eq!(send_from_isr(&mut s, 1, &q, 2), Some(true), "lands in task 1 (priority 1): switch");
    assert_eq!((s.state[2], unsafe { q.waiters() }), (State::Ready, (0, 0)));
    assert_eq!(receive(&mut s, 2, &q), Some((2, false)));
    assert_eq!(receive(&mut s, 2, &q), None);
    assert_eq!(send_from_isr(&mut s, 3, &q, 3), Some(false), "lands in task 3 (priority 3): no switch");
    assert_eq!(s.state[2], State::Ready, "but task 2 is woken all the same");
    assert_eq!((s.current, s.state[3]), (3, State::Ready), "and the interrupted task is left alone");
}

#[test]
fn send_from_isr_drops_the_item_when_full_and_blocks_nobody() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let q = Queue::new();
    for i in 0..3 {
        assert_eq!(send_from_isr(&mut s, 1, &q, i), Some(false));
    }
    // A task's `send` would now block the sender. An interrupt has no task of its own:
    // blocking `current` would stop whichever task it landed in.
    assert_eq!(send_from_isr(&mut s, 1, &q, 3), None, "full: dropped");
    assert_eq!((s.state[1], s.waiting_on[1], unsafe { q.waiters() }), (State::Ready, null(), (0, 0)));
    let out: Vec<u16> = (0..3).map(|_| receive(&mut s, 2, &q).unwrap().0).collect();
    assert_eq!(out, [0, 1, 2], "the three that fitted, in order; the newest was the one dropped");
}

#[test]
fn send_from_isr_before_the_first_switch_wakes_but_never_asks_for_one() {
    let mut s = sched([1, 2, 1, 1, 1]);
    let q = Queue::new();
    assert_eq!(receive(&mut s, 2, &q), None);
    // The boot context (id 6): no task's priority to compare with.
    assert_eq!(send_from_isr(&mut s, 6, &q, 4), Some(false));
    assert_eq!(s.state[2], State::Ready);
}

// --- deadlines -------------------------------------------------------------------------

fn take_until(s: &mut Sched<6>, id: usize, sem: &Semaphore, deadline: u32, now: u32) -> Timed<()> {
    run(s, id);
    unsafe { s.take_until(sem, deadline, now) }
}

fn lock_until(s: &mut Sched<6>, id: usize, m: &Mutex, deadline: u32, now: u32) -> Timed<()> {
    run(s, id);
    unsafe { s.lock_until(m, deadline, now) }
}

/// The tick at `now`, landing while task `id` runs (it passes the running priority).
fn tick(s: &mut Sched<6>, id: usize, now: u32) -> bool {
    run(s, id);
    let prio = s.prio[id];
    unsafe { s.wake_due(now, prio) }
}

#[test]
fn a_timed_wait_is_on_the_sleeper_list_and_a_give_cancels_its_deadline() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let sem = Semaphore::new(0);
    assert_eq!(take_until(&mut s, 1, &sem, 10, 0), Timed::Waiting);
    sleep(&mut s, 2, 20);
    assert_eq!((s.state[1], s.timed[1], unsafe { sem.waiters() }), (State::Blocked, true, 1));
    assert_eq!((sleepers(&s), s.next_wake), (vec![1, 2], 10));
    assert!(!give(&mut s, 3, &sem));
    assert_eq!((s.state[1], s.timed[1], unsafe { sem.waiters() }), (State::Ready, false, 0));
    assert_eq!((sleepers(&s), s.next_wake), (vec![2], 20), "off the list; next_wake moves on");
    assert_eq!(take_until(&mut s, 1, &sem, 10, 1), Timed::Done(()));
    assert!(!tick(&mut s, 3, 10), "its old deadline does nothing now");
    assert_eq!((s.state[1], unsafe { sem.count() }), (State::Ready, 0));
}

#[test]
fn a_deadline_that_comes_first_undoes_the_wait() {
    let mut s = sched([1, 3, 1, 1, 1]);
    let sem = Semaphore::new(0);
    assert_eq!(take_until(&mut s, 2, &sem, 10, 0), Timed::Waiting);
    assert_eq!(take_until(&mut s, 3, &sem, 30, 0), Timed::Waiting);
    assert_eq!(unsafe { sem.waiters() }, 2);
    assert!(!tick(&mut s, 1, 9));
    assert!(tick(&mut s, 1, 10), "task 2 (priority 3) gave up and outranks task 1");
    assert_eq!((s.state[2], s.waiting_on[2], s.timed[2]), (State::Ready, null(), false));
    assert_eq!(unsafe { sem.waiters() }, 1, "it left the count; task 3 still waits");
    assert_eq!((sleepers(&s), s.next_wake), (vec![3], 30));
    assert_eq!(take_until(&mut s, 2, &sem, 10, 10), Timed::TimedOut, "back in task 2: give up");
    assert!(!give(&mut s, 1, &sem), "the count says one waits: the scan finds task 3");
    assert_eq!((s.state[3], sleepers(&s)), (State::Ready, vec![]));
    assert_eq!(take_until(&mut s, 3, &sem, 30, 11), Timed::Done(()));
}

#[test]
fn a_zero_timeout_only_tries() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let sem = Semaphore::new(0);
    assert_eq!(take_until(&mut s, 1, &sem, 5, 5), Timed::TimedOut);
    assert_eq!((s.state[1], unsafe { sem.waiters() }, sleepers(&s)), (State::Ready, 0, vec![]));
    unsafe { sem.add() };
    assert_eq!(take_until(&mut s, 1, &sem, 5, 5), Timed::Done(()));
}

#[test]
fn a_deadline_that_has_come_still_takes_a_free_mutex() {
    // Found by the model test (tests/model.rs): only a held mutex can time out, and one
    // that times out at once lends nothing.
    let mut s = sched([1, 3, 1, 1, 1]);
    let m = Mutex::new();
    assert_eq!(lock_until(&mut s, 1, &m, 5, 5), Timed::Done(()));
    assert_eq!(unsafe { m.owner() }, 1);
    assert_eq!(lock_until(&mut s, 2, &m, 5, 5), Timed::TimedOut, "held, and the deadline has come");
    assert_eq!((s.state[2], unsafe { m.waiters() }, s.prio[1]), (State::Ready, 0, 1));
}

#[test]
fn an_early_wake_unlinks_from_the_middle_and_the_last_keeps_next_wake() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let (q, r) = (Queue::<u16, 3>::new(), Queue::<u16, 3>::new());
    sleep(&mut s, 1, 10);
    run(&mut s, 2);
    assert_eq!(unsafe { s.receive_until(&q, 20, 0) }, Timed::Waiting);
    sleep(&mut s, 3, 30);
    assert_eq!(send(&mut s, 4, &q, 7), Some(false));
    assert_eq!((sleepers(&s), s.next_wake), (vec![1, 3], 10), "task 2 left the middle");
    // Alone on the list and woken: the list is empty, next_wake stays at its deadline,
    // and the tick at that time finds nobody and moves it FAR ahead.
    let mut s = sched([1, 1, 1, 1, 1]);
    run(&mut s, 2);
    assert_eq!(unsafe { s.receive_until(&r, 20, 0) }, Timed::Waiting);
    assert_eq!(send(&mut s, 4, &r, 7), Some(false));
    assert_eq!((sleepers(&s), s.next_wake), (vec![], 20));
    assert!(!tick(&mut s, 4, 20));
    assert_eq!(s.next_wake, 20 + FAR);
}

#[test]
fn queue_deadlines_leave_their_own_counts() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let q = Queue::<u16, 3>::new();
    run(&mut s, 2);
    assert_eq!(unsafe { s.receive_until(&q, 10, 0) }, Timed::Waiting);
    assert_eq!(unsafe { q.waiters() }, (1, 0));
    assert!(!tick(&mut s, 1, 10));
    assert_eq!((s.state[2], unsafe { q.waiters() }), (State::Ready, (0, 0)));
    run(&mut s, 2);
    assert_eq!(unsafe { s.receive_until(&q, 10, 10) }, Timed::TimedOut, "back in task 2: give up");
    assert_eq!((s.state[2], unsafe { q.waiters() }), (State::Ready, (0, 0)));
    for i in 0..3 {
        assert_eq!(send(&mut s, 1, &q, i), Some(false), "no receiver counted: no scan");
    }
    run(&mut s, 1);
    assert_eq!(unsafe { s.send_until(&q, 3, 20, 10) }, Timed::Waiting, "full: waits for room");
    assert_eq!(unsafe { q.waiters() }, (0, 1));
    assert!(!tick(&mut s, 2, 20));
    assert_eq!((s.state[1], unsafe { q.waiters() }), (State::Ready, (0, 0)));
    run(&mut s, 1);
    assert_eq!(unsafe { s.send_until(&q, 3, 20, 20) }, Timed::TimedOut);
    let out: Vec<u16> = (0..3).map(|_| receive(&mut s, 2, &q).unwrap().0).collect();
    assert_eq!(out, [0, 1, 2], "the item that timed out never went in");
}

#[test]
fn a_lock_timeout_gives_the_lent_priority_back_and_the_tick_sees_it() {
    // low (1) holds the lock; high (3) waits for it with a deadline at 10, the tick at
    // which medium (2) wakes too: the inversion build's timeout rounds.
    let mut s = sched([1, 2, 3, 1, 1]);
    let m = Mutex::new();
    assert!(lock(&mut s, 1, &m));
    sleep(&mut s, 2, 10);
    assert_eq!(lock_until(&mut s, 3, &m, 10, 1), Timed::Waiting);
    assert_eq!((s.prio[1], unsafe { m.waiters() }), (3, 1));
    // low runs at 3. Compared with that, high (3) and medium (2) outrank nobody; only
    // after taking the boost back does the tick see that both outrank low.
    assert!(tick(&mut s, 1, 10));
    assert_eq!((s.prio[1], s.state[3], s.wants[3], unsafe { m.waiters() }), (1, State::Ready, null(), 0));
    assert_eq!(s.state[2], State::Ready);
    run(&mut s, 3);
    assert!(!unsafe { s.holds(&m) });
    assert_eq!(lock_until(&mut s, 3, &m, 10, 10), Timed::TimedOut, "the last try finds it held");
    assert!(!unlock(&mut s, 1, &m), "nobody waits any more");
    assert_eq!(unsafe { m.owner() }, NONE);
}

#[test]
fn a_timeout_gives_back_along_the_chain_but_keeps_what_others_lend() {
    // Task 1 holds m2; task 2 holds m1 and waits for m2; task 4 (priority 2) waits for m2
    // too; task 3 (priority 4) waits for m1 with a deadline, lending 4 to task 2 and, down
    // the chain, to task 1.
    let mut s = sched([1, 1, 4, 2, 1]);
    let (m1, m2) = (Mutex::new(), Mutex::new());
    assert!(lock(&mut s, 1, &m2));
    assert!(lock(&mut s, 2, &m1));
    assert!(!lock(&mut s, 2, &m2), "task 2 waits");
    assert!(!lock(&mut s, 4, &m2), "task 4 waits");
    assert_eq!(lock_until(&mut s, 3, &m1, 10, 0), Timed::Waiting);
    assert_eq!((s.prio[1], s.prio[2]), (4, 4));
    tick(&mut s, 5, 10);
    assert_eq!(s.prio[2], 1, "task 2: nobody waits for m1 any more");
    assert_eq!(s.prio[1], 2, "task 1: task 4 still waits for m2");
    assert_eq!(unsafe { (m1.waiters(), m2.waiters()) }, (0, 2));
}

#[test]
fn a_timeout_keeps_what_a_waiter_lends_for_its_own_waiters() {
    // Found by the model test (tests/model.rs). Task 1 holds m2; task 2 holds m1 and waits
    // for m2; task 3 (priority 3) waits for m1, so task 2 runs at 3 and lends 3 to task 1.
    // Task 4 (priority 4) waits for m2 with a deadline. When it comes, task 1 keeps 3:
    // task 2 lends its priority as raised by task 3, not its own 1.
    let mut s = sched([1, 1, 3, 4, 1]);
    let (m1, m2) = (Mutex::new(), Mutex::new());
    assert!(lock(&mut s, 1, &m2));
    assert!(lock(&mut s, 2, &m1));
    assert!(!lock(&mut s, 2, &m2), "task 2 waits");
    assert!(!lock(&mut s, 3, &m1), "task 3 waits");
    assert_eq!((s.prio[1], s.prio[2]), (3, 3));
    assert_eq!(lock_until(&mut s, 4, &m2, 10, 0), Timed::Waiting);
    assert_eq!(s.prio[1], 4);
    tick(&mut s, 5, 10);
    assert_eq!((s.state[4], s.prio[1], s.prio[2]), (State::Ready, 3, 3));
}

#[test]
fn unlock_hands_over_to_a_timed_waiter_and_cancels_its_deadline() {
    let mut s = sched([1, 1, 3, 1, 1]);
    let m = Mutex::new();
    assert!(lock(&mut s, 1, &m));
    assert_eq!(lock_until(&mut s, 3, &m, 10, 0), Timed::Waiting);
    assert!(unlock(&mut s, 1, &m), "task 3 (priority 3) gets it and outranks task 1");
    assert_eq!((unsafe { m.owner() }, s.state[3], s.timed[3], sleepers(&s)), (3, State::Ready, false, vec![]));
    run(&mut s, 3);
    assert!(unsafe { s.holds(&m) });
    // Had the deadline stayed on the list, this tick would take task 3 out of a waiter
    // count it is no longer in.
    assert!(!tick(&mut s, 3, 10));
    assert_eq!((unsafe { m.waiters() }, unsafe { m.owner() }), (0, 3));
}

// --- task notifications ------------------------------------------------------------------

fn notify(s: &mut Sched<6>, id: usize, t: usize, bits: u32) -> bool {
    run(s, id);
    unsafe { s.notify(t, bits) }
}

fn notify_wait(s: &mut Sched<6>, id: usize, mask: u32) -> Option<u32> {
    run(s, id);
    unsafe { s.notify_wait(mask) }
}

#[test]
fn a_notify_wakes_its_task_only_for_a_bit_it_waits_for() {
    let mut s = sched([1, 2, 1, 1, 1]);
    assert_eq!(notify_wait(&mut s, 2, 0b01), None);
    assert_eq!((s.state[2], s.waiting_on[2], s.notify_waiting[2]), (State::Blocked, s.notify_chan(2), 1));
    assert!(!notify(&mut s, 1, 2, 0b10), "not a bit it waits for");
    assert_eq!((s.state[2], s.notify_bits[2]), (State::Blocked, 0b10));
    assert!(notify(&mut s, 1, 2, 0b01), "task 2 (prio 2) outranks task 1");
    assert_eq!((s.state[2], s.notify_waiting[2]), (State::Ready, 0));
    assert_eq!(notify_wait(&mut s, 2, 0b01), Some(0b01));
    assert_eq!(s.notify_bits[2], 0b10, "the other bit is still there for a later wait");
    assert_eq!(notify_wait(&mut s, 2, 0b11), Some(0b10));
}

#[test]
fn a_notify_that_comes_first_is_kept_and_repeats_collapse() {
    let mut s = sched([1, 1, 1, 1, 1]);
    assert!(!notify(&mut s, 1, 3, 0b100));
    assert!(!notify(&mut s, 1, 3, 0b100));
    assert_eq!(s.state[3], State::Ready, "not waiting: only the bits change");
    assert_eq!(notify_wait(&mut s, 3, 0b100), Some(0b100), "taken at once, without blocking");
    assert_eq!(notify_wait(&mut s, 3, 0b100), None, "two notifies of one bit are one");
}

#[test]
fn a_notify_leaves_a_task_that_waits_for_something_else_blocked() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let sem = Semaphore::new(0);
    // An earlier notify wait leaves its mask behind; it must not count once it's over.
    assert_eq!(notify_wait(&mut s, 4, u32::MAX), None);
    assert!(!notify(&mut s, 1, 4, 1));
    assert_eq!(notify_wait(&mut s, 4, u32::MAX), Some(1));
    assert!(!take(&mut s, 4, &sem), "blocks: the count is 0");
    assert!(!notify(&mut s, 1, 4, u32::MAX));
    assert_eq!((s.state[4], s.waiting_on[4], s.notify_bits[4]), (State::Blocked, sem.chan(), u32::MAX));
    // and a notify for task 4 touches no other task
    assert_eq!(notify_wait(&mut s, 5, 1), None);
    assert!(!notify(&mut s, 1, 4, 1));
    assert_eq!(s.state[5], State::Blocked);
}

#[test]
fn notify_from_isr_compares_with_the_interrupted_task_and_never_switches_at_boot() {
    let mut s = sched([1, 2, 3, 1, 1]);
    assert_eq!(notify_wait(&mut s, 2, 1), None);
    run(&mut s, 3); // the interrupt lands in task 3 (prio 3)
    assert!(!unsafe { s.notify_from_isr(2, 1) });
    assert_eq!(s.state[2], State::Ready);
    assert_eq!(notify_wait(&mut s, 2, 1), Some(1));
    assert_eq!(notify_wait(&mut s, 2, 1), None);
    run(&mut s, 1); // ... in task 1 (prio 1)
    assert!(unsafe { s.notify_from_isr(2, 1) });
    assert_eq!(notify_wait(&mut s, 2, 1), Some(1));
    let mut boot = sched([1, 2, 3, 1, 1]);
    assert_eq!(notify_wait(&mut boot, 2, 1), None);
    boot.current = 6;
    assert!(!unsafe { boot.notify_from_isr(2, 1) }, "no switch from the boot context");
    assert_eq!(boot.state[2], State::Ready);
}

#[test]
fn a_notify_wait_deadline_undoes_the_wait_and_a_notify_cancels_it() {
    let mut s = sched([1, 1, 1, 1, 1]);
    run(&mut s, 2);
    assert_eq!(unsafe { s.notify_wait_until(1, 10, 0) }, Timed::Waiting);
    assert_eq!((sleepers(&s), s.timed[2]), (vec![2], true));
    assert!(!tick(&mut s, 1, 10));
    assert_eq!((s.state[2], s.notify_waiting[2], s.timed[2]), (State::Ready, 0, false));
    run(&mut s, 2);
    assert_eq!(unsafe { s.notify_wait_until(1, 10, 10) }, Timed::TimedOut);
    assert!(!notify(&mut s, 1, 2, 1), "nobody waits now: the bit is only kept");
    assert_eq!(s.notify_bits[2], 1);
    // A notify that comes first takes the task off the sleeper list.
    run(&mut s, 3);
    assert_eq!(unsafe { s.notify_wait_until(4, 20, 11) }, Timed::Waiting);
    assert!(!notify(&mut s, 1, 3, 4));
    assert_eq!((sleepers(&s), s.timed[3], s.state[3]), (vec![], false, State::Ready));
    run(&mut s, 3);
    assert_eq!(unsafe { s.notify_wait_until(4, 20, 12) }, Timed::Done(4));
    // A zero timeout (the deadline is now) only tries.
    assert_eq!(unsafe { s.notify_wait_until(4, 12, 12) }, Timed::TimedOut);
    assert_eq!((s.state[3], s.notify_waiting[3]), (State::Ready, 0));
}

// --- event groups ------------------------------------------------------------------------

fn set_bits(s: &mut Sched<6>, id: usize, g: &EventGroup, bits: u32) -> bool {
    run(s, id);
    unsafe { s.set_bits(g, bits) }
}

fn wait_bits(s: &mut Sched<6>, id: usize, g: &EventGroup, mask: u32, flags: u8) -> Option<u32> {
    run(s, id);
    unsafe { s.wait_bits(g, mask, flags) }
}

#[test]
fn a_waiter_for_any_bit_wakes_on_one_and_a_waiter_for_all_on_the_last() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let g = EventGroup::new();
    assert_eq!(wait_bits(&mut s, 2, &g, 0b011, 0), None);
    assert_eq!(wait_bits(&mut s, 3, &g, 0b011, event::ALL), None);
    assert_eq!(unsafe { g.waiters() }, 2);
    assert!(!set_bits(&mut s, 1, &g, 0b100));
    assert_eq!((s.state[2], s.state[3]), (State::Blocked, State::Blocked), "bit 2 is neither's");
    assert!(!set_bits(&mut s, 1, &g, 0b001));
    assert_eq!((s.state[2], s.state[3], unsafe { g.waiters() }), (State::Ready, State::Blocked, 1));
    assert!(!set_bits(&mut s, 1, &g, 0b010));
    assert_eq!((s.state[3], unsafe { g.waiters() }), (State::Ready, 0));
    assert_eq!(wait_bits(&mut s, 2, &g, 0b011, 0), Some(0b101), "the bits when it held");
    assert_eq!(wait_bits(&mut s, 3, &g, 0b011, event::ALL), Some(0b111));
    assert_eq!(unsafe { g.bits() }, 0b111, "no CLEAR: the bits stay");
}

#[test]
fn clear_on_exit_waiters_for_the_same_bit_all_get_it() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let g = EventGroup::new();
    assert_eq!(wait_bits(&mut s, 2, &g, 0b01, event::CLEAR), None);
    assert_eq!(wait_bits(&mut s, 3, &g, 0b01, event::CLEAR), None);
    assert_eq!(wait_bits(&mut s, 4, &g, 0b01, 0), None);
    assert!(!set_bits(&mut s, 1, &g, 0b11));
    assert_eq!((s.state[2], s.state[3], s.state[4]), (State::Ready, State::Ready, State::Ready));
    assert_eq!(unsafe { g.bits() }, 0b10, "cleared after all three were judged");
    for t in 2..5 {
        assert_eq!(wait_bits(&mut s, t, &g, 0b01, event::CLEAR), Some(0b11), "task {t}");
    }
}

#[test]
fn a_woken_waiter_gets_the_bits_even_if_they_are_cleared_before_it_runs() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let g = EventGroup::new();
    assert_eq!(wait_bits(&mut s, 2, &g, 0b1, 0), None);
    assert!(!set_bits(&mut s, 1, &g, 0b1));
    assert_eq!(unsafe { g.clear(0b1) }, 0b1, "a pulse: set, then cleared at once");
    assert_eq!(wait_bits(&mut s, 2, &g, 0b1, 0), Some(0b1));
    assert_eq!(wait_bits(&mut s, 2, &g, 0b1, 0), None, "used up: the next wait blocks");
}

#[test]
fn a_condition_that_already_holds_returns_at_once() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let g = EventGroup::new();
    assert!(!set_bits(&mut s, 1, &g, 0b1101));
    assert_eq!(wait_bits(&mut s, 2, &g, 0b0101, event::ALL | event::CLEAR), Some(0b1101));
    assert_eq!((s.state[2], unsafe { g.bits() }), (State::Ready, 0b1000), "only the mask cleared");
    assert_eq!(wait_bits(&mut s, 2, &g, 0b1001, event::ALL), None, "bit 0 is gone");
    assert_eq!(unsafe { g.waiters() }, 1);
}

#[test]
fn set_bits_says_whether_a_woken_waiter_outranks_the_setter() {
    let mut s = sched([1, 2, 3, 1, 1]);
    let g = EventGroup::new();
    assert_eq!(wait_bits(&mut s, 2, &g, 0b1, 0), None);
    assert!(!set_bits(&mut s, 3, &g, 0b1), "prio 2 doesn't outrank prio 3");
    assert_eq!(wait_bits(&mut s, 2, &g, 0b1, 0), Some(0b1));
    unsafe { g.clear(0b1) };
    assert_eq!(wait_bits(&mut s, 2, &g, 0b1, 0), None);
    assert!(set_bits(&mut s, 1, &g, 0b1), "but it does prio 1");
}

#[test]
fn an_event_wait_deadline_leaves_the_group_and_a_set_cancels_it() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let g = EventGroup::new();
    run(&mut s, 2);
    assert_eq!(unsafe { s.wait_bits_until(&g, 0b11, event::ALL, 10, 0) }, Timed::Waiting);
    assert!(!set_bits(&mut s, 1, &g, 0b01));
    assert!(!tick(&mut s, 1, 10));
    assert_eq!((s.state[2], unsafe { g.waiters() }, s.timed[2]), (State::Ready, 0, false));
    assert!(!set_bits(&mut s, 1, &g, 0b10));
    assert_eq!(s.wait_flags[2] & 4, 0, "too late: nothing saved for it");
    run(&mut s, 2);
    assert_eq!(unsafe { s.wait_bits_until(&g, 0b100, 0, 10, 10) }, Timed::TimedOut);
    // A set that comes first takes the task off the sleeper list.
    run(&mut s, 3);
    assert_eq!(unsafe { s.wait_bits_until(&g, 0b100, 0, 20, 11) }, Timed::Waiting);
    assert!(!set_bits(&mut s, 1, &g, 0b100));
    assert_eq!((sleepers(&s), s.timed[3], s.state[3]), (vec![], false, State::Ready));
    run(&mut s, 3);
    assert_eq!(unsafe { s.wait_bits_until(&g, 0b100, 0, 20, 12) }, Timed::Done(0b111));
}

#[test]
fn event_and_notify_waits_share_a_mask_but_not_their_wakes() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let g = EventGroup::new();
    assert_eq!(wait_bits(&mut s, 2, &g, 0b1, 0), None);
    assert_eq!(notify_wait(&mut s, 3, 0b1), None);
    assert!(!notify(&mut s, 1, 2, 0b1));
    assert_eq!(s.state[2], State::Blocked, "a notify is not an event");
    assert!(!set_bits(&mut s, 1, &g, 0b1));
    assert_eq!((s.state[2], s.state[3]), (State::Ready, State::Blocked), "nor a set a notify");
}

// --- giving, setting and starting timers from an interrupt -------------------------------

/// An interrupt that lands in task `id` gives `sem`, as the firmware's handler does: true
/// if it should ask for a switch (`give_from_isr` found waiters, and `wake_from_isr` woke
/// one that outranks `id`).
fn give_from_isr(s: &mut Sched<6>, id: usize, sem: &Semaphore) -> bool {
    run(s, id);
    let wake = unsafe { s.give_from_isr(sem) };
    wake && s.wake_from_isr(sem.chan())
}

fn set_bits_from_isr(s: &mut Sched<6>, id: usize, g: &EventGroup, bits: u32) -> bool {
    run(s, id);
    unsafe { s.set_bits_from_isr(g, bits) }
}

#[test]
fn give_from_isr_wakes_the_waiter_and_compares_it_with_the_interrupted_task() {
    let mut s = sched([1, 2, 3, 1, 1]);
    let sem = Semaphore::new(0);
    assert!(!take(&mut s, 2, &sem), "the count is 0: task 2 (prio 2) waits");
    assert!(give_from_isr(&mut s, 1, &sem), "lands in task 1 (prio 1): switch");
    assert_eq!((s.state[2], unsafe { (sem.count(), sem.waiters()) }), (State::Ready, (1, 0)));
    assert!(take(&mut s, 2, &sem), "woken, task 2 takes the one given");
    assert!(!take(&mut s, 2, &sem));
    assert!(!give_from_isr(&mut s, 3, &sem), "lands in task 3 (prio 3): no switch");
    assert_eq!(s.state[2], State::Ready, "but task 2 is woken all the same");
    assert_eq!((s.current, s.state[3]), (3, State::Ready), "and the interrupted task is left alone");
}

#[test]
fn give_from_isr_with_nobody_waiting_only_counts() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let sem = Semaphore::new(254);
    run(&mut s, 1);
    assert!(!unsafe { s.give_from_isr(&sem) }, "nobody counted: no scan to do");
    assert!(!unsafe { s.give_from_isr(&sem) });
    assert_eq!(unsafe { sem.count() }, 255, "stops at 255, as `give` does");
    assert_eq!((s.state, s.waiting_on[1]), ([State::Ready; 6], null()), "nobody blocked");
}

#[test]
fn give_from_isr_cancels_a_deadline_and_never_switches_at_boot() {
    let mut s = sched([1, 2, 1, 1, 1]);
    let sem = Semaphore::new(0);
    assert_eq!(take_until(&mut s, 2, &sem, 10, 0), Timed::Waiting);
    assert!(!give_from_isr(&mut s, 6, &sem), "the boot context: no task to compare with");
    assert_eq!((s.state[2], sleepers(&s), s.timed[2]), (State::Ready, vec![], false));
    assert_eq!(take_until(&mut s, 2, &sem, 10, 1), Timed::Done(()));
}

#[test]
fn set_bits_from_isr_wakes_every_waiter_it_completes_and_compares_with_the_interrupted_task() {
    let mut s = sched([1, 2, 3, 1, 1]);
    let g = EventGroup::new();
    assert_eq!(wait_bits(&mut s, 3, &g, 0b01, event::CLEAR), None);
    assert_eq!(wait_bits(&mut s, 2, &g, 0b01, 0), None);
    assert_eq!(wait_bits(&mut s, 4, &g, 0b10, 0), None);
    assert!(set_bits_from_isr(&mut s, 1, &g, 0b01), "lands in task 1 (prio 1): switch");
    assert_eq!((s.state[2], s.state[3], s.state[4]), (State::Ready, State::Ready, State::Blocked));
    assert_eq!(unsafe { (g.bits(), g.waiters()) }, (0, 1), "cleared once both were judged");
    assert_eq!(wait_bits(&mut s, 3, &g, 0b01, event::CLEAR), Some(0b01));
    assert_eq!(wait_bits(&mut s, 2, &g, 0b01, 0), Some(0b01), "task 2 got the bit too");
    // Waking a task that doesn't outrank the interrupted one: woken, no switch.
    assert_eq!(wait_bits(&mut s, 2, &g, 0b01, 0), None);
    assert!(!set_bits_from_isr(&mut s, 3, &g, 0b01), "prio 2 doesn't outrank prio 3");
    assert_eq!((s.state[2], s.current, s.state[3]), (State::Ready, 3, State::Ready));
}

#[test]
fn set_bits_from_isr_with_nobody_waiting_only_sets_and_a_woken_deadline_is_cancelled() {
    let mut s = sched([1, 2, 1, 1, 1]);
    let g = EventGroup::new();
    assert!(!set_bits_from_isr(&mut s, 1, &g, 0b100));
    assert_eq!((unsafe { g.bits() }, s.state), (0b100, [State::Ready; 6]));
    run(&mut s, 2);
    assert_eq!(unsafe { s.wait_bits_until(&g, 0b1, 0, 10, 0) }, Timed::Waiting);
    assert!(set_bits_from_isr(&mut s, 1, &g, 0b1));
    assert_eq!((s.state[2], sleepers(&s), s.timed[2]), (State::Ready, vec![], false));
    run(&mut s, 2);
    assert_eq!(unsafe { s.wait_bits_until(&g, 0b1, 0, 10, 1) }, Timed::Done(0b101), "both bits");
}

#[test]
fn set_bits_from_isr_never_switches_at_boot() {
    let mut s = sched([1, 2, 1, 1, 1]);
    let g = EventGroup::new();
    assert_eq!(wait_bits(&mut s, 2, &g, 0b1, 0), None);
    assert!(!set_bits_from_isr(&mut s, 6, &g, 0b1), "the boot context: no task to compare with");
    assert_eq!(s.state[2], State::Ready);
}

/// What the firmware's `Timer::start_from_isr` does once `now()` is right: the table, then
/// a notify for the daemon (bit 1, `WAKE` there). The decisions are the table's and
/// `notify_from_isr`'s, tested above; this is how they fit together.
#[test]
fn a_timer_started_from_an_interrupt_wakes_the_daemon_from_its_timed_wait() {
    let mut s = sched([1, 2, 1, 4, 1]); // task 4 (prio 4) is the daemon
    let mut t = Timers::<2>::new();
    t.start(0, 50, 0);
    assert_eq!(t.pop_due(10), Due::At(50));
    run(&mut s, 4);
    assert_eq!(unsafe { s.notify_wait_until(1, 50, 10) }, Timed::Waiting, "sleeps until 50");
    // At tick 12 an interrupt lands in task 1 and starts timer 1 for 5 ms.
    t.start(1, 12 + 5, 0);
    run(&mut s, 1);
    assert!(unsafe { s.notify_from_isr(4, 1) }, "the daemon outranks task 1: switch");
    assert_eq!((s.state[4], sleepers(&s), s.timed[4]), (State::Ready, vec![], false));
    run(&mut s, 4);
    assert_eq!(unsafe { s.notify_wait_until(1, 50, 12) }, Timed::Done(1));
    assert_eq!(t.pop_due(12), Due::At(17), "the new timer comes first now");
    // A stop from an interrupt changes only the table: the daemon finds out when it wakes.
    t.stop(1);
    assert_eq!(t.pop_due(17), Due::At(50));
}

// --- stream buffers ------------------------------------------------------------------

fn stream_send<const C: usize>(s: &mut Sched<6>, id: usize, sb: &StreamBuffer<C>, data: &[u8]) -> (usize, bool) {
    run(s, id);
    unsafe { s.stream_send(sb, data) }
}

/// The bytes `id` got, and the switch flag; None if it has to wait.
fn stream_receive<const C: usize>(s: &mut Sched<6>, id: usize, sb: &StreamBuffer<C>, max: usize) -> Option<(Vec<u8>, bool)> {
    run(s, id);
    let mut buf = vec![0; max];
    let got = unsafe { s.stream_receive(sb, &mut buf) };
    got.map(|(n, switch)| (buf[..n].to_vec(), switch))
}

#[test]
fn a_waiting_reader_is_woken_at_the_trigger_level_not_before() {
    let mut s = sched([1, 3, 1, 1, 1]);
    let sb = StreamBuffer::<8>::new(4);
    assert_eq!(stream_receive(&mut s, 2, &sb, 8), None, "empty: task 2 waits");
    assert_eq!((s.state[2], s.waiting_on[2], unsafe { sb.waiters() }), (State::Blocked, sb.not_empty(), (1, 0)));
    assert_eq!(stream_send(&mut s, 1, &sb, &[1, 2, 3]), (3, false), "3 of 4: it sleeps on");
    assert_eq!(s.state[2], State::Blocked);
    assert_eq!(stream_send(&mut s, 1, &sb, &[4]), (1, true), "the 4th: task 2 outranks task 1");
    assert_eq!((s.state[2], unsafe { sb.waiters() }), (State::Ready, (0, 0)));
    assert_eq!(stream_receive(&mut s, 2, &sb, 8), Some((vec![1, 2, 3, 4], false)));
    // A send with a deadline wakes the reader too.
    assert_eq!(stream_receive(&mut s, 2, &sb, 8), None);
    run(&mut s, 1);
    assert_eq!(unsafe { s.stream_send_until(&sb, &[5, 6, 7, 8], 100, 0) }, (4, Timed::Done(true)));
    assert_eq!(s.state[2], State::Ready);
}

#[test]
fn a_reader_takes_what_there_is_without_waiting_for_the_trigger_level() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let sb = StreamBuffer::<8>::new(4);
    stream_send(&mut s, 1, &sb, &[1, 2]);
    assert_eq!(stream_receive(&mut s, 2, &sb, 8), Some((vec![1, 2], false)));
    assert_eq!(stream_receive(&mut s, 2, &sb, 0), Some((vec![], false)), "an empty buffer for it: nothing to wait for");
}

#[test]
fn a_writer_waits_on_a_full_stream_buffer_and_the_bytes_stay_in_order() {
    let mut s = sched([3, 1, 1, 1, 1]);
    let sb = StreamBuffer::<4>::new(1);
    let data = [1, 2, 3, 4, 5, 6, 7];
    assert_eq!(stream_send(&mut s, 1, &sb, &data), (4, true), "4 fit; task 1 waits with 3 left");
    assert_eq!((s.state[1], s.waiting_on[1], unsafe { sb.waiters() }), (State::Blocked, sb.not_full(), (0, 1)));
    assert_eq!(stream_receive(&mut s, 2, &sb, 2), Some((vec![1, 2], true)), "room: task 1 (3) outranks task 2");
    assert_eq!(s.state[1], State::Ready);
    assert_eq!(stream_send(&mut s, 1, &sb, &data[4..]), (2, true), "2 more fit: it waits with one left");
    assert_eq!(stream_receive(&mut s, 2, &sb, 8), Some((vec![3, 4, 5, 6], true)), "across the wrap");
    assert_eq!(stream_send(&mut s, 1, &sb, &data[6..]), (1, false));
    assert_eq!(stream_receive(&mut s, 2, &sb, 8), Some((vec![7], false)));
}

#[test]
fn a_stream_receive_times_out_empty_or_takes_what_arrived_below_the_level() {
    let mut s = sched([1, 3, 1, 1, 1]);
    let sb = StreamBuffer::<8>::new(4);
    let mut buf = [0; 8];
    run(&mut s, 2);
    assert!(matches!(unsafe { s.stream_receive_until(&sb, &mut buf, 0, 0) }, Timed::TimedOut), "the time has come");
    assert!(matches!(unsafe { s.stream_receive_until(&sb, &mut buf, 5, 0) }, Timed::Waiting));
    stream_send(&mut s, 1, &sb, &[1, 2]);
    unsafe { s.wake_due(5, 1) };
    assert_eq!((s.state[2], unsafe { sb.waiters() }), (State::Ready, (0, 0)), "timed out below the level");
    run(&mut s, 2);
    assert!(matches!(unsafe { s.stream_receive_until(&sb, &mut buf, 5, 5) }, Timed::Done((2, false))));
    assert_eq!(buf[..2], [1, 2]);
}

#[test]
fn a_stream_send_times_out_with_part_of_it_sent() {
    let mut s = sched([1, 1, 1, 1, 1]);
    let sb = StreamBuffer::<4>::new(1);
    run(&mut s, 1);
    assert!(matches!(unsafe { s.stream_send_until(&sb, &[1, 2, 3, 4, 5, 6], 5, 0) }, (4, Timed::Waiting)));
    unsafe { s.wake_due(5, 1) };
    assert_eq!((s.state[1], unsafe { sb.waiters() }), (State::Ready, (0, 0)));
    run(&mut s, 1);
    assert!(matches!(unsafe { s.stream_send_until(&sb, &[5, 6], 5, 5) }, (0, Timed::TimedOut)));
    assert_eq!(stream_receive(&mut s, 2, &sb, 1), Some((vec![1], false)));
    run(&mut s, 1);
    assert!(matches!(unsafe { s.stream_send_until(&sb, &[5, 6], 5, 5) }, (1, Timed::Done(false))), "late, but one fits");
}

#[test]
fn a_stream_send_from_an_interrupt_drops_what_does_not_fit_and_asks_for_the_wake() {
    let mut s = sched([1, 3, 1, 1, 1]);
    let sb = StreamBuffer::<4>::new(3);
    assert_eq!(stream_receive(&mut s, 2, &sb, 4), None);
    run(&mut s, 1);
    assert_eq!(unsafe { s.stream_send_from_isr(&sb, &[1, 2]) }, (2, false), "below the level");
    assert_eq!(unsafe { s.stream_send_from_isr(&sb, &[3, 4, 5]) }, (2, true));
    assert_eq!((s.state[1], s.state[2]), (State::Ready, State::Blocked), "the handler wakes it, not this call");
    assert!(s.wake_from_isr(sb.not_empty()), "task 2 outranks the interrupted task 1");
    assert_eq!(s.state[2], State::Ready);
    assert_eq!(unsafe { s.stream_send_from_isr(&sb, &[9]) }, (0, false), "full: dropped");
    assert_eq!(stream_receive(&mut s, 2, &sb, 4), Some((vec![1, 2, 3, 4], false)));
}

#[test]
#[should_panic(expected = "trigger level")]
fn a_trigger_level_above_the_size_is_caught() {
    let _ = StreamBuffer::<4>::new(5);
}

// --- suspend, resume, delete ---------------------------------------------------------

#[test]
fn a_suspended_task_is_not_picked_until_resumed() {
    let mut s = sched([1, 3, 1, 1, 1]);
    run(&mut s, 1);
    assert!(!unsafe { s.suspend(2) }, "not the current task");
    assert!(s.suspended(2) && s.pick() != 2);
    assert!(unsafe { s.resume(2) }, "back, and it outranks task 1");
    assert_eq!((s.prio[2], s.pick()), (3, 2));
    assert!(!unsafe { s.resume(2) }, "not suspended: nothing to do");
}

#[test]
fn a_task_that_suspends_itself_must_switch() {
    let mut s = sched([3, 1, 1, 1, 1]);
    run(&mut s, 1);
    assert!(unsafe { s.suspend(1) });
    assert_ne!(s.pick(), 1);
}

#[test]
fn a_wake_up_reaches_a_suspended_task_which_runs_when_resumed() {
    let mut s = sched([1, 3, 1, 1, 1]);
    let sem = Semaphore::new(0);
    run(&mut s, 2);
    assert!(unsafe { s.take(&sem) });
    run(&mut s, 1);
    unsafe { s.suspend(2) };
    assert!(!unsafe { s.give(&sem) }, "it outranks nobody now");
    assert_eq!((s.state[2], unsafe { sem.waiters() }), (State::Ready, 0));
    assert_ne!(s.pick(), 2);
    assert!(unsafe { s.resume(2) });
}

#[test]
fn a_sleep_goes_on_while_its_task_is_suspended() {
    let mut s = sched([1, 3, 1, 1, 1]);
    run(&mut s, 2);
    unsafe { s.sleep(10) };
    run(&mut s, 1);
    unsafe { s.suspend(2) };
    assert!(!unsafe { s.resume(2) }, "resumed early: it sleeps on");
    assert_eq!(s.state[2], State::Sleeping);
    unsafe { s.suspend(2) };
    assert!(!unsafe { s.wake_due(10, 1) }, "due while suspended: nothing to switch to");
    assert_eq!(s.state[2], State::Ready);
    assert!(unsafe { s.resume(2) });
}

#[test]
fn a_suspended_waiter_lends_no_priority() {
    let mut s = sched([1, 2, 3, 1, 1]);
    let (a, b) = (Mutex::new(), Mutex::new());
    run(&mut s, 1);
    assert!(!unsafe { s.lock(&a) });
    run(&mut s, 2);
    assert!(!unsafe { s.lock(&b) });
    assert!(unsafe { s.lock(&a) });
    unsafe { s.block(a.chan()) };
    run(&mut s, 3);
    assert!(unsafe { s.lock(&b) });
    unsafe { s.block(b.chan()) };
    assert_eq!((s.prio[1], s.prio[2]), (3, 3), "lent down the chain");
    run(&mut s, 4);
    unsafe { s.suspend(3) };
    assert_eq!((s.prio[1], s.prio[2]), (2, 2), "task 3's priority is withdrawn");
    assert!(unsafe { s.resume(3) }, "task 1, lent 3 again, outranks task 4");
    assert_eq!((s.prio[1], s.prio[2], s.prio[3]), (3, 3, 3), "and lent again");
}

#[test]
fn a_suspended_owner_is_not_raised_until_it_is_resumed() {
    let mut s = sched([1, 3, 1, 1, 1]);
    let m = Mutex::new();
    run(&mut s, 1);
    assert!(!unsafe { s.lock(&m) });
    run(&mut s, 3);
    unsafe { s.suspend(1) };
    run(&mut s, 2);
    assert!(unsafe { s.lock(&m) });
    unsafe { s.block(m.chan()) };
    assert!(s.suspended(1), "a waiter doesn't bring it back");
    run(&mut s, 3);
    assert!(unsafe { s.resume(1) });
    assert_eq!(s.prio[1], 3);
}

#[test]
fn unlock_passes_over_a_suspended_waiter_which_takes_the_mutex_when_resumed() {
    let mut s = sched([1, 3, 1, 1, 1]);
    let m = Mutex::new();
    run(&mut s, 1);
    assert!(!unsafe { s.lock(&m) });
    run(&mut s, 2);
    assert!(unsafe { s.lock(&m) });
    unsafe { s.block(m.chan()) };
    run(&mut s, 1);
    unsafe { s.suspend(2) };
    assert!(!unsafe { s.unlock(&m) });
    assert_eq!(unsafe { (m.owner(), m.waiters()) }, (NONE, 1), "free, with task 2 still waiting");
    // Another task may have it meanwhile.
    run(&mut s, 3);
    assert!(!unsafe { s.lock(&m) });
    assert!(!unsafe { s.unlock(&m) });
    run(&mut s, 1);
    assert!(unsafe { s.resume(2) });
    assert_eq!(unsafe { (m.owner(), m.waiters()) }, (2, 0));
    assert_eq!((s.state[2], s.wants[2].is_null()), (State::Ready, true));
}

#[test]
fn a_suspended_waiter_times_out_of_a_free_mutex() {
    let mut s = sched([1, 3, 1, 1, 1]);
    let m = Mutex::new();
    run(&mut s, 1);
    assert!(!unsafe { s.lock(&m) });
    run(&mut s, 2);
    assert_eq!(unsafe { s.lock_until(&m, 5, 0) }, Timed::Waiting);
    run(&mut s, 1);
    unsafe { s.suspend(2) };
    assert!(!unsafe { s.unlock(&m) });
    assert!(!unsafe { s.wake_due(5, 1) });
    assert_eq!(unsafe { (m.owner(), m.waiters()) }, (NONE, 0));
    assert!(!unsafe { s.resume(3) });
    assert!(unsafe { s.resume(2) });
    run(&mut s, 2);
    assert_eq!(unsafe { s.lock_until(&m, 5, 5) }, Timed::Done(()), "late, but free");
}

#[test]
fn a_deleted_task_leaves_what_it_waited_for_and_stays_gone() {
    let mut s = sched([1, 3, 3, 3, 1]);
    let (sem, m) = (Semaphore::new(0), Mutex::new());
    run(&mut s, 1);
    assert!(!unsafe { s.lock(&m) });
    run(&mut s, 2);
    assert_eq!(unsafe { s.lock_until(&m, 9, 0) }, Timed::Waiting);
    run(&mut s, 3);
    assert!(unsafe { s.take(&sem) });
    run(&mut s, 4);
    unsafe { s.sleep(7) };
    run(&mut s, 5);
    assert_eq!(s.prio[1], 3);
    for t in [2, 3, 4] {
        assert!(!unsafe { s.delete(t) });
    }
    assert_eq!(s.prio[1], 1, "the mutex's owner gives the priority back");
    assert_eq!(unsafe { (sem.waiters(), m.waiters()) }, (0, 0));
    assert_eq!(s.sleepers, NONE);
    assert!(!unsafe { s.give(&sem) });
    for t in [2, 3, 4] {
        assert!(!unsafe { s.resume(t) });
        assert!(s.suspended(t));
    }
    assert!(unsafe { s.delete(5) }, "itself: switch away");
}

#[test]
fn suspending_a_waiter_can_leave_the_current_task_outranked() {
    let mut s = sched([1, 3, 2, 1, 1]);
    let m = Mutex::new();
    run(&mut s, 1);
    assert!(!unsafe { s.lock(&m) });
    run(&mut s, 2);
    assert!(unsafe { s.lock(&m) });
    unsafe { s.block(m.chan()) };
    run(&mut s, 1); // at 3, lent: task 3 (2) is Ready and waits its turn
    assert!(unsafe { s.suspend(2) }, "back at 1, so task 3 is above");
    assert_eq!((s.prio[1], s.pick()), (1, 3));
}

#[test]
fn a_timeout_gives_a_suspended_owner_no_priority_back() {
    let mut s = sched([1, 1, 3, 1, 1]);
    let m = Mutex::new();
    assert!(lock(&mut s, 1, &m));
    assert_eq!(lock_until(&mut s, 2, &m, 10, 0), Timed::Waiting);
    run(&mut s, 3);
    assert!(!unsafe { s.suspend(1) });
    // The waiter gives up, and the owner's priority is worked out again.
    tick(&mut s, 3, 10);
    assert_eq!(s.state[2], State::Ready);
    assert!(s.suspended(1), "a timeout must not bring the owner back");
    unsafe { s.resume(1) };
    assert_eq!(s.prio[1], 1);
}

#[test]
fn a_deleted_mutex_holder_stays_gone() {
    let mut s = sched([1, 3, 1, 1, 1]);
    let m = Mutex::new();
    run(&mut s, 1);
    assert!(!unsafe { s.lock(&m) });
    run(&mut s, 3);
    assert!(!unsafe { s.delete(1) });
    run(&mut s, 2);
    assert!(unsafe { s.lock(&m) });
    unsafe { s.block(m.chan()) };
    run(&mut s, 3);
    assert!(!unsafe { s.resume(1) }, "deleted, not suspended: its waiter doesn't bring it back");
    assert!(s.suspended(1));
}

#[test]
fn suspend_and_resume_before_the_first_switch_ask_for_none() {
    let mut s = sched([1, 3, 1, 1, 1]);
    assert!(!unsafe { s.suspend(2) });
    assert!(!unsafe { s.resume(2) });
    assert_eq!((s.prio[2], s.pick()), (3, 2));
}

#[test]
#[should_panic(expected = "idle can't be suspended")]
fn suspending_idle_is_caught() {
    let mut s = sched([1, 1, 1, 1, 1]);
    run(&mut s, 1);
    unsafe { s.suspend(IDLE) };
}

// --- reusing a deleted task's slot ---------------------------------------------------

#[test]
fn free_slot_finds_deleted_and_unused_slots_but_not_idle() {
    let mut s: Sched<6> = Sched::new();
    s.add(IDLE, 0);
    s.add(1, 2);
    s.add(2, 2);
    assert_eq!(s.free_slot(), Some(3), "never added");
    s.add(3, 1);
    s.add(4, 1);
    s.add(5, 1);
    assert_eq!(s.free_slot(), None);
    run(&mut s, 1);
    assert!(!unsafe { s.suspend(4) });
    assert_eq!(s.free_slot(), None, "suspended isn't free");
    assert!(!unsafe { s.delete(2) });
    assert_eq!(s.free_slot(), Some(2));
}

#[test]
fn a_reused_slot_runs_at_its_new_priority() {
    let mut s = sched([1, 2, 1, 1, 1]);
    run(&mut s, 1);
    assert!(!unsafe { s.delete(2) });
    s.reuse(2, 3);
    assert!(s.suspended(2), "until its stack is ready");
    assert_eq!(s.free_slot(), None, "taken");
    assert_ne!(s.pick(), 2, "but it doesn't run");
    assert!(unsafe { s.resume(2) }, "outranks the caller");
    assert_eq!((s.prio[2], s.base_prio[2], s.pick()), (3, 3, 2));
}

#[test]
fn a_reused_slot_keeps_nothing_of_the_deleted_task() {
    let mut s = sched([1, 2, 1, 1, 1]);
    run(&mut s, 2);
    unsafe { s.notify(2, 0b100) };
    assert_eq!(unsafe { s.notify_wait(0b1) }, None, "waits for bit 0, bit 2 pending");
    unsafe { s.block(s.notify_waiting.as_ptr().add(2) as *const ()) };
    run(&mut s, 1);
    assert!(!unsafe { s.delete(2) });
    unsafe { s.notify(2, 0b10) }; // to the deleted task
    s.reuse(2, 1);
    assert!(!unsafe { s.resume(2) });
    assert!(s.wants[2].is_null() && s.waiting_on[2].is_null() && !s.timed[2] && s.notify_waiting[2] == 0);
    run(&mut s, 2);
    assert_eq!(unsafe { s.notify_wait(0b110) }, None, "no bits from before: the new task waits");
}

#[test]
fn a_reused_slot_does_not_get_the_deleted_tasks_event_result() {
    let mut s = sched([2, 1, 1, 1, 1]);
    let (old, new) = (EventGroup::new(), EventGroup::new());
    assert_eq!(wait_bits(&mut s, 2, &old, 0b1, 0), None);
    assert!(!set_bits(&mut s, 1, &old, 0b1), "woken, with its result saved");
    assert!(!unsafe { s.delete(2) }); // before it ran again
    s.reuse(2, 1);
    assert!(!unsafe { s.resume(2) });
    assert_eq!(wait_bits(&mut s, 2, &new, 0b10, 0), None, "nothing is set: the new task waits");
}

#[test]
#[should_panic(expected = "that slot isn't free")]
fn a_live_slot_cant_be_reused() {
    let mut s = sched([1, 2, 1, 1, 1]);
    run(&mut s, 1);
    s.reuse(3, 1);
}

#[test]
fn reuse_before_the_first_switch_asks_for_none() {
    let mut s = sched([1, 2, 1, 1, 1]);
    assert!(!unsafe { s.delete(3) });
    s.reuse(3, 4);
    assert!(!unsafe { s.resume(3) });
    assert_eq!(s.pick(), 3);
}
