//! Model-based random tests: seeded random runs of five tasks against a small reference
//! model, checked after every step.
//!
//! The harness drives the kernel crate the way the firmware's `sched` module does: the
//! running task makes one call (spawned tasks sleep, take, give, lock, unlock, send,
//! receive, notify, wait for bits...), and a blocked call is made again once the task runs
//! after its wake-up, as the firmware's wrappers loop. Between task steps come ticks
//! (with the firmware's time slice) and interrupts (give, send, notify and set from an
//! interrupt). Whenever the kernel says to switch, or the task blocked, the harness picks.
//!
//! The model keeps the same facts in the plainest form: each task's state and what it
//! waits for, semaphore counts, mutex owners, the queue's items, the event bits and the
//! notification bits. It derives everything the kernel caches (waiter counts, inherited
//! priorities, the sleeper list). After every step the test checks:
//! - the highest-priority Ready task runs, and every switch flag is exactly "a Ready task
//!   now outranks the running one";
//! - nothing is lost or woken twice: every task's state, every count and owner, the queue's
//!   items in order, and the event and notification bits match the model, and every value
//!   a call returns is the one the model predicts;
//! - inherited priorities come back exactly: each task's priority is its own, raised by
//!   the tasks waiting (directly or down a chain) for mutexes it holds, and no higher.
//!
//! Tasks lock mutexes in index order, so the random runs never deadlock (a cycle keeps its
//! lent priorities until one of its waits times out; the unit test
//! `the_chain_walk_ends_around_a_deadlock_cycle` covers cycles).
//!
//! The seeds are fixed (0..MODEL_SEEDS, default 400), so CI runs the same sequences every
//! time. On a failure the seed and the last calls are printed; `MODEL_SEED=<n>` runs one
//! seed, and `MODEL_SEED_BASE` / `MODEL_SEEDS` / `MODEL_STEPS` choose other runs to explore.

use kernel::{
    event, passed, Due, EventGroup, Mutex, Queue, RecursiveMutex, Sched, Semaphore, State, StreamBuffer,
    Timed, Timers, Watch, IDLE, NONE,
};
use std::collections::VecDeque;
use std::ptr::null;

/// Idle and five tasks.
const N: usize = 6;
const SEMS: usize = 2;
const MUTEXES: usize = 3;
const QCAP: usize = 2;
/// The stream buffer's size; its trigger level is drawn for each run.
const SCAP: usize = 6;
/// Ticks per time slice, as in the firmware (`sched::SLICE`).
const SLICE: u8 = 5;

// --- random numbers ----------------------------------------------------------------------

/// Marsaglia's xorshift64, seeded through splitmix64 so that neighbouring seeds give
/// unrelated runs. No dependency, and the same numbers on every machine.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        Rng((z ^ (z >> 31)) | 1)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

// --- the reference model -------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Wait {
    Sem(usize),
    Mutex(usize),
    /// In `receive`: the queue was empty.
    Recv,
    /// In `send`: the queue was full.
    Send,
    /// In `stream_receive`: the stream buffer was empty.
    StreamRecv,
    /// In `stream_send`: the stream buffer was full.
    StreamSend,
    /// In `notify_wait`, for these bits.
    Notify(u32),
    /// In `wait_bits`, for this mask with these flags.
    Event(u32, u8),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Task {
    Ready,
    Sleeping(u32),
    /// Waiting, and until when if it gave a deadline.
    Blocked(Wait, Option<u32>),
}

struct Model {
    base: [u8; N],
    task: [Task; N],
    sem: [u8; SEMS],
    owner: [Option<usize>; MUTEXES],
    /// The owner's locks of a recursive mutex beyond the first.
    again: [u8; MUTEXES],
    /// Suspended or deleted: priority 0, so it never runs.
    off: [bool; N],
    /// Deleted: off for good.
    gone: [bool; N],
    queue: VecDeque<u16>,
    stream: VecDeque<u8>,
    bits: u32,
    /// The bits a `set_bits` woke the task with, until its `wait_bits` returns them.
    got: [Option<u32>; N],
    notified: [u32; N],
}

impl Model {
    /// Each task's priority: its own, raised to that of every task waiting for a mutex it
    /// holds, through any chain of such waits. Computed from scratch each time, as the
    /// smallest assignment that satisfies those rules.
    fn prio(&self) -> [u8; N] {
        let mut p = self.base;
        for t in 0..N {
            if self.off[t] {
                p[t] = 0;
            }
        }
        loop {
            let mut changed = false;
            for t in 0..N {
                if let Task::Blocked(Wait::Mutex(m), _) = self.task[t] {
                    // Free only if every task waiting for it was suspended when it was released.
                    let Some(o) = self.owner[m] else {
                        assert!(self.waiting(Wait::Mutex(m)).iter().all(|&w| self.off[w]));
                        continue;
                    };
                    if !self.off[o] && p[t] > p[o] {
                        p[o] = p[t];
                        changed = true;
                    }
                }
            }
            if !changed {
                return p;
            }
        }
    }

    fn ready_above(&self, prio: u8) -> bool {
        let p = self.prio();
        (0..N).any(|t| self.task[t] == Task::Ready && p[t] > prio)
    }

    /// Who runs next: the highest Ready priority, scanning from the task after `current`
    /// so that equal priorities take turns, with `current` itself last.
    fn pick(&self, current: usize) -> usize {
        let p = self.prio();
        let start = if current + 1 >= N { 0 } else { current + 1 };
        let mut best = IDLE;
        for t in (start..N).chain(0..start) {
            if self.task[t] == Task::Ready && p[t] > p[best] {
                best = t;
            }
        }
        best
    }

    fn waiting(&self, w: Wait) -> Vec<usize> {
        (0..N).filter(|&t| matches!(self.task[t], Task::Blocked(x, _) if x == w)).collect()
    }

    /// Every task waiting for `w` becomes Ready.
    fn wake_all(&mut self, w: Wait) {
        for t in self.waiting(w) {
            self.task[t] = Task::Ready;
        }
    }
}

// --- the harness --------------------------------------------------------------------------

/// What a task is in the middle of: the call it makes again when it next runs, as the
/// firmware's wrappers loop around a blocked call.
#[derive(Clone, Copy, Debug)]
enum Doing {
    Nothing,
    Sleep,
    Take(usize, Option<u32>),
    Lock(usize, Option<u32>),
    Send(u16, Option<u32>),
    Receive(Option<u32>),
    /// The next byte to send and how many are left of the call.
    StreamSend(u8, usize, Option<u32>),
    /// The size of the buffer it reads into.
    StreamReceive(usize, Option<u32>),
    NotifyWait(u32, Option<u32>),
    WaitBits(u32, u8, Option<u32>),
}

