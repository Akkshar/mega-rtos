//! The `pid` build's control loop (`src/pid.rs`): a simulated plant, a PID controller and the
//! pattern of bursts that delays it, in integer maths. None of it is scheduling; it lives in
//! this crate so that the PC runs the very code the board runs, and can say what the board
//! should print.
//!
//! The plant is two lags in series, like a heater element warming the sensor that reads it.
//! Each millisecond the element moves an eighth of the way to the drive (an 8 ms time constant)
//! and the sensor a thirty-second of the way to the element (32 ms): powers of two, so a step
//! is two shifts instead of two 32-bit divisions, which the AVR, having no divide
//! instruction, does in a software loop.
//! The plant moves only when someone looks: [`World::advance_to`] catches it up to the
//! present a millisecond at a time, holding the drive where the controller last set it. That
//! is all a real plant does between samples, so the board needs no task to simulate it.

/// Counts per unit. The setpoint steps between 0 and 1 000 units.
pub const UNIT: i32 = 1024;
/// The setpoint's high level, in counts.
pub const HIGH: i32 = 1000 * UNIT;
/// The setpoint flips between 0 and [`HIGH`] every `FLIP` ms.
pub const FLIP: u32 = 250;
/// The controller's period, ms.
pub const PERIOD: u32 = 10;
/// Proportional gain: counts of drive per count of error.
const KP: i32 = 4;
/// Integral gain, per second.
const KI: i32 = 80;
/// Derivative gain, in ms; it acts on the sensor rather than the error, so a setpoint step
/// doesn't kick it.
const KD: i32 = 20;
/// The drive's limit, in counts. It keeps every product inside an i32; the loop never gets
/// near it (`the_drive_stays_far_from_its_limit`).
pub const DRIVE_MAX: i32 = 20_000 * UNIT;

/// The setpoint `t` ms into a round.
pub fn setpoint(t: u32) -> i32 {
    if (t / FLIP) % 2 == 0 { HIGH } else { 0 }
}

/// The plant, and the error it has shown so far.
pub struct World {
    element: i32,
    sensor: i32,
    drive: i32,
    /// Milliseconds since the round began.
    t: u32,
    /// The sum over those milliseconds of |setpoint - sensor|, in counts.
    error: u64,
    /// The largest drive asked for, in counts.
    pub drive_peak: i32,
}

impl World {
    pub const fn new() -> Self {
        World { element: 0, sensor: 0, drive: 0, t: 0, error: 0, drive_peak: 0 }
    }

    /// Moves the plant on to `t` ms into the round, one millisecond at a time, with the drive
    /// held where it was last set.
    pub fn advance_to(&mut self, t: u32) {
        while self.t < t {
            self.element += (self.drive - self.element) >> 3;
            self.sensor += (self.element - self.sensor) >> 5;
            self.error += (setpoint(self.t) - self.sensor).unsigned_abs() as u64;
            self.t += 1;
        }
    }

    pub fn sensor(&self) -> i32 {
        self.sensor
    }

    pub fn drive(&mut self, u: i32) {
        self.drive = u;
        self.drive_peak = self.drive_peak.max(u.abs());
    }

    /// The mean |error| so far, in tenths of a unit.
    pub fn mean_error(&self) -> u32 {
        (self.error * 10 / (self.t.max(1) as u64 * UNIT as u64)) as u32
    }
}

/// A PID controller with the gains above.
pub struct Pid {
    integral: i32,
    last: Option<i32>,
}

impl Pid {
    pub const fn new() -> Self {
        Pid { integral: 0, last: None }
    }

    /// The drive for sensor reading `y` against setpoint `sp`, `dt` ms after the last call.
    pub fn update(&mut self, sp: i32, y: i32, dt: u32) -> i32 {
        let e = sp - y;
        let dt = dt.max(1) as i32;
        self.integral += KI * e / 1000 * dt;
        let d = match self.last {
            Some(last) => KD * (y - last) / dt,
            None => 0,
        };
        self.last = Some(y);
        (KP * e + self.integral - d).clamp(-DRIVE_MAX, DRIVE_MAX)
    }
}

/// One round's controller: catches the plant up at each sample, reads it and sets the drive.
pub struct Loop {
    world: World,
    pid: Pid,
    /// Whether the PID gets the time since the last sample, or assumes [`PERIOD`].
    measured: bool,
    last: Option<u32>,
}

impl Loop {
    pub const fn new(measured: bool) -> Self {
        Loop { world: World::new(), pid: Pid::new(), measured, last: None }
    }

    /// Runs the controller `t` ms into the round.
    pub fn sample(&mut self, t: u32) {
        self.world.advance_to(t);
        let dt = match self.last {
            Some(last) if self.measured => t - last,
            _ => PERIOD,
        };
        self.last = Some(t);
        let u = self.pid.update(setpoint(t), self.world.sensor(), dt);
        self.world.drive(u);
    }

    /// Ends the round at `t` ms, and returns its mean |error| in tenths of a unit.
    pub fn finish(&mut self, t: u32) -> u32 {
        self.world.advance_to(t);
        self.world.mean_error()
    }

