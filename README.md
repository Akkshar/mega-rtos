# mega-rtos

A small preemptive RTOS for the Arduino Mega 2560 (ATmega2560, 16 MHz, 8 KB SRAM), written in Rust,
with its timing measured on a logic analyser. It's a learning project: each milestone below teaches
one layer, from register-level drivers down to a hand-written context switch.

## Toolchain (installed 2026-11-17)

| Piece | Where |
|---|---|
| Rust `nightly-2026-10-31` + `rust-src` | pinned in `rust-toolchain.toml` (AVR needs `build-std`) |
| `avr-gcc` 7.3 (linker) + `avrdude` 8.0 | Arduino CLI core `arduino:avr` → `%LOCALAPPDATA%\Arduino15\packages\arduino\tools\…\bin`, on the user PATH |
| `ravedude` 0.2.2 | `cargo install ravedude --locked`; flashes the board and opens the serial console |

Based on `Rahix/avr-hal-template` @637b873, with `arduino-hal` pinned to the same rev.

```bash
cargo build --release      # build only
cargo run --release        # build, flash over USB, open the serial console at 57600 baud
avr-size -C --mcu=atmega2560 target/avr-none/release/mega-rtos.elf
```

Without an interactive terminal (ravedude's console needs one), flash the ELF with avrdude directly:
`avrdude -patmega2560 -cwiring -PCOM3 -b115200 -D -Uflash:w:target/avr-none/release/mega-rtos.elf:e`.
The deskled status board (`../deskled`) uses the same Mega: its scheduled task `deskled` is
disabled while this project owns the board.

If `ravedude` can't find the board, set `port = "COMx"` in `Ravedude.toml`. Clone Megas with a
CH340 USB chip need the CH340 driver (Windows Update usually installs it the first time you plug one in).

## Roadmap

Each milestone ends with a number you measured, not just "it works".

- [x] **M0: toolchain.** Blink D13 + print over serial using `arduino-hal`. *(2030 B flash, 33 B RAM;
  flashed and verified on the CH340 clone 2026-11-29: "toolchain OK", then a tick every 500 ms)*
- [x] **M1: your own drivers.** Drop `arduino-hal` for GPIO and UART: write the registers yourself
  through the PAC (`arduino_hal::pac`, i.e. `avr-device`). Work out UBRR from the datasheet
  (`UBRR = F_CPU / (8 · baud) − 1` with U2X) and check the baud error.
  *Learn:* how to read a datasheet, memory-mapped I/O, `volatile`.
  *Done 2026-11-29* (`src/led.rs`, `src/uart.rs`): UBRR0 = 34 → 57 142 baud, **−0.79 %** vs 57 600
  (inside the ~±2 % a UART tolerates); the LED toggles with one store to PINB (a 1 in PINx flips
  PORTx). 2506 B flash, 69 B RAM. `arduino_hal` still supplies the entry point, the peripheral
  singletons and `delay_ms`. Not yet checked on the analyser: the real bit time on TX.
- [x] **M2: timebase.** Timer1 in CTC mode at 1 kHz (prescaler 64 → OCR1A = 249), an ISR that
  increments a tick counter and toggles D22. Measure period and jitter on the analyser.
  *Learn:* interrupts, critical sections (a `u32` tick isn't atomic on an 8-bit CPU), ISR latency.
  Reference: avr-hal's `examples/arduino-uno/src/bin/uno-millis.rs`.
  *Code done 2026-11-29* (`src/tick.rs`; `delay_ms` gone, fixed-step deadlines): 2596 B flash, 71 B RAM.
  Serial check against the laptop's clock over 31.75 s: the board counted 31 500 ms, so its clock runs
  **≈ −0.80 % (−7 950 ppm)**, i.e. ~15.87 MHz. That's a ceramic resonator, not a crystal.
  Since M6, Timer1 also toggles D11 in hardware for the ISR-latency measurement.
  *Measured on the analyser 2026-12-07* (4 MHz, 2 s, 1 984 ticks): the tick period is **1 008.11 µs**
  on both D11 (hardware) and D22 (ISR). The hardware edges vary only by the analyser's 0.25 µs sample
  step; the ISR's by 0.75 µs peak to peak (1 007.75–1 008.50 µs, σ 0.12 µs). Against the analyser's
  crystal the Mega's clock is **15.871 MHz (−0.80 %)**, agreeing with the serial check.
- [x] **M3: context switch (cooperative).** Two tasks, each with its own stack (~256 B), and a
  `yield_now()` that saves r0–r31 + SREG, swaps SP, and restores.
  *Learn:* the AVR calling convention (call-saved r2–r17, r28–r29), naked functions + `naked_asm!`
  (AVR asm needs `#![feature(asm_experimental_arch)]`). **Gotcha:** the ATmega2560 has a 17-bit PC,
  so calls and interrupts push **3** return-address bytes, not 2, and EIND matters for `eicall`/`eijmp`.
  *Code done 2026-11-29* (`src/sched.rs`): a naked `yield_now` saves a 38-byte frame (3-byte return
  address, r0, SREG, r1–r31, RAMPZ, EIND), and `spawn` builds a fake one so the first switch "returns"
  into the task. Checked in the disassembly: AVR function pointers are **word** addresses (`blink` at
  byte 0x06B6 is passed as 0x035B). Superseded by M4/M5 in the same files before it was flashed.
  *Ran on the board 2026-12-07*: the `bench` build's two tasks do nothing but `yield_now()` to each
  other (cost under M6).
- [x] **M4: preemption.** Switch tasks from the Timer1 ISR: round-robin first, then fixed priorities.
  Write the running task's ID to PORTA (D23–D25) so the analyser shows a scheduler timeline.
  *Code done 2026-11-29*: the Timer1 vector is our own naked `__vector_17` = `call preempt; reti`, and
  `preempt` saves the same frame as `yield_now`, so either path can resume a task the other suspended.
  A preempted task resumes into that `reti`, which turns interrupts back on (FreeRTOS's AVR trick).
  Verified: vector 17 jumps to it, and `preempt` pushes and pops 35 registers each. Priorities moved
  to M5, because they need tasks that can actually sleep.
  *Ran on the board 2026-12-07*: the D23–D25 timeline shows every demo task at its expected rate (M6).
- [x] **M5: primitives.** `sleep(ticks)`, a semaphore/mutex, and an idle task that uses sleep mode.
  *Code done 2026-11-29*: fixed priorities (highest Ready task runs, equal priorities share 5 ms
  slices), task states Ready/Sleeping/Blocked, `sleep_until`, a counting `Semaphore` (used as a lock
  for the UART), and an idle task that executes `sleep` and counts idle ticks for a CPU-load figure.
  State changes and the following yield happen inside one `interrupt::free`: the saved SREG has I
  clear, so a woken task is still inside its critical section. Demo in `src/demo.rs` (see its table).
  7456 B flash, 1555 B RAM.
  *Ran on the board 2026-12-07* (`tools/hil.py --mode demo`, 7 s): all 6 checks pass. CPU busy
  2.5 %, 37 switches/s, the consumer wakes **80 µs** after each give (the same on every event: the
  higher-priority producer finishes and sleeps first, then one switch; 156 µs before the M6 `pick()`
  fixes), deepest stack 173 of 256 B (`report`; its high-water mark depends on where a tick happens to
  interrupt it, so it varies by a few dozen bytes between runs).
- [x] **M6: measure and write up.** Context-switch time (cycles), ISR entry latency, tick jitter,
  cooperative vs preemptive. Put the numbers and analyser screenshots in this README.
  *Tools*: `--features bench` (cooperative switch cost in cycles via Timer3), `--features bench-detail`
  (also stamps Timer3 inside `next_task` and `pick`), `--features bench-preempt` (two tasks that never
  yield, for the analyser), D11 driven by Timer1 hardware for ISR latency, `tools/la.py` and
  `tools/hil.py` (see below). *Measured 2026-12-07*:

  | What | Result |
  |---|---|
  | Cooperative switch: one `yield_now()` round trip (two switches plus the other task's loop), Timer3 cycle counter, 64 000 rounds | min **676** cycles, avg 692 → about **338 cycles = 21.1 µs per switch** at 16 MHz (first version: 1 464 cycles, 730 per switch, 45.7 µs; see below) |
  | Preemptive switch: D11 compare-match edge → the next task's own code running (D25), analyser at 12 MHz, 99 switches | min 34.83, median **35.08**, max 35.5 µs → about **557 cycles** at the measured 15.87 MHz |
  | A tick interrupt landing inside a cooperative round | about 380 cycles extra (the max, 1 056) |
  | ISR latency: D11 compare-match edge → D22 toggled in the handler | demo: min 9.5, median **10.0**, max 10.25 µs (about 150–163 cycles); `bench-preempt`: 8.83–9.0 µs |
  | Tick jitter | D11 (hardware): within one analyser sample (0.083 µs at 12 MHz); D22 (ISR): 0.75 µs peak to peak in the demo |
  | Demo task timeline, 2 s on D23–D25 | idle 97.3 %; `report` 2 runs, `blink` 8, `consumer` 20, `producer` 20; 37.1 switches/s |
  | Demo: tick → woken `producer` chosen (ID on D23–D25), 20 wakes | min 38.25, median **38.5**, max 42.5 µs |

  The handler's toggle comes after `preempt` saves the whole 38-byte frame, which is about 77 of the
  ~160 latency cycles.

  **Cooperative vs preemptive.** In the `bench-preempt` build two tasks of equal priority spin
  without yielding, so only the end of a 5 ms slice can switch them. Each task drives D25 from its own
  loop (`sbi`/`cbi` + `rjmp`, 4 cycles), so a D25 edge marks the moment the next task's code is
  running again, not just when the scheduler picked it (the scheduler still shows its choice on
  D23–D24). Idle plus two tasks, as in the cooperative benchmark, so `pick()` does the same work:

  ![One preemptive switch on the analyser: D11 edge, D22 toggle 8.9 µs later, task ID change at 26.4 µs, the next task running at 34.9 µs](docs/img/preempt-switch.png)

  | D11 tick edge → (median of 99) | µs | cycles at 15.87 MHz |
  |---|---|---|
  | D22: the ISR is running Rust code (`on_tick`) | 8.92 | 142 |
  | D23–D24: `next_task` has picked the other task | 26.42 | 419 |
  | D25: the other task's own code is running | **35.08** | **557** |

  A preemptive switch costs about 220 cycles more than a cooperative one (557 vs 338). About 25 of
  them are getting in and out of an interrupt: the 5-cycle interrupt response (the CPU finishes the
  current instruction and pushes a 3-byte PC), the vector's `jmp`, the `reti`, and one more call level
  (`preempt` → `on_tick` → `next_task`). The other ~190 are `on_tick`'s bookkeeping: count the tick (a
  `u32`, inside a critical section), toggle D22, check every task for an expired sleep, and count down
  the slice. 40 of those cycles are spent saving and restoring ten callee-saved registers that
  `preempt` has already saved. The demo's handler is heavier: it saves 16 registers there, because its
  tasks really sleep and its wake-up scan compares a `u32` deadline per task (in the bench builds no
  task ever sleeps, and LTO folds most of that scan away). That, plus waking the CPU from idle sleep
  (5 cycles), is why the demo's ISR latency is ~1 µs longer, and why choosing a woken task takes
  38.5 µs in the 5-task demo against 26.4 µs here:

  ![The demo on the analyser: a tick wakes producer (ID 4), which gives the semaphore and sleeps; consumer (ID 3) runs; then idle (ID 0)](docs/img/demo-producer-consumer.png)

  *The demo around one tick: `producer` (ID 4 = D25) is chosen 38.5 µs after the D11 edge, gives the
  semaphore and sleeps, `consumer` (ID 3 = D23 + D24) runs, then the CPU goes back to idle (ID 0).
  Both figures are [webla](https://github.com/Akkshar/webla) screenshots of the sigrok captures, cut
  to one tick.*

  **Where the cooperative switch time went.** The assembly part of a switch is fixed: `call` 5 cycles
  (the 2560's PC is 3 bytes), save 77, `call`/`ret` into `next_task` 10, restore 75, `ret` 5:
  **172 cycles**. Everything else was `next_task`, and `bench-detail` showed it took 502 cycles,
  **416 of them in `pick()`**, which only scans 3 tasks. The AVR has no divide instruction, and
  `(first + i) % TASKS` compiled to a call to the 32-bit software multiply `__mulsi3` on every pass.
  Wrapping the index by hand fixed that. Then `pick()` became two plain range loops (from just after
  the current task to the end, then from 0), which lets the compiler see every index is in bounds and
  drop the bounds checks; it starts from idle (the only priority-0 task, which `spawn` asserts)
  instead of tracking a "found" flag; and two `assert_unchecked` hints remove the last bounds checks
  in `next_task`:

  | | first version | index wrapped by hand | range loops, no bounds checks |
  |---|---|---|---|
  | `pick()` (with the timer stamps) | 416 cycles | 135 | 90 |
  | `next_task` (with the timer stamps) | 502 | 215 | 165 |
  | round trip, plain `bench` | 1 464 | 802 | **676** |
  | per switch | 730 cycles, 45.7 µs | ≈ 400 cycles, 25.1 µs | **≈ 338 cycles, 21.1 µs** |
  | demo: wake after a semaphore give | 156 µs | 88 µs | 80 µs |

  Tried and dropped: `u8` instead of `usize` indices in `pick()`. LLVM switched to pointer walking,
  needed more registers and produced 9 more instruction words, so smaller types aren't automatically
  faster on an 8-bit CPU; check the disassembly. Also tried for `on_tick`'s saved registers: reading
  the running task's priority once before the wake-up loop (bench 10 → 5 saved registers, but demo
  16 → 18) and moving the loop out of line (the loop itself still needed 14 in the demo). The
  registers belong to the per-tick scan, so the fix is to not scan on every tick.
  Sizes now: demo 7 394 B flash / 1 555 B RAM, `bench` 5 270 / 944, `bench-preempt` 4 578 / 871.

  **Ideas for later:** keep the earliest wake-up time and only scan the sleeping tasks when it has
  come (FreeRTOS's `xNextTaskUnblockTime`), so most ticks skip the scan and its register cost; and
  let `yield_now()` skip saving the call-clobbered registers, which the compiler already assumes a
  call destroys (needs a marker in the frame so `restore` knows which kind it is popping).
- [ ] **M7: hardware-in-the-loop CI.** A self-hosted runner on the machine the Mega is plugged into
  flashes it, runs the benchmark and the demo, and checks the serial output (later: analyser timings too).
  *Workflows*: `.github/workflows/build.yml` (GitHub-hosted, on every push: all builds + tool tests)
  and `hil.yml` (self-hosted runner labelled `mega2560`: flash, run, check, upload the logs).
  *Runner registered 2026-11-29*: the Mega is plugged into the laptop (not the Pi, as first
  planned), so the runner runs there as the logged-in user, which gives it cargo, avr-gcc, avrdude,
  uv and Git Bash. `hil.yml` stays manual (Actions → hil → Run workflow): the laptop also runs the
  PREEMPT_RT study's analyser captures, and although `hil.py` refuses to flash during one (exit 3),
  the job's `cargo build` would still load the CPU first.

## Measuring (M6) and testing (M7)

| Analyser channel (silkscreen) | Mega pin | Signal |
|---|---|---|
| D5 (CH6) | D11 (OC1A) | Timer1 toggles it **in hardware** at every tick |
| D1 (CH2) | D22 | the tick ISR toggles it in software |
| D2–D4 (CH3–CH5) | D23–D25 | running task ID, bits 0–2 (`bench-preempt`: D23–D24 only; D25 is set by the running task itself) |

D0 (CH1) and the analyser's GND lead stay on the Raspberry Pi for the PREEMPT_RT study, so nothing
moves on the Pi's header. The Mega shares ground with the analyser through the laptop's USB.

```bash
# Firmware images (demo, and the context-switch benchmark)
cargo build --release && cp target/avr-none/release/mega-rtos.elf target/fw/mega-rtos-demo.elf
cargo build --release --features bench && cp target/avr-none/release/mega-rtos.elf target/fw/mega-rtos-bench.elf
cargo build --release --features bench-detail   # bench plus next_task/pick timings (a few cycles slower)
cargo build --release --features bench-preempt && cp target/avr-none/release/mega-rtos.elf target/fw/mega-rtos-preempt.elf

# Flash, read the serial output, check the numbers, print JSON (exit 0 = pass)
uv run --no-project --with pyserial python tools/hil.py --elf target/fw/mega-rtos-demo.elf --mode demo
uv run --no-project --with pyserial python tools/hil.py --elf target/fw/mega-rtos-bench.elf --mode bench
uv run --no-project --with pyserial python tools/hil.py --elf target/fw/mega-rtos-preempt.elf --mode preempt  # banner only

# Logic analyser: 2 s at 4 MHz, then tick jitter, real clock, ISR latency, task timeline
python tools/la.py capture --out target/la/demo.vcd
python tools/la.py analyze target/la/demo.vcd
# With bench-preempt on the board: tick edge -> ID change -> next task running, per switch.
# 12 MHz works for short captures (0.083 us per sample, about 1.3 CPU cycles).
python tools/la.py capture --out target/la/preempt.vcd --seconds 0.5 --rate 12m
python tools/la.py analyze --preempt target/la/preempt.vcd

# Offline tests for the tools (also run in CI)
python -m unittest discover -s tools -p "test_*.py"
```

Both tools refuse to run (exit 3) while `campaign.py` or `sigrok-cli` from the PREEMPT_RT study is
running (`tools/guard.py`); `--force` overrides. That rule exists because the Mega was flashed during
one of the study's analyser captures on 2026-11-29.

**Hardware-in-the-loop CI setup:** add a self-hosted runner on the machine the Mega is plugged into
(Settings → Actions → Runners) with the extra label `mega2560`, and set the repository variable
`MEGA_PORT` (e.g. `COM3`). The runner needs Rust (via `rust-toolchain.toml`), `avr-gcc`/`avrdude`,
`uv`, and bash (Git Bash on Windows), so run it as the user who installed them rather than as a
service. Never give `hil.yml` a `pull_request` trigger: in a public repo that would run strangers'
code on the runner's machine.

Clock check: clone boards often run the ATmega2560 from a ceramic resonator, not a crystal. Measure the
real tick rate against the analyser before you trust any absolute timing.

## Coexistence with the PREEMPT_RT study (`../preempt-rt-ros2`)

- **Laptop: fine any time the Pi campaign runs without the analyser** (energy-1 has `logic_analyser: false`).
  Building and flashing the Mega doesn't touch the Pi.
- **Analyser:** only borrow it when no block needs it. It must go back into the same laptop USB-A
  port, followed by a test capture before the next analyser block. Extra USB devices on the same hub
  caused "Failed to open device" on 2026-10-23, so keep the Mega on a different port if a run is
  capturing.
- **Pi:** don't connect the Mega to the Pi while a campaign is scheduled ("nothing extra runs on the Pi").
  When you do connect them later (M7, latency tester), remember the **Mega is 5 V and Pi GPIO is
  3.3 V and not 5 V tolerant**: use a level shifter and verify wiring passively first.
- **x86 replication:** the laptop *is* the testbed then (Ubuntu, one run per boot), so no Mega work
  on it during those sessions.