/// How often the runs reached the cases worth reaching, so that a change to the harness
/// can't quietly stop testing them.
#[derive(Default, Debug)]
struct Seen {
    /// Blocked calls, by what they waited for (the order of `Wait`).
    blocked: [u32; 8],
    /// Waits ended by their deadline.
    timeouts: u32,
    /// Waits for a mutex ended by their deadline while the mutex was held.
    mutex_timeouts: u32,
    /// Unlocks that handed the mutex to a waiter.
    handovers: u32,
    /// Steps with a lent priority, and with one lent down a chain (the owner waits for a
    /// mutex too).
    lent: u32,
    chains: u32,
    /// Switch flags that were true, from task calls, ticks and interrupts.
    switches: u32,
    /// Queue items dropped by `send_from_isr` (full).
    dropped: u32,
    /// Locks and unlocks of a recursive mutex by the task already holding it.
    relocks: u32,
    /// Stream buffer sends that fitted only in part, from tasks and interrupts.
    cut: u32,
    suspends: u32,
    /// Resumes that took a mutex freed while the task was suspended.
    freed: u32,
    deletes: u32,
    /// New tasks in a deleted task's slot.
    creates: u32,
}

struct World {
    seen: Seen,
    s: Sched<N>,
    sems: [Semaphore; SEMS],
    mutexes: [RecursiveMutex; MUTEXES],
    /// Which of the mutexes this run uses through the recursive calls. The others are used
    /// through the plain ones, on the `Mutex` inside.
    recursive: [bool; MUTEXES],
    q: Queue<u16, QCAP>,
    sb: StreamBuffer<SCAP>,
    trigger: usize,
    /// The next byte to go into `sb`: they count up, so a lost or repeated one shows.
    next_byte: u8,
    g: EventGroup,
    m: Model,
    doing: [Doing; N],
    now: u32,
    slice_left: u8,
    next_item: u16,
    rng: Rng,
    step: usize,
    /// The last calls, for the failure message.
    log: VecDeque<String>,
}

/// Prints the seed and the last calls if the run panics, so a failure can be replayed.
struct Report<'a>(u64, &'a std::cell::RefCell<VecDeque<String>>);

impl Drop for Report<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("\nmodel test failed with seed {0}; replay it with MODEL_SEED={0}", self.0);
            eprintln!("last calls, oldest first:");
            for l in self.1.borrow().iter() {
                eprintln!("  {l}");
            }
        }
    }
}

impl World {
    fn new(seed: u64) -> Box<Self> {
        let mut rng = Rng::new(seed);
        let mut s = Sched::new();
        let mut base = [0; N];
        s.add(IDLE, 0);
        for (t, b) in base.iter_mut().enumerate().skip(1) {
            *b = 1 + rng.below(4) as u8;
            s.add(t, *b);
        }
        // Start at 0, just before the u32 wrap, or just before the signed half-way point.
        let now = [0, u32::MAX - 30, i32::MAX as u32 - 30][rng.below(3) as usize];
        let sems = [Semaphore::new(rng.below(2) as u8), Semaphore::new(0)];
        let m = Model {
            base,
            task: [Task::Ready; N],
            sem: [unsafe { sems[0].count() }, 0],
            owner: [None; MUTEXES],
            again: [0; MUTEXES],
            off: [false; N],
            gone: [false; N],
            queue: VecDeque::new(),
            stream: VecDeque::new(),
            bits: 0,
            got: [None; N],
            notified: [0; N],
        };
        let recursive = [(); MUTEXES].map(|_| rng.chance(50));
        let trigger = 1 + rng.below(SCAP as u64) as usize;
        // Boxed before any address is taken: wait channels and `wants` point into it.
        let mut w = Box::new(World {
            seen: Seen::default(),
            s,
            sems,
            mutexes: [RecursiveMutex::new(), RecursiveMutex::new(), RecursiveMutex::new()],
            recursive,
            q: Queue::new(),
            sb: StreamBuffer::new(trigger),
            trigger,
            next_byte: 0,
            g: EventGroup::new(),
            m,
            doing: [Doing::Nothing; N],
            now,
            slice_left: SLICE,
            next_item: 0,
            rng,
            step: 0,
            log: VecDeque::new(),
        });
        w.switch(); // the firmware's `start`
        w
    }

    fn note(&mut self, what: String) {
        if self.log.len() == 40 {
            self.log.pop_front();
        }
        let line = format!("step {:3} now {:10} t{}: {what}", self.step, self.now, self.s.current);
        self.log.push_back(line);
    }

    fn blocked_on(&mut self, me: usize, w: Wait, d: Option<u32>) {
        self.m.task[me] = Task::Blocked(w, d);
        let kind = match w {
            Wait::Sem(_) => 0,
            Wait::Mutex(_) => 1,
            Wait::Recv => 2,
            Wait::Send => 3,
            Wait::Notify(_) => 4,
            Wait::Event(..) => 5,
            Wait::StreamRecv => 6,
            Wait::StreamSend => 7,
        };
        self.seen.blocked[kind] += 1;
    }

    fn me(&self) -> usize {
        self.s.current
    }

    fn item(&mut self) -> u16 {
        self.next_item += 1;
        self.next_item
    }

    /// A deadline for a `*_until` call half the time: from now (only try) to 5 ticks ahead.
    fn maybe_deadline(&mut self) -> Option<u32> {
        self.rng.chance(50).then(|| self.now.wrapping_add(self.rng.below(6) as u32))
    }

    /// `next_task`: picks, and the model must agree on who.
    fn switch(&mut self) {
        let from = self.s.current;
        let want = self.m.pick(from);
        let got = self.s.pick();
        assert_eq!(got, want, "pick after t{from}: the kernel chose t{got}, the model t{want}");
        self.s.current = got;
        self.slice_left = SLICE;
    }

    /// A call returned whether to switch: it must be exactly whether a Ready task now
    /// outranks the running (or interrupted) one. Then switches if told to.
    fn switch_if(&mut self, what: &str, flag: bool) {
        let me_prio = self.m.prio()[self.me()];
        assert_eq!(flag, self.m.ready_above(me_prio), "{what}: the switch flag");
        self.seen.switches += flag as u32;
        if flag {
            self.switch();
        }
    }

    // --- one step -------------------------------------------------------------------------

    fn step(&mut self) {
        let r = self.rng.below(100);
        if r >= 80 && self.me() == IDLE {
            // Idle may resume: otherwise a run with every task suspended would stay stuck.
            let t = self.some_task();
            self.resume(t);
        } else if r < 20 || (r >= 30 && self.me() == IDLE) {
            self.tick();
        } else if r < 30 {
            self.interrupt();
        } else {
            self.run_task();
        }
        self.check();
        let p = self.m.prio();
        self.seen.lent += (0..N).any(|t| p[t] > self.m.base[t]) as u32;
        let waits_for_mutex = |t: usize| matches!(self.m.task[t], Task::Blocked(Wait::Mutex(_), _));
        let chain = (0..N).any(|t| match self.m.task[t] {
            Task::Blocked(Wait::Mutex(i), _) => self.m.owner[i].is_some_and(waits_for_mutex),
            _ => false,
        });
        self.seen.chains += chain as u32;
        self.step += 1;
    }