    pub fn drive_peak(&self) -> i32 {
        self.world.drive_peak
    }
}

/// The task that delays the controller: after a gap of 2 to 12 ms it keeps the CPU busy for
/// 1 to 8 ms, again and again, from a fixed seed, so every round meets the same bursts.
pub struct Bursts(u32);

impl Bursts {
    pub const fn new() -> Self {
        Bursts(0x2545_f491)
    }

    /// The next burst: (the gap before it, its length), in ms.
    pub fn next(&mut self) -> (u32, u32) {
        // xorshift32
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        (2 + x % 11, 1 + (x >> 16) % 8)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    const ROUND: u32 = 4000;

    /// The busy spans `[from, to)` the bursts task makes in a round, as `src/pid.rs` runs it.
    fn bursts() -> Vec<(u32, u32)> {
        let mut b = Bursts::new();
        let mut spans = Vec::new();
        let mut t = 0;
        loop {
            let (gap, len) = b.next();
            t += gap;
            if t >= ROUND {
                return spans;
            }
            spans.push((t, t + len));
            t += len;
        }
    }

    /// A round on the PC: what the board should print for it. A controller below the bursts
    /// starts a period late by however long the burst it lands in has left to run.
    fn round(below: bool, measured: bool) -> (u32, u32, i32) {
        let spans = bursts();
        let mut lp = Loop::new(measured);
        let mut late = 0;
        for k in 0..ROUND / PERIOD {
            let release = k * PERIOD;
            let start = match spans.iter().find(|&&(from, to)| from <= release && release < to) {
                Some(&(_, to)) if below => to,
                _ => release,
            };
            late += (start != release) as u32;
            lp.sample(start);
        }
        (lp.finish(ROUND), late, lp.drive_peak())
    }

    #[test]
    fn with_the_drive_held_the_sensor_settles_on_it() {
        let mut w = World::new();
        w.drive(HIGH);
        w.advance_to(1000);
        assert!((w.sensor() - HIGH).abs() < UNIT, "{}", w.sensor());
    }

    #[test]
    fn the_sensor_lags_the_element() {
        let mut w = World::new();
        w.drive(HIGH);
        w.advance_to(8);
        // After one element time constant, the element is well on its way; the sensor, a
        // lag behind it, has hardly moved.
        assert!(w.element > HIGH / 2 && w.sensor() < HIGH / 10, "{} {}", w.element, w.sensor());
    }

    #[test]
    fn alone_the_loop_follows_the_setpoint() {
        let mut lp = Loop::new(false);
        for k in 0..ROUND / PERIOD {
            lp.sample(k * PERIOD);
            // A few periods before each flip, the sensor is close to the setpoint.
            if (k * PERIOD) % FLIP == FLIP - PERIOD {
                let off = (lp.world.sensor() - setpoint(k * PERIOD)).abs();
                assert!(off < 5 * UNIT, "{} units off at {} ms", off / UNIT, k * PERIOD);
            }
        }
    }

    #[test]
    fn the_drive_stays_far_from_its_limit() {
        for (below, measured) in [(false, false), (true, false), (true, true)] {
            let (_, _, peak) = round(below, measured);
            assert!(peak < DRIVE_MAX / 2, "{}", peak);
        }
    }

    #[test]
    fn bursts_cover_about_a_third_of_the_time() {
        let spans = bursts();
        let busy: u32 = spans.iter().map(|&(from, to)| to - from).sum();
        assert!(busy * 100 / ROUND > 20 && busy * 100 / ROUND < 50, "{}", busy);
        assert!(spans.iter().all(|&(from, to)| (1..=8).contains(&(to - from))));
        assert!(spans.windows(2).all(|w| (2..=12).contains(&(w[1].0 - w[0].1))));
    }

    /// The rounds `src/pid.rs` runs on the board below the bursts, against the one without
    /// them. (With the controller above the bursts, every start is on time: the board's round
    /// 4 must come out exactly as round 1.) `tools/hil.py` checks the same relations.
    #[test]
    fn late_starts_cost_error_that_timing_each_step_doesnt_win_back() {
        let alone = round(false, false);
        let below = round(true, false);
        let measured = round(true, true);
        std::println!("alone {:?}, below {:?}, below + measured {:?}", alone, below, measured);
        assert_eq!(alone.1, 0);
        assert!(below.1 > 0 && below.1 == measured.1);
        // Late starts cost error...
        assert!(below.0 * 100 >= alone.0 * 115, "{} vs {}", below.0, alone.0);
        // ...and timing each step doesn't win it back: the damage is the drive coming late,
        // not a wrong step size.
        assert!(measured.0 * 100 >= alone.0 * 110, "{} vs {}", measured.0, alone.0);
        // What the board must print: tools/hil.py's PID_EXPECTED holds the same numbers.
        assert_eq!((alone.0, alone.1), (435, 0));
        assert_eq!((below.0, below.1), (594, 161));
        assert_eq!((measured.0, measured.1), (609, 161));
    }
}
