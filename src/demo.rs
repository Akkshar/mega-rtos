//! The demo: six tasks exercising priorities, sleep, a mutex, a message queue, a
//! software timer and the interrupt-driven UART (whose writers wait on a notification).
//!
//! | id | task     | prio | does                                                   |
//! |----|----------|------|--------------------------------------------------------|
//! | 0  | idle     | 0    | sleeps the CPU when nothing else is Ready              |
//! | 1  | report   | 1    | once a second: CPU load, switches, interrupts, stacks  |
//! | 2  | timers   | 2    | the timer daemon: `blink` toggles the LED every 250 ms |
//! | 3  | consumer | 2    | receives EVENTS: checks the order, times the wake-up   |
//! | 4  | producer | 3    | every 100 ms sends a timestamped event; once a second  |
//! |    |          |      | a burst of BURST instead, more than EVENTS holds       |
//! | 5  | shell    | 2    | receives keys from the UART's queue: `t` prints `top`  |
//!
//! `report`, `consumer` and `shell` all print, so the UART sits behind SERIAL_LOCK, a
//! mutex: while `consumer` or `shell` (priority 2) waits for it, `report` (priority 1)
//! runs at priority 2. The line formats are parsed by `tools/hil.py`; keep them in sync.

use crate::sched::{self, Queue, State, TASKS};
use crate::timers::{self, Timer};
use crate::{led::Led, tick, uart, uart::Uart0};

static BLINK: Timer = Timer::new(0, blink);
use arduino_hal::prelude::*;
use ufmt::{uDisplay, uWrite, uwrite, uwriteln, Formatter};

const NAMES: [&str; TASKS] = ["idle", "report", "timers", "consumer", "producer", "shell"];

// Only `blink` uses the LED; the UART stays here, shared through SERIAL_LOCK.
static mut LED: Option<Led> = None;
static mut SERIAL: Option<Uart0> = None;
static SERIAL_LOCK: sched::Mutex = sched::Mutex::new();

/// What `producer` sends `consumer`: a sequence number, so `consumer` can tell if one
/// went missing or came out of order, and, for a single event, when it was sent.
#[derive(Clone, Copy)]
struct Event {
    seq: u32,
    /// None for the events of a burst: they wait in the queue behind each other, so
    /// their delay says nothing about how fast `consumer` wakes up.
    sent_at: Option<tick::Stamp>,
}

/// From `producer` to `consumer`.
static EVENTS: Queue<Event, SLOTS> = Queue::new();
const SLOTS: usize = 4;
/// Once a second `producer` sends this many events at once, two more than EVENTS holds,
/// so it has to wait for room twice and `consumer` runs in between. If `send` didn't
/// wait, events would go missing or come out of order, and `consumer` counts those.
const BURST: u32 = SLOTS as u32 + 2;

/// SAFETY: call once, before interrupts are enabled.
pub unsafe fn spawn(led: Led, serial: Uart0) {
    unsafe {
        LED = Some(led);
        SERIAL = Some(serial);
        sched::spawn(sched::IDLE, 0, sched::idle);
        sched::spawn(1, 1, report);
        timers::spawn(2, 2);
        // At 250 ms, 500 ms, ...: the timeline `producer` uses, so the LED and the
        // events keep their phase to each other.
        BLINK.start_at(250, 250);
        sched::spawn(3, 2, consumer);
        sched::spawn(4, 3, producer);
        sched::spawn(5, 2, shell);
    }
}

/// Runs `f` with exclusive access to the UART.
fn with_serial(f: impl FnOnce(&mut Uart0)) {
    SERIAL_LOCK.lock();
    // SAFETY: holding SERIAL_LOCK means no other task is inside this function.
    f(unsafe { (*&raw mut SERIAL).as_mut() }.unwrap());
    SERIAL_LOCK.unlock();
}

/// The blink timer's callback, in the timer daemon. Until the daemon, `blink` was a task
/// of its own that slept until each 250 ms mark: a 320 B stack to toggle a pin.
fn blink() {
    // SAFETY: only this callback touches LED once the scheduler runs, and callbacks run
    // one at a time.
    unsafe { (*&raw mut LED).as_mut() }.unwrap().toggle();
}