    fn tick(&mut self) {
        self.now = self.now.wrapping_add(1);
        for t in 0..N {
            match self.m.task[t] {
                Task::Sleeping(d) | Task::Blocked(_, Some(d)) if passed(self.now, d) => {
                    if let Task::Blocked(w, _) = self.m.task[t] {
                        self.seen.timeouts += 1;
                        self.seen.mutex_timeouts += matches!(w, Wait::Mutex(_)) as u32;
                    }
                    self.m.task[t] = Task::Ready; // a timed-out wait is simply over
                }
                _ => {}
            }
        }
        // `on_tick`: only when `next_wake` has come, with the running task's priority.
        let flag = passed(self.now, self.s.next_wake) && {
            let prio = self.s.prio[self.me()];
            unsafe { self.s.wake_due(self.now, prio) }
        };
        self.note(format!("tick -> {flag}"));
        self.slice_left -= 1;
        let me_prio = self.m.prio()[self.me()];
        assert_eq!(flag, self.m.ready_above(me_prio), "tick: the switch flag");
        self.seen.switches += flag as u32;
        if flag || self.slice_left == 0 {
            self.switch();
        }
    }

    fn interrupt(&mut self) {
        match self.rng.below(5) {
            4 => {
                let len = 1 + self.rng.below(3) as usize;
                let data = self.bytes(self.next_byte, len);
                let n = len.min(SCAP - self.m.stream.len());
                self.next_byte = self.next_byte.wrapping_add(n as u8);
                self.m.stream.extend(&data[..n]);
                let woke = self.m.stream.len() >= self.trigger && !self.m.waiting(Wait::StreamRecv).is_empty();
                if woke {
                    self.m.wake_all(Wait::StreamRecv);
                }
                let r = unsafe { self.s.stream_send_from_isr(&self.sb, &data) };
                self.note(format!("isr stream send {data:?} -> {r:?}"));
                assert_eq!(r, (n, woke), "stream_send_from_isr: bytes in, and whether a reader is to be woken");
                self.seen.cut += (n < len) as u32;
                let flag = r.1 && self.s.wake_from_isr(self.sb.not_empty());
                self.switch_if("stream_send_from_isr", flag);
            }
            0 => {
                let i = self.rng.below(SEMS as u64) as usize;
                let waiting = !self.m.waiting(Wait::Sem(i)).is_empty();
                self.m.sem[i] = self.m.sem[i].saturating_add(1);
                self.m.wake_all(Wait::Sem(i));
                let told = unsafe { self.s.give_from_isr(&self.sems[i]) };
                self.note(format!("isr give s{i} -> {told}"));
                assert_eq!(told, waiting, "give_from_isr: whether tasks were waiting");
                let flag = told && self.s.wake_from_isr(self.sems[i].chan());
                self.switch_if("give_from_isr", flag);
            }
            1 => {
                let item = self.item();
                let fits = self.m.queue.len() < QCAP;
                let waiting = !self.m.waiting(Wait::Recv).is_empty();
                if fits {
                    self.m.queue.push_back(item);
                    self.m.wake_all(Wait::Recv);
                }
                let r = unsafe { self.s.send_from_isr(&self.q, item) };
                self.note(format!("isr send {item} -> {r:?}"));
                assert_eq!(r, fits.then_some(waiting), "send_from_isr: in (and whether receivers waited), or dropped");
                self.seen.dropped += !fits as u32;
                let flag = r == Some(true) && self.s.wake_from_isr(self.q.not_empty());
                self.switch_if("send_from_isr", flag);
            }
            2 => {
                let t = 1 + self.rng.below(N as u64 - 1) as usize;
                let bits = 1 + self.rng.below(15) as u32;
                self.model_notify(t, bits);
                let flag = unsafe { self.s.notify_from_isr(t, bits) };
                self.note(format!("isr notify t{t} {bits:#x} -> {flag}"));
                self.switch_if("notify_from_isr", flag);
            }
            _ => {
                let bits = 1 + self.rng.below(7) as u32;
                self.model_set_bits(bits);
                let flag = unsafe { self.s.set_bits_from_isr(&self.g, bits) };
                self.note(format!("isr set {bits:#x} -> {flag}"));
                self.switch_if("set_bits_from_isr", flag);
            }
        }
    }

    /// The running task carries on with what it was doing, or starts something new.
    fn run_task(&mut self) {
        let me = self.me();
        match self.doing[me] {
            Doing::Nothing | Doing::Sleep => self.start_something(),
            Doing::Lock(i, None) => {
                // The firmware's `lock` returns at once: `unlock` handed the mutex over.
                assert!(unsafe { self.s.holds(self.mutexes[i].mutex()) }, "t{me} woke from lock without m{i}");
                assert_eq!(self.m.owner[i], Some(me));
                self.doing[me] = Doing::Nothing;
                self.start_something();
            }
            Doing::Lock(i, Some(d)) => {
                if unsafe { self.s.holds(self.mutexes[i].mutex()) } {
                    assert_eq!(self.m.owner[i], Some(me));
                    self.doing[me] = Doing::Nothing;
                    self.start_something();
                } else {
                    self.lock(i, Some(d));
                }
            }
            Doing::Take(i, d) => self.take(i, d),
            Doing::Send(item, d) => self.send(item, d),
            Doing::Receive(d) => self.receive(d),
            Doing::StreamSend(first, left, d) => self.stream_send(first, left, d),
            Doing::StreamReceive(max, d) => self.stream_receive(max, d),
            Doing::NotifyWait(mask, d) => self.notify_wait(mask, d),
            Doing::WaitBits(mask, flags, d) => self.wait_bits(mask, flags, d),
        }
    }

    fn start_something(&mut self) {
        let me = self.me();
        let held: Vec<usize> = (0..MUTEXES).filter(|&i| self.m.owner[i] == Some(me)).collect();
        // Lock order: only mutexes above every one held, so the runs never deadlock.
        // A held recursive mutex can be locked again: that never waits.
        let above = held.last().map_or(0, |&h| h + 1)..MUTEXES;
        let lockable: Vec<usize> = above.chain(held.iter().copied().filter(|&i| self.recursive[i])).collect();
        if !held.is_empty() && self.rng.chance(15) {
            let i = held[self.rng.below(held.len() as u64) as usize];
            return self.unlock(i);
        }
        match self.rng.below(21) {
            18 => {
                // Less often than resume, or half the tasks would be suspended at a time.
                if self.rng.chance(40) {
                    let waiting: Vec<usize> =
                        (1..N).filter(|&t| matches!(self.m.task[t], Task::Blocked(Wait::Mutex(_), _))).collect();
                    // Half the time one that waits for a mutex, so that some are freed
                    // past a suspended waiter.
                    let t = if !waiting.is_empty() && self.rng.chance(50) {
                        waiting[self.rng.below(waiting.len() as u64) as usize]
                    } else {
                        self.some_task()
                    };
                    self.suspend(t);
                }
            }
            19 => {
                let stranded: Vec<usize> = (1..N)
                    .filter(|&t| matches!(self.m.task[t], Task::Blocked(Wait::Mutex(i), _) if self.m.owner[i].is_none()))
                    .collect();
                // Often one whose mutex was freed meanwhile, before somebody else takes it.
                let t = if !stranded.is_empty() && self.rng.chance(70) { stranded[0] } else { self.some_task() };
                self.resume(t);
            }
            20 => {
                // A deleted task's slot goes to a new task, unless the deleted task holds a
                // mutex: the new one would then own it.
                if let Some(t) = self.s.free_slot() {
                    if !self.m.owner.contains(&Some(t)) && self.rng.chance(50) {
                        return self.create(t);
                    }
                }
                // Rarely, as a deleted task stays gone until a new task takes its slot; a
                // mutex holder rarer still, as what it holds stays held.
                let t = self.some_task();
                let holds = self.m.owner.contains(&Some(t));
                if self.rng.chance(10) && (!holds || self.rng.chance(20)) {
                    self.delete(t);
                }
            }
            15 => {
                // Up to more than fits, so some sends have to wait part way through.
                let len = 1 + self.rng.below(SCAP as u64 + 2) as usize;
                let d = self.maybe_deadline();
                self.stream_send(self.next_byte, len, d);
            }
            16 => {
                let max = 1 + self.rng.below(SCAP as u64) as usize;
                let d = self.maybe_deadline();
                self.stream_receive(max, d);
            }
            0 => {
                let d = self.now.wrapping_add(1 + self.rng.below(4) as u32);
                self.note(format!("sleep until {d}"));
                unsafe { self.s.sleep(d) };
                self.m.task[me] = Task::Sleeping(d);
                self.doing[me] = Doing::Sleep;
                self.switch();
            }
            1 | 2 => {
                let i = self.rng.below(SEMS as u64) as usize;
                let d = self.maybe_deadline();
                self.take(i, d);
            }
            3 | 4 => {
                let i = self.rng.below(SEMS as u64) as usize;
                self.give(i);
            }
            5..=7 if !lockable.is_empty() => {
                let i = lockable[self.rng.below(lockable.len() as u64) as usize];
                // Longer than the other waits, so that waits for mutexes pile up into chains.
                let d = self.rng.chance(50).then(|| self.now.wrapping_add(self.rng.below(16) as u32));
                self.lock(i, d);
            }
            8 => {
                let (item, d) = (self.item(), self.maybe_deadline());
                self.send(item, d);
            }
            9 => {
                let d = self.maybe_deadline();
                self.receive(d);
            }
            10 => {
                let t = 1 + self.rng.below(N as u64 - 1) as usize;
                let bits = 1 + self.rng.below(15) as u32;
                self.model_notify(t, bits);
                let flag = unsafe { self.s.notify(t, bits) };
                self.note(format!("notify t{t} {bits:#x} -> {flag}"));
                self.switch_if("notify", flag);
            }
            11 => {
                let mask = 1 + self.rng.below(15) as u32;
                let d = self.maybe_deadline();
                self.notify_wait(mask, d);
            }
            12 => {
                let bits = 1 + self.rng.below(7) as u32;
                self.model_set_bits(bits);
                let flag = unsafe { self.s.set_bits(&self.g, bits) };
                self.note(format!("set {bits:#x} -> {flag}"));
                self.switch_if("set_bits", flag);
            }
            13 => {
                let mask = 1 + self.rng.below(7) as u32;
                let flags = self.rng.below(4) as u8; // any of event::ALL and event::CLEAR
                let d = self.maybe_deadline();
                self.wait_bits(mask, flags, d);
            }
            14 => {
                let bits = 1 + self.rng.below(7) as u32;
                let was = unsafe { self.g.clear(bits) };
                self.note(format!("clear {bits:#x} -> {was:#x}"));
                assert_eq!(was, self.m.bits, "clear returns the bits as they were");
                self.m.bits &= !bits;
            }
            _ => {
                self.note("yield".into());
                self.switch();
            }
        }
    }

    // --- the calls ------------------------------------------------------------------------

    fn take(&mut self, i: usize, d: Option<u32>) {
        let me = self.me();
        let avail = self.m.sem[i] > 0;
        let got = match d {
            None => {
                let blocked = unsafe { self.s.take(&self.sems[i]) };
                self.note(format!("take s{i} -> blocked {blocked}"));
                assert_eq!(blocked, !avail, "take: blocks exactly when the count is 0");
                if blocked { Timed::Waiting } else { Timed::Done(()) }
            }
            Some(d) => {
                let r = unsafe { self.s.take_until(&self.sems[i], d, self.now) };
                self.note(format!("take s{i} until {d} -> {r:?}"));
                let want = if avail { Timed::Done(()) } else if passed(self.now, d) { Timed::TimedOut } else { Timed::Waiting };
                assert_eq!(r, want, "take_until");
                r
            }
        };
        match got {
            Timed::Done(()) => {
                self.m.sem[i] -= 1;
                self.doing[me] = Doing::Nothing;
            }
            Timed::TimedOut => self.doing[me] = Doing::Nothing,
            Timed::Waiting => {
                self.blocked_on(me, Wait::Sem(i), d);
                self.doing[me] = Doing::Take(i, d);
                self.switch();
            }
        }
    }

    fn give(&mut self, i: usize) {
        self.m.sem[i] = self.m.sem[i].saturating_add(1);
        self.m.wake_all(Wait::Sem(i));
        let flag = unsafe { self.s.give(&self.sems[i]) };
        self.note(format!("give s{i} -> {flag}"));
        self.switch_if("give", flag);
    }

    fn lock(&mut self, i: usize, d: Option<u32>) {
        let me = self.me();
        let free = self.m.owner[i].is_none();
        let again = self.m.owner[i] == Some(me);
        let recursive = self.recursive[i];
        assert!(recursive || !again, "the harness relocked a plain mutex");
        let got = match d {
            None => {
                let wait = unsafe {
                    if recursive {
                        self.s.lock_recursive(&self.mutexes[i])
                    } else {
                        self.s.lock(self.mutexes[i].mutex())
                    }
                };
                self.note(format!("lock m{i} -> wait {wait}"));
                assert_eq!(wait, !free && !again, "lock: waits exactly when another task holds it");
                if wait {
                    unsafe { self.s.block(self.mutexes[i].mutex().chan()) }; // the firmware's block_on
                    Timed::Waiting
                } else {
                    Timed::Done(())
                }
            }
            Some(d) => {
                let r = unsafe {
                    if recursive {
                        self.s.lock_recursive_until(&self.mutexes[i], d, self.now)
                    } else {
                        self.s.lock_until(self.mutexes[i].mutex(), d, self.now)
                    }
                };
                self.note(format!("lock m{i} until {d} -> {r:?}"));
                let want = if free || again { Timed::Done(()) } else if passed(self.now, d) { Timed::TimedOut } else { Timed::Waiting };
                assert_eq!(r, want, "lock_until");
                r
            }
        };
        match got {
            Timed::Done(()) => {
                if again {
                    self.m.again[i] += 1;
                    self.seen.relocks += 1;
                }
                self.m.owner[i] = Some(me);
                self.doing[me] = Doing::Nothing;
            }
            Timed::TimedOut => self.doing[me] = Doing::Nothing,
            Timed::Waiting => {
                self.blocked_on(me, Wait::Mutex(i), d);
                self.doing[me] = Doing::Lock(i, d);
                self.switch();
            }
        }
    }