extern "C" fn producer() -> ! {
    // Deadlines count from boot, as the blink timer's do, so this and the timer daemon
    // wake on the same tick every 500 ms. The daemon shares `consumer`'s priority and
    // comes first in `pick`'s scan, so on those ticks `consumer` also waits for the
    // daemon to run `blink`: the demo's worst wake latency. Counting from each task's start instead made that
    // happen or not by accident, depending on whether a tick boundary fell between the
    // two tasks' first runs.
    let mut deadline: u32 = 0;
    let mut seq: u32 = 0;
    let mut period: u8 = 0;
    loop {
        deadline = deadline.wrapping_add(100);
        sched::sleep_until(deadline);
        period += 1;
        if period < 10 {
            EVENTS.send(Event { seq, sent_at: Some(tick::stamp()) });
            seq = seq.wrapping_add(1);
            continue;
        }
        // The burst. `consumer` has emptied the queue since the last event, so the first
        // SLOTS sends go straight in and the next one waits. `consumer` (priority 2) then
        // gets the CPU, and its first `receive` wakes this task (priority 3), which takes
        // the CPU straight back to send it. The last one waits the same way.
        period = 0;
        for _ in 0..BURST {
            EVENTS.send(Event { seq, sent_at: None });
            seq = seq.wrapping_add(1);
        }
    }
}

extern "C" fn consumer() -> ! {
    let mut events: u32 = 0;
    let mut expected: u32 = 0;
    let (mut in_bursts, mut out_of_sequence) = (0u32, 0u32);
    let (mut latency, mut worst) = (0, 0);
    loop {
        let event = EVENTS.receive();
        match event.sent_at {
            Some(sent) => {
                latency = tick::elapsed_us(sent);
                worst = worst.max(latency);
            }
            None => in_bursts += 1,
        }
        if event.seq != expected {
            out_of_sequence += 1;
        }
        expected = event.seq.wrapping_add(1);
        events += 1;
        if events % 10 == 0 {
            with_serial(|s| {
                uwriteln!(
                    s,
                    "  event {}: woke {} us after send (worst {} us), {} in bursts, {} out of sequence",
                    events,
                    latency,
                    worst,
                    in_bursts,
                    out_of_sequence
                )
                .unwrap_infallible()
            });
        }
    }
}

/// A share of the CPU in hundredths of a percent: `counts` of 4 µs out of `ms`.
fn hundredths(counts: u32, ms: u32) -> Pct {
    // 4 µs per count, 1000 µs per ms, 10 000 hundredths: counts · 40 / ms. That product
    // overflows 32 bits after 7 minutes at 100 %, and `top` can cover any stretch of time,
    // so split it into quotient and remainder (64-bit division would add 2.8 KB of code).
    let ms = ms.max(1);
    Pct(counts / ms * 40 + counts % ms * 40 / ms)
}

/// Hundredths of a percent, shown as "12.34".
struct Pct(u32);

impl uDisplay for Pct {
    fn fmt<W: uWrite + ?Sized>(&self, f: &mut Formatter<'_, W>) -> Result<(), W::Error> {
        let frac = self.0 % 100;
        uwrite!(f, "{}.{}{}", self.0 / 100, frac / 10, frac % 10)
    }
}

/// CPU counts of every task but idle, summed (wrapping, so differences still work).
fn busy_counts() -> u32 {
    let cpu = sched::cpu_counts();
    cpu[1..].iter().fold(0u32, |sum, &c| sum.wrapping_add(c))
}