    fn unlock(&mut self, i: usize) {
        // Straight to the highest-priority waiter, the lowest id among equals; unless the
        // owner has locked it more than once, which just takes one lock back.
        let mut next = None;
        if self.m.again[i] > 0 {
            self.m.again[i] -= 1;
            self.seen.relocks += 1;
        } else {
            let p = self.m.prio();
            let waiting = self.m.waiting(Wait::Mutex(i)).into_iter().filter(|&t| !self.m.off[t]);
            next = waiting.max_by_key(|&t| (p[t], std::cmp::Reverse(t)));
            self.m.owner[i] = next;
            if let Some(n) = next {
                self.m.task[n] = Task::Ready;
                self.seen.handovers += 1;
            }
        }
        let flag = unsafe {
            if self.recursive[i] {
                self.s.unlock_recursive(&self.mutexes[i])
            } else {
                self.s.unlock(self.mutexes[i].mutex())
            }
        };
        self.note(format!("unlock m{i} -> {flag} (to {next:?})"));
        self.switch_if("unlock", flag);
    }

    fn send(&mut self, item: u16, d: Option<u32>) {
        let me = self.me();
        let fits = self.m.queue.len() < QCAP;
        if fits {
            self.m.queue.push_back(item);
            self.m.wake_all(Wait::Recv);
        }
        let r = match d {
            None => {
                let r = unsafe { self.s.send(&self.q, item) };
                self.note(format!("send {item} -> {r:?}"));
                match r {
                    Some(flag) => Timed::Done(flag),
                    None => Timed::Waiting,
                }
            }
            Some(d) => {
                let r = unsafe { self.s.send_until(&self.q, item, d, self.now) };
                self.note(format!("send {item} until {d} -> {r:?}"));
                if !fits && passed(self.now, d) {
                    assert_eq!(r, Timed::TimedOut, "send_until: full and the deadline has come");
                }
                r
            }
        };
        match r {
            Timed::Done(flag) => {
                assert!(fits, "send: went in although the queue was full");
                self.doing[me] = Doing::Nothing;
                self.switch_if("send", flag);
            }
            Timed::TimedOut => {
                assert!(!fits && d.is_some_and(|d| passed(self.now, d)), "send_until: timed out early");
                self.doing[me] = Doing::Nothing;
            }
            Timed::Waiting => {
                assert!(!fits, "send: waited although there was room");
                self.blocked_on(me, Wait::Send, d);
                self.doing[me] = Doing::Send(item, d);
                self.switch();
            }
        }
    }

    fn some_task(&mut self) -> usize {
        1 + self.rng.below(N as u64 - 1) as usize
    }

    fn suspend(&mut self, t: usize) {
        self.m.off[t] = true;
        let flag = unsafe { self.s.suspend(t) };
        self.note(format!("suspend t{t} -> {flag}"));
        self.seen.suspends += 1;
        self.switch_after_stopping("suspend", t, flag);
    }

    /// What `suspend` and `delete` of `t` returned.
    fn switch_after_stopping(&mut self, what: &str, t: usize, flag: bool) {
        if t == self.me() {
            assert!(flag, "{what}: a task that stops itself must switch");
            self.switch();
        } else {
            self.switch_if(what, flag);
        }
    }

    fn resume(&mut self, t: usize) {
        let was_off = self.m.off[t] && !self.m.gone[t];
        if was_off {
            self.m.off[t] = false;
            if let Task::Blocked(Wait::Mutex(i), _) = self.m.task[t] {
                if self.m.owner[i].is_none() {
                    self.m.owner[i] = Some(t);
                    self.m.task[t] = Task::Ready;
                    self.seen.freed += 1;
                }
            }
        }
        let flag = unsafe { self.s.resume(t) };
        self.note(format!("resume t{t} -> {flag}"));
        if was_off {
            self.switch_if("resume", flag);
        } else {
            assert!(!flag, "resume: nothing to do, yet a switch");
        }
    }

    fn delete(&mut self, t: usize) {
        self.m.off[t] = true;
        self.m.gone[t] = true;
        self.m.task[t] = Task::Ready;
        self.m.base[t] = 0;
        self.m.got[t] = None;
        self.doing[t] = Doing::Nothing;
        let flag = unsafe { self.s.delete(t) };
        self.note(format!("delete t{t} -> {flag}"));
        self.seen.deletes += 1;
        self.switch_after_stopping("delete", t, flag);
    }

    fn create(&mut self, t: usize) {
        assert!(self.m.gone[t], "only a deleted task's slot is free");
        let prio = 1 + self.rng.below(4) as u8;
        // Suspended until its stack is ready, as `resume` then finds it.
        self.m.gone[t] = false;
        self.m.base[t] = prio;
        self.m.notified[t] = 0;
        self.s.reuse(t, prio);
        self.note(format!("create t{t} at {prio}"));
        self.seen.creates += 1;
        self.resume(t);
    }

    fn bytes(&self, first: u8, len: usize) -> Vec<u8> {
        (0..len).map(|k| first.wrapping_add(k as u8)).collect()
    }

    /// One call of the firmware's send loop: `left` bytes from `first`. A task that waits
    /// calls again with what is left, and those bytes may by then follow another writer's.
    fn stream_send(&mut self, first: u8, left: usize, d: Option<u32>) {
        let me = self.me();
        let data = self.bytes(first, left);
        let n = left.min(SCAP - self.m.stream.len());
        self.m.stream.extend(&data[..n]);
        if first == self.next_byte {
            self.next_byte = self.next_byte.wrapping_add(left as u8);
        }
        if self.m.stream.len() >= self.trigger {
            self.m.wake_all(Wait::StreamRecv);
        }
        let late = d.is_some_and(|d| passed(self.now, d));
        let (sent, r) = match d {
            None => {
                let (sent, switch) = unsafe { self.s.stream_send(&self.sb, &data) };
                self.note(format!("stream send {data:?} -> {sent}, {switch}"));
                if n < left {
                    assert!(switch, "stream_send: blocked without asking to switch");
                    (sent, Timed::Waiting)
                } else {
                    (sent, Timed::Done(switch))
                }
            }
            Some(d) => {
                let r = unsafe { self.s.stream_send_until(&self.sb, &data, d, self.now) };
                self.note(format!("stream send {data:?} until {d} -> {r:?}"));
                r
            }
        };
        assert_eq!(sent, n, "stream_send: as much as fits");
        self.seen.cut += (n < left) as u32;
        match r {
            Timed::Done(flag) => {
                assert!(n == left || (late && n > 0), "stream_send_until: done with bytes left and time to wait");
                self.doing[me] = Doing::Nothing;
                self.switch_if("stream_send", flag);
            }
            Timed::TimedOut => {
                assert!(n == 0 && late, "stream_send_until: timed out early, or after sending");
                self.doing[me] = Doing::Nothing;
            }
            Timed::Waiting => {
                assert!(n < left && !late, "stream_send: waited although all went in, or past the deadline");
                self.blocked_on(me, Wait::StreamSend, d);
                self.doing[me] = Doing::StreamSend(first.wrapping_add(n as u8), left - n, d);
                self.switch();
            }
        }
    }

    fn stream_receive(&mut self, max: usize, d: Option<u32>) {
        let me = self.me();
        let n = max.min(self.m.stream.len());
        let front: Vec<u8> = self.m.stream.drain(..n).collect();
        if n > 0 {
            self.m.wake_all(Wait::StreamSend);
        }
        let mut buf = vec![0; max];
        let r = match d {
            None => {
                let r = unsafe { self.s.stream_receive(&self.sb, &mut buf) };
                self.note(format!("stream receive {max} -> {r:?}"));
                match r {
                    Some(x) => Timed::Done(x),
                    None => Timed::Waiting,
                }
            }
            Some(d) => {
                let r = unsafe { self.s.stream_receive_until(&self.sb, &mut buf, d, self.now) };
                self.note(format!("stream receive {max} until {d} -> {r:?}"));
                r
            }
        };
        match r {
            Timed::Done((got, flag)) => {
                assert!(n > 0, "stream_receive: returned with nothing");
                assert_eq!(buf[..got], front[..], "stream_receive: the oldest bytes, each one once");
                self.doing[me] = Doing::Nothing;
                self.switch_if("stream_receive", flag);
            }
            Timed::TimedOut => {
                assert!(n == 0 && d.is_some_and(|d| passed(self.now, d)), "stream_receive_until: timed out early");
                self.doing[me] = Doing::Nothing;
            }
            Timed::Waiting => {
                assert!(n == 0, "stream_receive: waited although {front:?} was there");
                assert!(!d.is_some_and(|d| passed(self.now, d)), "stream_receive_until: waited past its deadline");
                self.blocked_on(me, Wait::StreamRecv, d);
                self.doing[me] = Doing::StreamReceive(max, d);
                self.switch();
            }
        }
    }

    fn receive(&mut self, d: Option<u32>) {
        let me = self.me();
        let front = self.m.queue.pop_front();
        if front.is_some() {
            self.m.wake_all(Wait::Send);
        }
        let r = match d {
            None => {
                let r = unsafe { self.s.receive(&self.q) };
                self.note(format!("receive -> {r:?}"));
                match r {
                    Some(x) => Timed::Done(x),
                    None => Timed::Waiting,
                }
            }
            Some(d) => {
                let r = unsafe { self.s.receive_until(&self.q, d, self.now) };
                self.note(format!("receive until {d} -> {r:?}"));
                r
            }
        };
        match r {
            Timed::Done((item, flag)) => {
                assert_eq!(Some(item), front, "receive: the oldest item, each one once");
                self.doing[me] = Doing::Nothing;
                self.switch_if("receive", flag);
            }
            Timed::TimedOut => {
                assert!(front.is_none() && d.is_some_and(|d| passed(self.now, d)), "receive_until: timed out early");
                self.doing[me] = Doing::Nothing;
            }
            Timed::Waiting => {
                assert!(front.is_none(), "receive: waited although {front:?} was there");
                self.blocked_on(me, Wait::Recv, d);
                self.doing[me] = Doing::Receive(d);
                self.switch();
            }
        }
    }

    fn model_notify(&mut self, t: usize, bits: u32) {
        self.m.notified[t] |= bits;
        if let Task::Blocked(Wait::Notify(mask), _) = self.m.task[t] {
            if self.m.notified[t] & mask != 0 {
                self.m.task[t] = Task::Ready;
            }
        }
    }

    fn notify_wait(&mut self, mask: u32, d: Option<u32>) {
        let me = self.me();
        let have = self.m.notified[me] & mask;
        let r = match d {
            None => {
                let r = unsafe { self.s.notify_wait(mask) };
                self.note(format!("notify_wait {mask:#x} -> {r:?}"));
                match r {
                    Some(b) => Timed::Done(b),
                    None => Timed::Waiting,
                }
            }
            Some(d) => {
                let r = unsafe { self.s.notify_wait_until(mask, d, self.now) };
                self.note(format!("notify_wait {mask:#x} until {d} -> {r:?}"));
                r
            }
        };
        let want = if have != 0 {
            Timed::Done(have)
        } else if d.is_some_and(|d| passed(self.now, d)) {
            Timed::TimedOut
        } else {
            Timed::Waiting
        };
        assert_eq!(r, want, "notify_wait");
        match r {
            Timed::Done(b) => {
                self.m.notified[me] &= !b;
                self.doing[me] = Doing::Nothing;
            }
            Timed::TimedOut => self.doing[me] = Doing::Nothing,
            Timed::Waiting => {
                self.blocked_on(me, Wait::Notify(mask), d);
                self.doing[me] = Doing::NotifyWait(mask, d);
                self.switch();
            }
        }
    }

    fn met(bits: u32, mask: u32, flags: u8) -> bool {
        if flags & event::ALL != 0 { bits & mask == mask } else { bits & mask != 0 }
    }

    /// `set_bits`: every waiter whose condition holds for the bits as set wakes with them,
    /// and only then are the masks of the woken `event::CLEAR` waiters cleared.
    fn model_set_bits(&mut self, bits: u32) {
        self.m.bits |= bits;
        let now = self.m.bits;
        let mut clear = 0;
        for t in 0..N {
            if let Task::Blocked(Wait::Event(mask, flags), _) = self.m.task[t] {
                if Self::met(now, mask, flags) {
                    self.m.got[t] = Some(now);
                    self.m.task[t] = Task::Ready;
                    if flags & event::CLEAR != 0 {
                        clear |= mask;
                    }
                }
            }
        }
        self.m.bits = now & !clear;
    }

    fn wait_bits(&mut self, mask: u32, flags: u8, d: Option<u32>) {
        let me = self.me();
        let want = if let Some(b) = self.m.got[me].take() {
            Timed::Done(b)
        } else if Self::met(self.m.bits, mask, flags) {
            let b = self.m.bits;
            if flags & event::CLEAR != 0 {
                self.m.bits &= !mask;
            }
            Timed::Done(b)
        } else if d.is_some_and(|d| passed(self.now, d)) {
            Timed::TimedOut
        } else {
            Timed::Waiting
        };
        let r = match d {
            None => {
                let r = unsafe { self.s.wait_bits(&self.g, mask, flags) };
                self.note(format!("wait_bits {mask:#x} flags {flags} -> {r:?}"));
                match r {
                    Some(b) => Timed::Done(b),
                    None => Timed::Waiting,
                }
            }
            Some(d) => {
                let r = unsafe { self.s.wait_bits_until(&self.g, mask, flags, d, self.now) };
                self.note(format!("wait_bits {mask:#x} flags {flags} until {d} -> {r:?}"));
                r
            }
        };
        assert_eq!(r, want, "wait_bits");
        match r {
            Timed::Done(_) | Timed::TimedOut => self.doing[me] = Doing::Nothing,
            Timed::Waiting => {
                self.blocked_on(me, Wait::Event(mask, flags), d);
                self.doing[me] = Doing::WaitBits(mask, flags, d);
                self.switch();
            }
        }
    }