extern "C" fn report() -> ! {
    let mut deadline = tick::now();
    let mut last_t = deadline;
    let mut last_busy = busy_counts();
    let mut last_switches = sched::switches();
    let mut last_ticks = tick::interrupts();
    let mut last_uart = uart::interrupts();
    loop {
        deadline = deadline.wrapping_add(1000);
        sched::sleep_until(deadline);
        let t = tick::now();
        let busy = busy_counts();
        let switches = sched::switches();
        let ticks = tick::interrupts();
        let uart_irqs = uart::interrupts();
        with_serial(|s| {
            uwriteln!(
                s,
                "t={} ms  busy {}%  switches/s={}  ticks/s={}  uart irq/s={}  stack: idle {} report {} timers {} consumer {} producer {} shell {} B",
                t,
                hundredths(busy.wrapping_sub(last_busy), t.wrapping_sub(last_t)),
                switches.wrapping_sub(last_switches),
                ticks.wrapping_sub(last_ticks),
                uart_irqs.wrapping_sub(last_uart),
                sched::stack_used(0),
                sched::stack_used(1),
                sched::stack_used(2),
                sched::stack_used(3),
                sched::stack_used(4),
                sched::stack_used(5)
            )
            .unwrap_infallible()
        });
        last_t = t;
        last_busy = busy;
        last_switches = switches;
        last_ticks = ticks;
        last_uart = uart_irqs;
    }
}

/// Waits for keys on the serial port. `t` prints a `top`-style table: every task's
/// priority, state, share of the CPU since the last `t` (or since boot) and deepest
/// stack use.
extern "C" fn shell() -> ! {
    let mut last_t = tick::now();
    let mut last_cpu = sched::cpu_counts();
    let mut worst = 0;
    loop {
        let key = uart::read_byte();
        // From the receive interrupt that woke us to here: the interrupt only asks for
        // the switch (INT6), so if that ever stopped working this would jump to the next
        // tick that happens to switch, up to 100 ms later. None if the key was waiting.
        let woke = uart::take_rx_wake().map(tick::elapsed_us);
        match key {
            b't' => {
                let t = tick::now();
                let cpu = sched::cpu_counts();
                let ms = t.wrapping_sub(last_t);
                with_serial(|s| top(s, t, ms, &cpu, &last_cpu));
                last_t = t;
                last_cpu = cpu;
                if let Some(us) = woke {
                    worst = worst.max(us);
                    with_serial(|s| {
                        uwriteln!(s, "key: shell ran {} us after the receive interrupt (worst {} us)", us, worst)
                            .unwrap_infallible()
                    });
                }
                // hil.py sends `t` with spaces behind it, more than the receive queue
                // holds while this task prints: the rest must be dropped, not waited for.
                let (bytes, dropped) = uart::rx_counts();
                with_serial(|s| {
                    uwriteln!(s, "rx: {} bytes, {} dropped (queue full)", bytes, dropped).unwrap_infallible()
                });
            }
            b' ' | b'\r' | b'\n' => {}
            _ => with_serial(|s| uwriteln!(s, "keys: t = top, h = help").unwrap_infallible()),
        }
    }
}

fn top(s: &mut Uart0, t: u32, ms: u32, cpu: &[u32; TASKS], last: &[u32; TASKS]) {
    uwriteln!(s, "top: t={} ms, CPU over the last {} ms", t, ms).unwrap_infallible();
    uwriteln!(s, " id task      prio state       cpu %  stack").unwrap_infallible();
    let running = sched::current();
    for id in 0..TASKS {
        let (prio, state) = sched::task_info(id);
        let state = match state {
            _ if id == running => "running",
            State::Ready => "ready",
            State::Sleeping => "sleeping",
            State::Blocked => "blocked",
        };
        let pct = hundredths(cpu[id].wrapping_sub(last[id]), ms);
        let stack = sched::stack_used(id) as u32;
        uwrite!(s, "  {} ", id).unwrap_infallible();
        left(s, NAMES[id], 10);
        uwrite!(s, "{} ", prio).unwrap_infallible();
        left(s, state, 9);
        spaces(s, 6 - digits(pct.0 / 100));
        uwrite!(s, "{}", pct).unwrap_infallible();
        spaces(s, 5 - digits(stack));
        uwriteln!(s, "{} B", stack).unwrap_infallible();
    }
}

fn digits(mut n: u32) -> usize {
    let mut d = 1;
    while n >= 10 {
        n /= 10;
        d += 1;
    }
    d
}

fn spaces(s: &mut Uart0, n: usize) {
    for _ in 0..n {
        s.write_byte(b' ');
    }
}

/// `text`, padded with spaces to `width` columns.
fn left(s: &mut Uart0, text: &str, width: usize) {
    s.write_str(text).unwrap_infallible();
    spaces(s, width.saturating_sub(text.len()));
}