    // --- the checks -----------------------------------------------------------------------

    fn chan(&self, t: usize, w: Wait) -> *const () {
        match w {
            Wait::Sem(i) => self.sems[i].chan(),
            Wait::Mutex(i) => self.mutexes[i].mutex().chan(),
            Wait::Recv => self.q.not_empty(),
            Wait::Send => self.q.not_full(),
            Wait::StreamRecv => self.sb.not_empty(),
            Wait::StreamSend => self.sb.not_full(),
            Wait::Notify(_) => self.s.notify_chan(t),
            Wait::Event(..) => self.g.chan(),
        }
    }

    fn count(&self, f: impl Fn(Wait) -> bool) -> u8 {
        (0..N).filter(|&t| matches!(self.m.task[t], Task::Blocked(w, _) if f(w))).count() as u8
    }

    /// Everything the kernel keeps against the model.
    fn check(&self) {
        let (s, m) = (&self.s, &self.m);
        let p = m.prio();
        for t in 0..N {
            let ctx = || format!("t{t} (model: {:?})", m.task[t]);
            match m.task[t] {
                Task::Ready => {
                    assert_eq!(s.state[t], State::Ready, "{}: state", ctx());
                    assert!(s.waiting_on[t].is_null(), "{}: still has a wait channel", ctx());
                    assert!(!s.timed[t], "{}: still has a deadline", ctx());
                }
                Task::Sleeping(d) => {
                    assert_eq!(s.state[t], State::Sleeping, "{}: state", ctx());
                    assert_eq!(s.wake_at[t], d, "{}: wake_at", ctx());
                    assert!(!s.timed[t], "{}: a sleep is not a timed wait", ctx());
                }
                Task::Blocked(w, d) => {
                    assert_eq!(s.state[t], State::Blocked, "{}: state", ctx());
                    assert_eq!(s.waiting_on[t], self.chan(t, w), "{}: wait channel", ctx());
                    assert_eq!(s.timed[t], d.is_some(), "{}: timed", ctx());
                    if let Some(d) = d {
                        assert_eq!(s.wake_at[t], d, "{}: wake_at", ctx());
                    }
                    if let Wait::Notify(mask) | Wait::Event(mask, _) = w {
                        assert_eq!(s.wait_mask[t], mask, "{}: wait_mask", ctx());
                    }
                }
            }
            assert_eq!(s.prio[t], p[t], "{}: priority (own {}, inherited from waiters)", ctx(), m.base[t]);
            assert_eq!(s.base_prio[t], m.base[t], "{}: own priority", ctx());
            let wants = match m.task[t] {
                Task::Blocked(Wait::Mutex(i), _) => self.mutexes[i].mutex() as *const Mutex,
                _ => null(),
            };
            assert_eq!(s.wants[t], wants, "{}: the mutex it wants", ctx());
            assert_eq!(s.notify_bits[t], m.notified[t], "{}: notification bits", ctx());
            let nw = matches!(m.task[t], Task::Blocked(Wait::Notify(_), _)) as u8;
            assert_eq!(s.notify_waiting[t], nw, "{}: notify_waiting", ctx());
        }
        unsafe {
            for i in 0..SEMS {
                assert_eq!(self.sems[i].count(), m.sem[i], "s{i}: count");
                assert_eq!(self.sems[i].waiters(), self.count(|w| w == Wait::Sem(i)), "s{i}: waiters");
            }
            for i in 0..MUTEXES {
                let mutex = self.mutexes[i].mutex();
                assert_eq!(mutex.owner(), m.owner[i].unwrap_or(NONE), "m{i}: owner");
                assert_eq!(mutex.waiters(), self.count(|w| w == Wait::Mutex(i)), "m{i}: waiters");
                let depth = m.owner[i].map_or(0, |_| 1 + m.again[i] as u16);
                assert_eq!(self.mutexes[i].depth(), depth, "m{i}: depth");
            }
            assert_eq!(self.q.len() as usize, m.queue.len(), "queue: length");
            let qw = (self.count(|w| w == Wait::Recv), self.count(|w| w == Wait::Send));
            assert_eq!(self.q.waiters(), qw, "queue: (receivers, senders)");
            assert_eq!(self.sb.len() as usize, m.stream.len(), "stream buffer: length");
            let sw = (self.count(|w| w == Wait::StreamRecv), self.count(|w| w == Wait::StreamSend));
            assert_eq!(self.sb.waiters(), sw, "stream buffer: (receivers, senders)");
            assert_eq!(self.g.bits(), m.bits, "event bits");
            assert_eq!(self.g.waiters(), self.count(|w| matches!(w, Wait::Event(..))), "event waiters");
        }
        self.check_sleepers();
        // The highest-priority Ready task runs.
        let me = s.current;
        assert!(me < N, "nobody runs");
        assert_eq!(m.task[me], Task::Ready, "t{me} runs but isn't Ready");
        assert!(!m.off[me], "t{me} runs while suspended or deleted");
        for t in 0..N {
            if m.task[t] == Task::Ready {
                assert!(p[t] <= p[me], "t{t} (priority {}) is Ready while t{me} ({}) runs", p[t], p[me]);
            }
        }
    }

    /// The sleeper list holds exactly the tasks with a deadline, soonest first, and the
    /// tick will look at it no later than the soonest deadline.
    fn check_sleepers(&self) {
        let s = &self.s;
        let mut list = vec![];
        let mut t = s.sleepers;
        while t != NONE {
            assert!(t < N && list.len() < N, "the sleeper list is broken: {list:?} then {t}");
            list.push(t);
            t = s.next_sleeper[t];
        }
        let mut with_deadline: Vec<usize> = (0..N)
            .filter(|&t| matches!(self.m.task[t], Task::Sleeping(_) | Task::Blocked(_, Some(_))))
            .collect();
        let mut sorted = list.clone();
        sorted.sort();
        with_deadline.sort();
        assert_eq!(sorted, with_deadline, "the sleeper list {list:?} against the tasks with deadlines");
        let ahead = |t: usize| s.wake_at[t].wrapping_sub(self.now) as i32;
        assert!(list.windows(2).all(|w| ahead(w[0]) <= ahead(w[1])), "the sleeper list {list:?} isn't sorted");
        if let Some(&head) = list.first() {
            let early = s.wake_at[head].wrapping_sub(s.next_wake) as i32;
            assert!(early >= 0, "next_wake {} is after the soonest deadline {}", s.next_wake, s.wake_at[head]);
        }
    }
}

fn var(k: &str) -> Option<u64> {
    std::env::var(k).ok().map(|v| v.parse().expect(k))
}

/// Steps per run: 400, or `MODEL_STEPS`.
fn steps() -> usize {
    var("MODEL_STEPS").unwrap_or(400) as usize
}

fn seeds() -> std::ops::Range<u64> {
    if let Some(one) = var("MODEL_SEED") {
        return one..one + 1;
    }
    let base = var("MODEL_SEED_BASE").unwrap_or(0);
    base..base + var("MODEL_SEEDS").unwrap_or(400)
}

#[test]
fn random_runs_match_the_model() {
    let mut all = Seen::default();
    for seed in seeds() {
        let mut w = World::new(seed);
        let log = std::cell::RefCell::new(VecDeque::new());
        let _report = Report(seed, &log);
        for _ in 0..steps() {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| w.step()));
            if let Err(e) = r {
                *log.borrow_mut() = std::mem::take(&mut w.log);
                std::panic::resume_unwind(e);
            }
        }
        let s = &w.seen;
        for k in 0..8 {
            all.blocked[k] += s.blocked[k];
        }
        all.timeouts += s.timeouts;
        all.mutex_timeouts += s.mutex_timeouts;
        all.handovers += s.handovers;
        all.lent += s.lent;
        all.chains += s.chains;
        all.switches += s.switches;
        all.dropped += s.dropped;
        all.relocks += s.relocks;
        all.cut += s.cut;
        all.suspends += s.suspends;
        all.freed += s.freed;
        all.deletes += s.deletes;
        all.creates += s.creates;
    }
    println!("{all:?}");
    // The full run must reach every case; a single replayed seed needn't.
    if seeds().count() >= 100 {
        assert!(all.blocked.iter().all(|&b| b >= 100), "too few blocked calls of some kind: {all:?}");
        let floors = [all.timeouts, all.mutex_timeouts, all.handovers, all.lent, all.chains, all.switches, all.dropped, all.relocks, all.cut, all.suspends, all.deletes, all.creates];
        // Rare: a mutex's every waiter suspended, its release, and a resume before a lock.
        assert!(all.freed >= 10, "a freed mutex is barely ever handed over by resume: {all:?}");
        assert!(floors.iter().all(|&n| n >= 50), "a case is barely reached: {all:?}");
    }
}

// --- timers ---------------------------------------------------------------------------------

/// The timer table against a sorted list: at any time, the due timers come out soonest
/// expiry first (the lowest id among equals), an auto-reload one once per period, and
/// `pop_due` then says when the next one is due.
#[test]
fn random_timer_runs_match_a_sorted_reference() {
    for seed in seeds() {
        let mut rng = Rng::new(seed ^ 0x7131_3E25);
        let mut t = Timers::<4>::new();
        // (expiry, period) of each running timer.
        let mut r: [Option<(u32, u32)>; 4] = [None; 4];
        let mut now = [0, u32::MAX - 30, i32::MAX as u32 - 30][rng.below(3) as usize];
        let log = std::cell::RefCell::new(VecDeque::new());
        let _report = Report(seed, &log);
        for _ in 0..steps() {
            let id = rng.below(4) as usize;
            match rng.below(4) {
                0 | 1 => {
                    let (at, period) = (now.wrapping_add(rng.below(10) as u32), rng.below(6) as u32);
                    log.borrow_mut().push_back(format!("now {now}: start {id} at {at} period {period}"));
                    t.start(id, at, period);
                    r[id] = Some((at, period));
                }
                2 => {
                    log.borrow_mut().push_back(format!("now {now}: stop {id}"));
                    t.stop(id);
                    r[id] = None;
                }
                _ => now = now.wrapping_add(rng.below(13) as u32),
            }
            // The daemon: everything due now, in order.
            for _ in 0..200 {
                let soonest = (0..4)
                    .filter_map(|i| r[i].map(|(at, _)| (at.wrapping_sub(now) as i32, i, at)))
                    .min();
                let want = match soonest {
                    None => Due::Idle,
                    Some((_, _, at)) if !passed(now, at) => Due::At(at),
                    Some((_, i, at)) => {
                        let period = r[i].unwrap().1;
                        r[i] = (period != 0).then(|| (at.wrapping_add(period), period));
                        Due::Run(i)
                    }
                };
                let got = t.pop_due(now);
                log.borrow_mut().push_back(format!("now {now}: pop_due -> {got:?}"));
                if log.borrow().len() > 40 {
                    log.borrow_mut().pop_front();
                }
                assert_eq!(got, want, "pop_due at {now}");
                let next = (0..4).filter_map(|i| r[i].map(|(at, _)| (at.wrapping_sub(now) as i32, at))).min();
                assert_eq!(t.next(), next.map(|(_, at)| at), "next");
                if !matches!(got, Due::Run(_)) {
                    break;
                }
            }
        }
    }
}

// --- task watchdog ---------------------------------------------------------------------------

/// The watchdog table against a plain list of (period, deadline): after random watches,
/// check-ins, unwatches and steps of time, `overdue` names the task that is latest (the lowest
/// id among equals), or none.
#[test]
fn random_watchdog_runs_match_a_plain_reference() {
    for seed in seeds() {
        let mut rng = Rng::new(seed ^ 0x3A7C_D06F);
        let mut w = Watch::<4>::new();
        let mut r: [Option<(u32, u32)>; 4] = [None; 4];
        let mut now = [0, u32::MAX - 30, i32::MAX as u32 - 30][rng.below(3) as usize];
        let log = std::cell::RefCell::new(VecDeque::new());
        let _report = Report(seed, &log);
        for _ in 0..steps() {
            let t = rng.below(4) as usize;
            let what = match rng.below(5) {
                0 => {
                    let period = 1 + rng.below(20) as u32;
                    w.watch(t, period, now);
                    r[t] = Some((period, now.wrapping_add(period)));
                    format!("watch {t} period {period}")
                }
                1 | 2 => {
                    w.check_in(t, now);
                    if let Some((period, _)) = r[t] {
                        r[t] = Some((period, now.wrapping_add(period)));
                    }
                    format!("check_in {t}")
                }
                3 => {
                    w.unwatch(t);
                    r[t] = None;
                    format!("unwatch {t}")
                }
                _ => {
                    now = now.wrapping_add(rng.below(15) as u32);
                    "tick".to_string()
                }
            };
            log.borrow_mut().push_back(format!("now {now}: {what}"));
            if log.borrow().len() > 40 {
                log.borrow_mut().pop_front();
            }
            let want = (0..4)
                .filter_map(|i| {
                    let (_, d) = r[i]?;
                    let late = now.wrapping_sub(d) as i32;
                    (late > 0).then_some((std::cmp::Reverse(late), i, d))
                })
                .min()
                .map(|(_, i, d)| (i, d));
            assert_eq!(w.overdue(now), want, "overdue at {now}");
            for i in 0..4 {
                assert_eq!(w.watched(i), r[i].is_some(), "watched({i})");
            }
        }
    }
}
