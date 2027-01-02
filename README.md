# mega-rtos

[![build](https://github.com/Akkshar/mega-rtos/actions/workflows/build.yml/badge.svg)](https://github.com/Akkshar/mega-rtos/actions/workflows/build.yml)
[![hil](https://github.com/Akkshar/mega-rtos/actions/workflows/hil.yml/badge.svg)](https://github.com/Akkshar/mega-rtos/actions/workflows/hil.yml)

A small preemptive RTOS for the Arduino Mega 2560 (ATmega2560, 16 MHz, 8 KB SRAM), written in Rust,
with its timing measured on a logic analyser. It's a learning project: each milestone below teaches
one layer, from register-level drivers down to a hand-written context switch.

It has its own context switch in assembly, a tick that stops while every task sleeps, and the usual
RTOS primitives, including mutexes with priority inheritance. Every blocking call has a version
with a timeout, and the signalling calls also work from an interrupt. Every number on this page was
measured on the board, with a cycle counter or a logic analyser, and a hardware-in-the-loop CI run
fails if one gets worse. The sections after the [roadmap](#roadmap) are a development log: what each
feature cost, and the bugs found on the way. Good places to start: [the bench reset
bug](#the-bench-reset-bug), [tickless idle](#after-the-roadmap-tickless-idle), [priority
inheritance](#after-the-uart-priority-inheritance), [model-based random tests](#model-based-random-tests)
and [what a late start costs a control loop](#what-a-late-start-costs-a-control-loop).

## Features

| Feature | FreeRTOS counterpart | Here |
|---|---|---|
| Preemptive fixed priorities; equal priorities share 5 ms slices | `configUSE_PREEMPTION`, `configUSE_TIME_SLICING` | `sched::spawn`, `sched::start` |
| Cooperative yield | `taskYIELD()` | `yield_now()` |
| Sleep until a deadline | `vTaskDelayUntil()` | `sleep_until()` |
| Counting semaphore | `xSemaphoreCreateCounting()` | `Semaphore` |
| Mutex with priority inheritance, also down a chain of owners | `xSemaphoreCreateMutex()` | `Mutex` |
| [Recursive mutex](#locking-it-again-a-recursive-mutex): its owner may lock it again | `xSemaphoreCreateRecursiveMutex()`, `xSemaphoreTakeRecursive()`, `xSemaphoreGiveRecursive()` | `RecursiveMutex` |
| Message queue of `Copy` items | `xQueueCreate()` | `Queue<T, C>` |
| [Stream buffer](#stream-buffers): bytes in pieces of any size, the reader woken at a trigger level | `xStreamBufferCreate()`, `xStreamBufferSend()`, `xStreamBufferReceive()`, `xStreamBufferSendFromISR()` | `StreamBuffer<C>` |
| Task notifications, 32 bits per task | `xTaskNotify()`, `xTaskNotifyWait()` | `notify()`, `notify_wait()` |
| Event groups: wait for any or all of a set of bits | `xEventGroupWaitBits()` | `EventGroup` |
| Software timers, one-shot or periodic, run by a daemon task | `xTimerCreate()`, the timer service task | `timers::Timer` |
| [Suspend, resume and delete](#suspend-resume-and-delete) a task, itself included | `vTaskSuspend()`, `vTaskResume()`, `vTaskDelete()` | `suspend()`, `resume()`, `delete()` |
| [Create a task at run time](#a-stack-pool-new-tasks-in-deleted-tasks-slots) in a deleted task's slot | `xTaskCreate()` after a `vTaskDelete()` | `create()` |
| A timeout on every blocking call | the `xTicksToWait` argument | `take_timeout()`, `lock_timeout()`, `receive_timeout()`, … |
| Calls from interrupts; the switch they cause waits for a software interrupt | `xSemaphoreGiveFromISR()` and friends, `portYIELD_FROM_ISR()` (PendSV on a Cortex-M) | `give_from_isr()`, `send_from_isr()`, `set_from_isr()`, `notify_from_isr()`, `Timer::start_from_isr()`; INT6 |
| Tickless idle | `configUSE_TICKLESS_IDLE` | the idle task stretches Timer1's period |
| Stack overflow check on every switch | `configCHECK_FOR_STACK_OVERFLOW` | a 4-byte guard at the bottom of each 320-byte stack |
| Task watchdog: a watched task that misses its check-in restarts the board, and the next boot says which | none built in; ESP-IDF's task watchdog (`esp_task_wdt_add()`, `esp_task_wdt_reset()`) | `watchdog::watch()`, `check_in()`, `unwatch()` |
| Run-time stats and stack high-water marks | `vTaskGetRunTimeStats()`, `uxTaskGetStackHighWaterMark()` | the serial shell's `t` (`top`) |

## Measured

From hil [run 49875583137](https://github.com/Akkshar/mega-rtos/actions/runs/49875583137) on
commit aacf9b8; the rows marked † come from the logic analyser (2026-12-13) on the build at
f3783a7, and haven't been re-measured since. The image size is the current build's.
The board is a clone whose ceramic resonator runs the CPU at 15.87 MHz, 0.80 % slow.

| What | Result |
|---|---|
| Cooperative switch (`yield_now`, Timer3 cycle counter) | 605 cycles for a round trip of two switches: about **19 µs per switch** |
| Preemptive switch: tick edge → the next task's own code running † | **31.25 µs** median of 99 (31.08–31.58) |
| Interrupt latency: tick edge → the tick handler's Rust code running † | 9.0 µs with two busy tasks; 9–12.75 µs, median 11.5, in the demo |
| Tick period † | 1 008.08 µs, σ 0.011 µs |
| Semaphore take + give, uncontended | 35 cycles |
| Mutex lock + unlock, uncontended | 48 cycles |
| Queue send + receive of a 2-byte item | 81 cycles |
| Task notifying itself + taking the bit | 93 cycles |
| Notify → the higher-priority task it wakes running | 52 µs |
| Give from an interrupt → the task it wakes running | 72 µs with 7 tasks in the image; 76 µs with 8 ([why](#locking-it-again-a-recursive-mutex)) |
| Priority inversion: a high-priority task waits for a lock a low one holds, while a medium one runs | 22 676 µs with a semaphore, **2 184 µs** with the mutex |
| Software timer: callback after the tick it expires on | 96 µs at most |
| Demo with six tasks: CPU busy, tick interrupts | 1.21 % at most; 17–25 per second instead of 1 000 (tickless) |
| Demo image | 21 430 B flash (8.2 %), 3 148 B RAM (38.4 %) |

## How it's tested

- **Unit tests** (112) of the scheduler's logic, which lives in its own crate without any hardware
  code and runs on the PC: [the kernel crate](#the-kernel-crate).
- **Model-based random tests**: random sequences of task calls, ticks and interrupts drive that
  crate the way the firmware does, and after every step its whole state is compared with a small
  reference model. CI runs 400 seeds; 100 000 more found no bug. Of 109 bugs planted in the kernel
  crate on purpose, the unit tests catch all 109 and the model tests 105
  ([details](#model-based-random-tests)).
- **On the board** (`hil.yml`): a self-hosted runner with the Mega attached builds eight firmware
  images, flashes each one and makes 117 checks of what it prints. Each number has a gate a little
  above what the board measures now, so a change that makes it a few percent slower fails the run.
- **Logic analyser**: `tools/la.py` turns a sigrok capture into tick jitter, interrupt latency, a task
  timeline and switch times ([measuring](#measuring-m6-and-testing-m7)).
- `build.yml` runs on every push: all the firmware images, the tools' tests and the kernel crate's
  tests.

## Architecture

```text
┌──────────────────────────────────────────────────────────────────────────┐
│ Tasks: demo, bench, inversion, prims, overflow (one image per feature)   │
├────────────────────────────────────┬─────────────────────────────────────┤
│ timers.rs: the timer daemon task   │ Interrupt handlers: UART, Timer3    │
├────────────────────────────────────┴─────────────────────────────────────┤
│ sched.rs, the API: Semaphore, Mutex, Queue, EventGroup, notify,          │
│ sleep_until, yield_now; their timeout and from-ISR versions              │
├────────────────────────────────────┬─────────────────────────────────────┤
│ kernel crate (kernel/): decisions  │ sched.rs, tick.rs, uart.rs:         │
│ which task runs next, sleepers,    │ the mechanism                       │
│ wait channels, counts, priority    │ critical sections, context switch   │
│ lending, the timer table           │ in asm, stack guards, Timer1 and    │
│                                    │ INT6 vectors, idle task, tickless   │
│ no hardware access: its tests run  │ tick, interrupt-driven UART         │
│ on the PC                          │                                     │
├────────────────────────────────────┴─────────────────────────────────────┤
│ ATmega2560: Timer1 (tick), Timer3 (cycle counter), USART0, INT6 on PE6   │
└──────────────────────────────────────────────────────────────────────────┘
```

A task's call enters `sched.rs`, which turns interrupts off, asks the kernel crate what changes and
which task should run, and switches if that's another task. The kernel crate is plain code over plain
data, so all of its decisions can be tested on the PC; `src/` keeps only what needs the hardware.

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
  singletons and `delay_ms`.
  *TX measured on the analyser 2026-12-13* (12 MHz, on D1, the demo printing): a bit lasts
  **17.642 µs** (56 684 baud), 0.81 % longer than the nominal 17.5 µs; four runs of 221
  back-to-back bytes agree on that, and all 1 050 bytes decoded with a good stop bit. It is the
  resonator's error again (M2 below). The host, opening the port at 57 142, is 0.8 % off; one at
  57 600 is 1.6 % off, still inside the ~±2 % but with much less room than −0.79 % suggested.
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
  *Code done 2026-11-29*: the Timer1 vector was our own naked `__vector_17` = `call preempt; reti`,
  and `preempt` saved the same frame as `yield_now`, so either path could resume a task the other
  suspended. A preempted task resumed into that `reti`, which turned interrupts back on (FreeRTOS's
  AVR trick). Verified: vector 17 jumped to it, and `preempt` pushed and popped 35 registers each.
  Priorities moved to M5, because they need tasks that can actually sleep. Since 2026-12-08 the
  vector saves and restores the frame itself and ends in `ret`, because the `reti` path crashed this
  board ([The bench reset bug](#the-bench-reset-bug)).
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

  The handler's toggle comes after the whole 38-byte frame is saved (by `preempt` then, by the vector
  itself now), which is about 77 of the ~160 latency cycles.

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
  (`preempt` → `on_tick` → `next_task`; the [reset bug fix](#the-bench-reset-bug) has since removed
  `preempt` and the `reti`). The other ~190 are `on_tick`'s bookkeeping: count the tick (a
  `u32`, inside a critical section), toggle D22, check every task for an expired sleep, and count down
  the slice. 40 of those cycles are spent saving and restoring ten callee-saved registers that
  `preempt` had already saved. The demo's handler is heavier: it saves 16 registers there, because its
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
  faster on an 8-bit CPU; check the disassembly. (With the state in one struct it went the other way:
  see [The kernel crate](#the-kernel-crate).) Also tried for `on_tick`'s saved registers: reading
  the running task's priority once before the wake-up loop (bench 10 → 5 saved registers, but demo
  16 → 18) and moving the loop out of line (the loop itself still needed 14 in the demo). The
  registers belong to the per-tick scan, so the fix is to not scan on every tick.
  Sizes now: demo 7 394 B flash / 1 555 B RAM, `bench` 5 270 / 944, `bench-preempt` 4 578 / 871.

  **Ideas for later:** keep the earliest wake-up time and only scan the sleeping tasks when it has
  come (FreeRTOS's `xNextTaskUnblockTime`), so most ticks skip the scan and its register cost (done,
  see [Tickless idle](#after-the-roadmap-tickless-idle)); and let `yield_now()` skip saving the
  call-clobbered registers, which the compiler already assumes a call destroys (needs a marker in
  the frame so `restore` knows which kind it is popping; done, see
  [A short frame for `yield_now`](#a-short-frame-for-yield_now)).
- [x] **M7: hardware-in-the-loop CI.** A self-hosted runner on the machine the Mega is plugged into
  flashes it, runs the benchmark, the priority-inversion test and the demo, and checks the serial
  output (later: analyser timings too).
  *Workflows*: `.github/workflows/build.yml` (GitHub-hosted, on every push: all builds, the tool
  tests and the [kernel crate](#the-kernel-crate)'s unit tests)
  and `hil.yml` (self-hosted runner labelled `mega2560`: flash, run, check, upload the logs).
  *Runner registered 2026-11-29*: the Mega is plugged into the laptop (not the Pi, as first
  planned), so the runner runs there as the logged-in user rather than as a service, to use the
  toolchain installed for that user. `hil.yml` stays manual (Actions → hil → Run workflow): the
  laptop also runs the PREEMPT_RT study's analyser captures, and although `hil.py` refuses to flash
  during one (exit 3), the job's `cargo build` would still load the CPU first.
  *First green run 2026-12-08*
  ([run 47920517783](https://github.com/Akkshar/mega-rtos/actions/runs/47920517783), 1.5 min:
  35 s of building, then 10–14 s per firmware on the board):

  | Step | Checks | Results |
  |---|---|---|
  | `--mode bench` | 3/3 | yield round trip 674 cycles min, 688 avg; mutex lock+unlock 75, semaphore take+give 106 |
  | `--mode inversion` | 5/5 | `high` waits 22 652 µs behind the semaphore, 2 176 µs behind the mutex (`low` at priority 3) |
  | `--mode demo` | 9/9 | wake latency 96 µs, `top` lists all six tasks and adds up to 100 % |

  Every number matches the runs by hand. Two Windows problems had to be fixed first; see the
  setup notes under [Measuring and testing](#measuring-m6-and-testing-m7).

  *Stricter checks since 2026-12-08*: that first green run passed while the bench build was
  restarting about once a second ([The bench reset bug](#the-bench-reset-bug)), because the checks
  only asked whether the right lines came out. Now every mode also checks that the board booted
  exactly once (one banner per capture) and reported no
  [stack overflow](#a-stack-overflow-check), and the numbers must stay inside performance gates
  (`GATES` in `tools/hil.py`):

  | Mode | Gates | Now |
  |---|---|---|
  | bench | round trip min ≤ 650 cycles, slowest round ≤ 970, semaphore take+give ≤ 50, mutex lock+unlock ≤ 70, queue send+receive ≤ 100, notify+wait ≤ 115 | 605, 895, 35, 48, 81, 93 |
  | inversion | `high` waits ≥ 15 000 µs behind the semaphore (the scenario still shows the inversion), ≤ 2 300 µs behind the mutex; with a 1 ms timeout it gives up ≤ 1 100 µs after asking ([timeouts](#blocking-with-a-timeout)) | 22 676, 2 184, 1 032 |
  | demo | busy ≤ 2 %, worst wake after a send ≤ 180 µs ([why 180](#software-timers)), ≤ 30 ticks/s, key → `shell` running ≤ 100 µs | 1.2 %, 148 µs, 26, 68 µs |
  | suspend | no timing gate: 16 checks that each call does what it should, in three or more rounds ([suspend, resume and delete](#suspend-resume-and-delete), [`create`](#a-stack-pool-new-tasks-in-deleted-tasks-slots)) | 52 µs from `resume` to the resumed task, 172 µs for `create` |
  | prims | a notify wakes a higher-priority waiter ≤ 64 µs; a 10 ms timer's callback ≤ 120 µs after its tick; a give from an interrupt gets its waiter running ≤ 90 µs after it, a set its first waiter ≤ 130 µs; 10 checks that each feature does what it should ([notifications, event groups and timers](#task-notifications-event-groups-and-software-timers)), 4 for the [recursive mutex](#locking-it-again-a-recursive-mutex), 4 for the [stream buffer](#stream-buffers), 3 that `now()` is right after interrupt wakes inside a tickless stretch ([the fix](#now-behind-after-a-cut-fixed-2026-12-10)), and 6 more for the calls from an interrupt ([from an interrupt](#giving-setting-and-starting-timers-from-an-interrupt)) | 52 µs, 96 µs, 76 µs, 112 µs |
  | overflow | halts with the report on the first dive that reaches the guard, and prints nothing after it | stack 314 → 317 B |
  | pid | no timing gate: 9 checks that a PID loop's rounds, with and without a task taking the CPU in bursts above it, come out as the PC predicts, the same in every pass ([a late start](#what-a-late-start-costs-a-control-loop)) | mean error 43.5, 59.4, 60.9 and 43.5 units |

  Each gate sits a little above what the board measures now, so a regression of a few percent fails
  the run. A change that is meant to move a number updates its gate in the same commit, and
  `--gate NAME=VALUE` overrides one for an experiment.

## After the roadmap: tickless idle

The 1 ms tick woke the CPU 1 000 times a second, even when every task was asleep for the next
100 ms. Two steps brought that down to 12 wake-ups a second, and the clock stays exact.

**Instrumenting first.** D26 is high while the CPU is awake: the tick vector raises it with its first
instruction, and the idle task lowers it right before `sleep` (`cli; cbi; sei; sleep`: the AVR always
executes the instruction after `sei` before it takes an interrupt, so a tick can't land between
`cbi` and `sleep`). `la.py` records it on D6 and reports awake time and wake-ups per second; the
demo's report line gained `irq/s`.

**Step 1: skip the wake-up scan until the next deadline.** Sleeping tasks sit in a linked list
sorted by deadline (FreeRTOS keeps its delayed list the same way), and `next_wake` caches the head's
deadline. A tick compares the time with that one value, and only when it has come does
`wake_sleepers` (out of line) pop the due tasks. `on_tick` now saves 2 callee-saved registers
instead of 16. The work moves to `sleep_until`, which walks the list to insert in order: a sleep
costs about 9 µs more. Two unsorted versions were worse: a full scan that also found the earliest
deadline made waking ticks take 48 µs, and a two-pass scan 50 µs.

**Step 2: tickless idle.** Before each `sleep`, the idle task stretches Timer1's period to end when
the next sleeper is due: OCR1A = N · 250 − 1 for N ms (at most 255). The tick that ends the stretch
adds N to the tick count and sets the 1 ms period back. Timer1 keeps counting the same 4 µs steps,
so nothing is estimated and the clock can't drift (the analyser still measures 15.8715 MHz, now
over the whole capture). The details:

- CTC mode doesn't buffer OCR1A, so a write takes effect at once. Raising it is safe: the counter
  is somewhere in 0–249, below the new value.
- The idle task runs with interrupts off from reading `next_wake` to `sleep`, but the 1 ms compare
  match may already have come in that time. `stretch_until` writes OCR1A first and then checks the
  compare flag: if it is set, the counter has wrapped, so it goes back to 1 ms and the pending tick
  counts as 1 ms.
- This version relied on the tick being the only interrupt that makes a task Ready (the UART was
  polled), so only the idle task ever ran inside a stretched period. The interrupt-driven UART
  below has to cut a stretch short before it wakes a task ([`cut_stretch`](#cutting-a-stretch-short)).

| Demo on the analyser | 1 ms tick | step 1: sorted sleepers | step 2: tickless idle |
|---|---|---|---|
| CPU awake (D26 high) | 6.42 % | 4.95 % | **3.01 %** |
| wake-ups from sleep per second | 964 | 964 | **12.1** |
| tick interrupts per second | 1 000 | 1 000 | **40** |
| CPU awake for a tick that wakes nobody | 34.5 µs | 19.0 µs | none left |
| tick → woken `producer` chosen, median | 39.25 µs | 36.0 µs | 38.75 µs |
| `producer` chosen → `consumer` chosen (give, sleep, switch), median | 48.25 µs | 56.9 µs | 55.75 µs |
| ISR latency, D11 → D22, median | 10.75 µs | 9.0 µs | 8.75 µs |
| `bench-preempt`: tick → next task running, median (12 MHz) | 36.08 µs | 29.42 µs | **29.33 µs** |

In 4 s the gaps between tick interrupts were 1 ms (111 times), 50 ms (16), 72–73 ms (4) and 100 ms
(27). `producer` wakes every 100 ms and `blink` every 250 ms, hence the 50 ms gaps. The 1 ms ticks
come only while `report` and `consumer` print, which both do right after each whole second. Their
prints busy-wait on the polled UART for ~28 ms, which also leaves the 72 ms gap to the next
`producer` wake. `report` (2.0 % of the time)
and `consumer`'s prints (0.9 %) are nearly all of the remaining awake time, so the next win is an
interrupt-driven UART ([next section](#after-tickless-an-interrupt-driven-uart-a-shell-and-top)).
hil.py now checks `irq/s <= 100` (since renamed `ticks/s`). The demo's own busy figure stays at
2.7–2.8 %: it counts ticks that found a task running, and the do-nothing ticks always counted as
idle. The wake after a semaphore give is 88–92 µs, as after step 1 (76 µs with the 1 ms tick; the
difference is the sorted insert). The deepest idle stack went 65 → 57 → 61 B: `on_tick` runs on
whichever stack the tick interrupts, so its smaller frame saved 8 B, and `stretch_until` pushes 4
registers. Demo 8 254 B flash / 1 583 B RAM.

**Where the stretch bookkeeping goes.** Ending a stretch means reading the period length, adding it
to the tick count and writing OCR1A back to 249. Three placements, against step 1 (A and B
measured on the analyser, C judged from the disassembly):

| Placement | ticks that interrupt a busy task | waking a sleeper from a stretch |
|---|---|---|
| A: in `advance`, on every tick | +9 cycles (preemption 29.42 → 30.0 µs) | +16 cycles (tick → `producer` 36.0 → 37.0 µs) |
| **B: `end_stretch`, only on ticks that find idle running** | **±0** (29.33 µs) | +44 cycles (38.75 µs): the tick count is updated twice |
| C: `advance(CURRENT == IDLE)` | ~+12: the compiler loads `CURRENT` first and keeps the generic add | ~+16 |

B went in first. The tick that preempts a busy task is the real-time path, and the slower path
only ran when the CPU had just been idle. FreeRTOS splits it the same way: its tick handler stays
the same, and the idle task's tickless code steps the tick count forward (`vTaskStepTick`).
The interrupt-driven UART broke B's assumption: after a UART interrupt cuts a stretch short, the
tick that ends the shortened period finds the woken task running, not idle. The bookkeeping is back
in `advance`, split so busy ticks pay little ([below](#where-the-stretch-bookkeeping-goes-now)).

## After tickless: an interrupt-driven UART, a shell and `top`

Tickless idle left the polled UART as most of the CPU's awake time: `report` and `consumer` spun on
the "data register empty" flag for every byte they printed, about 28 ms in every second. Now both
directions of the UART are interrupt-driven, a sixth task (`shell`, priority 2) waits for keys, and
`t` prints a `top` table whose CPU shares come from a run-time clock:

```
top: t=2036 ms, CPU over the last 2035 ms
 id task      prio state       cpu %  stack
  0 idle      0 ready        99.49   93 B
  1 report    1 sleeping      0.27  152 B
  2 blink     2 sleeping      0.01   67 B
  3 consumer  2 blocked       0.12  115 B
  4 producer  3 sleeping      0.05   80 B
  5 shell     2 running       0.00  224 B
```

`stack` is each task's high-water mark out of 320 B. The analyser's task timeline over a capture of
the same firmware puts idle at 99.50 %.

### The UART driver

- Writes go into a 128-byte ring buffer. The USART holds one byte besides the one it is shifting
  out, and the ATmega2560 has no DMA, so the "data register empty" (UDRE) interrupt moves one byte
  at a time, every 175 µs at 57 142 baud, and switches itself off when the buffer is empty.
- Received bytes landed in a 16-byte buffer that `read_byte` took from. Since 2026-12-08 they go
  through a message queue instead ([Sending to a queue from an interrupt](#sending-to-a-queue-from-an-interrupt)).
- The rings use free-running `u8` indices. With a power-of-two size, the wrapping `head - tail` is
  the fill level and `index % size` compiles to a mask: no division, and no count that the task and
  the interrupt would both have to update.
- A task that finds the transmit buffer full blocks instead of spinning. The UDRE handler wakes it
  once the buffer is half empty, not after every byte, so a long print costs one switch per 64 bytes.
- Before the scheduler starts (the banner) there is no task to block, so a full buffer is drained by
  polling. `write_byte` tells the two cases apart by the I flag in SREG.
- Both vectors are naked: `sbi` raises D26 first, then they jump to `extern "avr-interrupt"`
  handlers, so the analyser's awake signal covers UART interrupts too.
- The benchmarks keep the polled driver, so no UART interrupt lands in a switch they time.

### Waking a task from an interrupt

A blocked task now records what it waits for: `block_on(chan)` takes any address as a wait channel,
and `wake(chan)` makes every task waiting on it Ready, like Unix's `sleep`/`wakeup`. The semaphore
waits on its own address and the UART on its buffers', so one mechanism serves both.

`wake_from_isr` is the interrupt side. If a task it woke outranks the one the interrupt landed in,
the handler first called `yield_now` itself (FreeRTOS's `portYIELD_FROM_ISR`). The switch frame
went on the interrupted task's stack, on top of the registers the handler saved, and when that task
was picked again it returned through the rest of the handler and its `reti`. Both together take
about 80 B, which is why `STACK_SIZE` went from 256 to 320 B.

That resume through a `reti` is the shape of [the bench reset bug](#the-bench-reset-bug), so since
2026-12-08 the handler asks for the switch instead of making it: it writes a 1 to PINE6, which
toggles PE6, and INT6 is set to fire on any edge. PE6 isn't taken to a header on the Mega, and an
external interrupt fires on its pin's edges even when the pin is an output (the datasheet suggests
it as a software interrupt). The AVR always runs one instruction after a `reti` before it takes
the next interrupt, so INT6 comes in right after the handler has returned, and its vector does
what the tick's does: save the frame, set I in the saved SREG, `next_task`, restore, `ret`. Nothing
of the handler is left on the suspended task's stack, and every task now resumes through a `ret`.
It is the AVR's stand-in for the Cortex-M's PendSV. If that one instruction is a `cli` that opens
a critical section, INT6 waits until the task turns interrupts back on, so the switch never lands
inside one. A review of the change found where that wait went wrong: idle's loop starts with a
`cli`, and an interrupt that lands just before it would leave idle to stretch the tick and lower
the awake pin before INT6 got in, so the woken task could run without 1 ms ticks. A
`SWITCH_REQUESTED` flag now marks a pending request: idle checks it after its `cli` and lets INT6
in first, every switch decision clears it (so a request that was overtaken doesn't rotate the CPU
to an equal-priority task), and INT6 raises the awake pin itself. That costs about 1 µs: receive
interrupt → `shell` chosen 54.25 µs.

The same review pointed out that no hil check would notice if the switch request stopped working:
the shell would still answer, just at the next tick that switches. So the receive interrupt now
stamps the time when it wakes a waiting reader, and the shell prints how long it took to run after
the `t` that hil sends: 64 µs every time (to `shell`'s own code, so 10 µs more than the analyser's
"chosen"). hil gates it at 100 µs. A test build whose request does nothing printed 91 388 µs and
failed that check, and the producer → consumer wake gate with it, because the consumer's prints
wait on the transmit interrupt's wake-ups. (PE7 and
INT7 would work too, but the CKOUT fuse can turn PE7 into a clock output.)

| Demo, same commit, with and without the switch request | `yield_now` in the handler | INT6 |
|---|---|---|
| receive interrupt → `shell` chosen, median of 6 keys | 47.5 µs | 53.0 µs |
| transmit interrupt (room again) → `shell` chosen, median of 18 | 47.9 µs | 53.5 µs |
| idle's deepest stack | 85 B | 56 B |
| CPU awake, analyser, 2 s | 0.73 % | 0.73 % |
| flash | 14 876 B | 15 078 B |

The 5.5 µs is the handler's epilogue and `reti`, one instruction of the interrupted task and a
second interrupt entry, all before the switch that used to start inside the handler. A switch from
an interrupt is rare (a key, or room in the transmit buffer during a long print), so the CPU's
awake time doesn't change. The flash is a second copy of the 70 pushes and pops.

### Cutting a stretch short

A key can arrive 80 ms into a 100 ms stretch. The woken `shell` needs the right time from `now()`,
and from then on its 1 ms ticks for time slices and sleeps. `cut_stretch`, called by `wake_from_isr`
before it switches, reads Timer1's counter, credits the whole milliseconds that have passed to the
tick count, and moves the compare match to the next millisecond boundary. `OFFSET` keeps the counts
already credited, so the end of the period adds only the rest, and `stamp()` subtracts them.

The counter keeps running while `cut_stretch` works: about 60 cycles pass between reading it and
writing OCR1A, and one count is 64. If the boundary passes in that time, the new compare value is
already behind the counter, which then runs on to 65 535 and wraps: a 262 ms tick. So after the
write, `cut_stretch` reads the counter again. At or below the new value, the match will come.
Above it, the counter got there first (in CTC mode a match would have sent it back to 0), so
`cut_stretch` credits that millisecond too and moves the compare match to the boundary after. Either
way the woken task runs in a 1 ms period with `now()` up to date.

Counting the whole milliseconds is a division by 250, and the AVR has no divide instruction. Three
versions, timed from the receive interrupt's first instruction (D26 rising) to `shell`'s ID on
D23–D25, 6 keys each:

| `done = t / 250` written as | compiles to | receive interrupt → `shell` chosen, median |
|---|---|---|
| `t / 250` | a multiply by the reciprocal: a call to the 32-bit software multiply `__mulsi3` | 51.25 µs |
| `t >> 8`, then a loop over steps of `[4, 2, 1]` ms | general 16-bit `mul` sequences, one more saved register | 56.5 µs |
| **`t >> 8`, then the three steps written out** | **constants only** | **48.1 µs** |

`t >> 8` (a division by 256) is never more than 6 short of `t / 250` for a count a stretch can reach,
so steps of 4, 2 and 1 ms always finish the job (checked on the host for all 63 750 counts). A loop
stepping 1 ms at a time doesn't work: LLVM recognises it and turns it back into the division. The
transmit side takes the same path: when the UDRE interrupt wakes `shell` during a `top` print, it
is chosen 48.5 µs after the interrupt.

### `now()` behind after a cut (fixed 2026-12-10)

The first `cut_stretch` avoided the race instead of checking for it, in two ways:

- With the next boundary less than 8 counts (32 µs) away, it ended the period at the boundary after
  that, 2 ms from the last tick it credited. For the millisecond in between, the woken task ran with
  `now()` a tick behind, and a deadline it computed then came a tick early.
- With the stretch ending within that same millisecond or two anyway, it returned without crediting
  anything. A task woken in a 20 ms stretch's last millisecond ran with `now()` 19 ticks behind.

So "tasks only ever run in 1 ms periods with `now()` up to date", which the rest of the kernel takes
for granted, wasn't quite true. The normal images never showed it; a deliberately broken image did
(see [Testing them](#testing-them)).

**Reproducing it on the board.** The prims image got a check for it, written before the fix and
run against the old code first. `driver` blocks with a 20 ms timeout, so idle stretches the period
to 20 ms, and Timer3's compare B interrupt wakes it at a chosen count. Timer3 counts the same 4 µs
steps as Timer1 (the two share a prescaler) but knows nothing of ticks, so for 2.5 ms after each wake
`driver` compares `now()` with the tick Timer3 says it is. It starts checking 100 µs after each
boundary, which leaves room for the tick interrupt's own latency. 124 wakes a round:

- 1 to 12 counts before the boundary 2 ms in, each with the handler spinning 0 to 7 loops of
  9 cycles before its notify. A compare match can only be set to a whole count (64 cycles); the
  spin moves the wake to every cycle in between, so some wakes land in the 60-cycle window where
  the boundary passes mid-cut;
- ten points across the stretch's last millisecond;
- the middle of every other millisecond, for the whole-millisecond arithmetic.

| Build | `now()` wrong after | by up to | boundary passed mid-cut |
|---|---|---|---|
| before: the 32 µs margin and the early return | 51 of 124 wakes | 19 ticks | – |
| the fix without the read-back | 7 | 3 ticks | 0 (the count is in the removed branch) |
| **the fix** | **0** | **0** | **7 times a round** |

The 51 are 41 of the 96 wakes near the boundary and all 10 in the last millisecond. Without the
read-back, exactly 7 wakes go wrong: the ones where the counter passed the new compare value and
ran on. hil checks three things in every round: every wake arrives, `now()` is never off, and the
sweep reaches the mid-cut case at least once. Without that last check, the sweep could stop
reaching the read-back and still pass. A third broken image, whose handler never notifies,
printed 0 wakes of 124 and nothing caught mid-cut, so each of the three checks fails on at least
one real image; the tool tests keep those lines.

**Cost.** The fix is also shorter. A stretch always begins with `OFFSET` at 0 now (a cut sets the
end only 1 ms ahead, so nothing cuts the same period twice), so there is no `OFFSET` to load, no
margin test and no early return. In the demo's `wake_from_isr`, the code from reading `END` to the
end of the critical section went from 151 instructions to 109, the new branch included, and the
function saves 12 registers instead of 13. The demo's flash went down 108 bytes; the count of caught
boundaries costs 2 bytes of RAM. The bench, bench-detail and preempt images are byte-for-byte the
same code as before.

| On the board | before | after |
|---|---|---|
| demo: key → `shell` running (the firmware's 4 µs stamp) | 68–72 µs | 68 µs |
| demo: receive / transmit interrupt → `shell` chosen (analyser, median) | 65.00 / 54.25 µs | **62.50 / 50.25 µs** |
| demo: busy; `consumer` runs after a send, usually / at worst | 1.22 %; 88 / 156 µs | the same |
| bench: round trip min / slowest; semaphore / mutex / queue / notify + wait, cycles | 609 / 899; 47 / 70 / 90 / 100 | the same |
| inversion: `high` waits behind the semaphore / mutex; gives up after | 22 676 / 2 184; 1 024 / 1 032 µs | the same |
| overflow: halts at | 314 → 317 B | the same |
| prims: notify / semaphore wake; timer late; timeouts of 20 ms | 48–52 / 48 µs; 96 µs; 19 568–19 808 µs | 48–52 / 44–48 µs; 96 µs; 19 772–19 808 µs |
| flash / RAM: demo | 21 570 / 3 060 B | 21 462 / 3 062 B |

Both UART interrupts wake `shell` through this path when the CPU was idle in a stretch, and on the
analyser (both images in turn, two runs each: 8 keys and 40 transmit-side wakes a run) `shell` is
chosen 2.5 µs sooner after a key and 4 µs sooner when the transmit buffer has room. (The 48.1 µs
in the table above is from the first version, before the switch moved to its own interrupt.)

The four prims lines are about 490 bytes, more than the transmit buffer holds. Some of the last
128 were still going out while the next round timed its 50 µs wakes, and a transmit interrupt
landing inside one made it 56–60 µs, with the old tick code as well as the new. `driver` now sleeps
25 ms after printing, so they are out first.

### Where the stretch bookkeeping goes now

The tick that ends a cut period can find any task running, so `advance` checks on every tick whether
the period was a long one (a load, a compare and a branch) and only then calls `end_long_period`,
which is `#[cold]` and out of line. The call sits outside `advance`'s `interrupt::free` closure:
inside it, the compiler kept the saved SREG in a callee-saved register across the call, which cost
a push and a pop on every tick. On `bench-preempt`, where every tick interrupts a busy task, the
D22 toggle moved from 8.67 to 9.0 µs after the D11 edge (about 5 cycles), and tick → next task
running stayed at 29.33 µs.

### Run-time stats for `top`

Timer3 free-runs at clk/64, the same 4 µs counts as Timer1. `next_task` charges the counts since the
last switch to the outgoing task, and idle charges itself before each sleep. The 16-bit counter
wraps every 262 ms and the longest stretch is 255 ms, so with idle charging once per sleep, no
task's time can wrap unseen. Every count goes to some task, so the shares add up to 100 % by
construction, and `hil.py` checks that they do (±1 % for rounding). The report line's `busy` comes
from these counts now too (0.43–0.47 % in a steady second), not from counting ticks that found a
task running. The percentages are `counts / ms * 40 + counts % ms * 40 / ms` in hundredths of a
percent (1 ms = 250 counts): splitting off the remainder keeps the product inside a `u32`, where
the first version's `u64` arithmetic pulled in 2.8 KB of 64-bit division.

The cost, measured against a build whose `charge()` returns at once:

| Demo on the analyser | without run-time stats | with |
|---|---|---|
| tick → woken `producer` chosen, median | 38.0 µs | 41.5 µs |
| `producer` chosen → `consumer` chosen, median | 55.75 µs | 61.1 µs |
| CPU awake for a UART interrupt that wakes no task | 8.5 µs | 11.75 µs |
| CPU awake | 0.67 % | 0.78 % |

About 3.5–5 µs per switch (reading Timer3, a 32-bit add into the task's total, and four more saved
registers in `next_task`), plus 3.25 µs on every idle wake-up. FreeRTOS's run-time stats
(`configGENERATE_RUN_TIME_STATS`) are built the same way and are a build option for the same reason;
here the bench builds leave them out.

### Results

| Demo on the analyser | tickless idle | interrupt-driven UART + `top` |
|---|---|---|
| CPU awake (D26 high) | 3.01 % | **0.78 %** |
| wake-ups from sleep per second | 12.1 | 181 |
| tick interrupts per second | 40 | **16.3** |
| tick → woken `producer` chosen, median | 38.75 µs | 41.5 µs |
| `producer` chosen → `consumer` chosen, median | 55.75 µs | 61.1 µs |
| ISR latency, D11 → D22, median | 8.75 µs | 11.5 µs |
| receive interrupt → `shell` chosen, median | – | 48.1 µs |
| `bench-preempt`: tick → next task running, median (12 MHz) | 29.33 µs | 29.33 µs |

- Wake-ups went up 15×, but each is now a UART interrupt that keeps the CPU awake for 11.75 µs,
  where the printing tasks used to keep it awake for ~28 ms a second. `report`'s share of the time
  fell from 2.0 % to 0.29 %.
- The 1 ms ticks that came while tasks printed are gone, so the tick interrupts fell to 16 a second.
- The ISR latency median moved because most ticks now end a stretch, and `end_long_period` runs
  before the D22 toggle. Ticks that find a task running still toggle it after 9 µs (the minimum).
- The two task-to-task paths are slower by the run-time stats' cost (previous table). The demo's
  own measurement of `consumer` waking after a give went from 88–92 to 100 µs.
- Demo size: 8 254 → 14 876 B flash, 1 583 → 2 640 B RAM. Most of the flash is number formatting:
  `ufmt` inlines its formatting code at every `{}`, so `report` (13 numbers per line) grew by 2.2 KB
  to 3.4 KB, and `shell` with its table is 1.9 KB. The RAM is the sixth stack and the larger
  stacks (6 × 320 B), the two rings (144 B), and 222 B more `.data`: on the AVR, string literals
  are copied into RAM at start-up unless they are put in program memory, and `top`'s text is new.

`hil.py` now sends `t` after the second report and checks that `top` lists all six tasks and that
their shares add up to 100 ± 1 %. With `ticks/s <= 100` that makes 9 checks, all passing on the
board: busy 0.47 %, deepest stack `shell` at 224 of 320 B, worst wake after a give 100 µs.

## After the UART: priority inheritance

The demo's serial lock was a semaphore with count 1. That works as a lock, but a semaphore has no
owner, so when a high-priority task waits for it, the scheduler can't tell which task is holding
it up, and can't help. `sched::Mutex` is a lock with an owner and priority inheritance.
`SERIAL_LOCK` uses it now, and `--features inversion` shows the difference on the board.

### The problem: priority inversion

Three tasks share one lock (`src/inversion.rs`):

| task | prio | every 100 ms, from the start of the period t0 |
|---|---|---|
| `low` | 1 | at t0: takes the lock, 3 ms of work, releases it |
| `medium` | 2 | at t0 + 2 ms: 20 ms of work, no lock |
| `high` | 3 | at t0 + 1 ms: takes the lock, 0.2 ms of work, releases it |

"Work" is a 4-cycle `sbiw`/`brne` loop, so it burns CPU time and a preempted task takes longer to
finish (waiting for the clock wouldn't show that). `high` always arrives while `low` holds the
lock. Rounds alternate between a semaphore and a mutex as the lock, so one run shows both:

| `high`'s wait for the lock | firmware (`tick::stamp`) | analyser: `high` asks → `high` runs again | what ran in between (analyser) |
|---|---|---|---|
| semaphore | 22 652 µs | 22 836 µs | `medium` 20 631 µs, `low` 2 169 µs |
| **mutex** | **2 176 µs** | **2 198 µs** | `low` 2 159 µs only |

Every round is the same to within one 4 µs timer step (20 rounds of each). The firmware counts in
the Mega's clock, which runs 0.8 % slow: 22 652 µs × 16 / 15.872 = 22 836 µs, as the analyser saw.

With the semaphore, `medium`'s 20 ms lands in the middle of `high`'s wait: `medium` outranks
`low`, and nothing tells the scheduler that `low` is holding up `high`. That is priority
inversion, and nothing bounds it: `high` waits as long as `medium` has work, and with several
medium-priority tasks, for all of them. It kept resetting the Mars Pathfinder lander in 1997, and
the fix was turning on priority inheritance for one VxWorks mutex. With the mutex here, `high`'s
wait raises `low` to priority 3, so `medium` can't preempt it when it wakes at t0 + 2 ms. `low`
finishes its 3 ms and hands the lock over: `high` waits only for `low`'s critical section, and
`medium` runs after `high`.

### How the mutex works

- A task's priority is now two numbers: `base_prio`, as spawned, and `prio`, the one the scheduler
  uses (both in `kernel::Sched`). They differ only while the task holds a mutex that a higher-priority task waits for.
- `lock()` on a free mutex records the owner and returns. On a held one, it lends the caller's
  priority to the owner (`lend`), and on down the chain: if the owner is itself waiting for another
  mutex, that mutex's owner is raised too. The walk stops at the first owner that is already high
  enough, because every owner further down was raised when its own waiter blocked. That also ends
  it around a deadlock cycle instead of looping.
- `unlock()` hands the lock straight to the highest-priority waiter and makes it Ready. The waiter
  doesn't have to try again, and a lower-priority task that happens to run first can't take the
  lock in between. The caller drops back to its base priority, or to the highest priority still
  waiting for another mutex it holds: with nested locks it may still be holding someone up.
- Only the owner may unlock, and locking a mutex you already hold would wait forever. Both are
  `assert!`s.

FreeRTOS's mutexes inherit too, with two simplifications: only the direct owner is raised, and a
task keeps its boost until it has released every mutex it holds. With at most 6 tasks, the exact
versions cost one pass over 6 entries.

### What it costs

Uncontended, from the `bench` build's cycle counter (minimum over 1 000 rounds):

| | cycles |
|---|---|
| semaphore take + give | 106 |
| mutex lock + unlock, first version | 154 |
| **mutex lock + unlock, with a waiter count** | **75** |

The first `unlock` always scanned every task for waiters. A one-byte waiter count per mutex skips
that when nobody waits, which is safe: unlocking can't change any priority then, because any boost
the owner has comes from waiters on its other mutexes, who still wait. The uncontended mutex was
then cheaper than the semaphore, whose `give` still scanned every task in `wake`. The semaphore has
since taken the same shortcut: 49 cycles ([The kernel crate](#the-kernel-crate)).

Contended, `high` runs for 36–39 µs between its two picks: it asks, finds the lock taken, lends its
priority and blocks. In the demo, with `SERIAL_LOCK` as a mutex, all 9 hil checks still pass and
the wake after a semaphore give is 96 µs. The bench round trip (674 cycles min) and
`bench-preempt` (29.33 µs) are unchanged. Demo 15 360 B flash / 2 660 B RAM (+484 / +20 B); the
inversion build is 9 178 / 1 670 B.

`hil.py --mode inversion` checks that the semaphore rounds still show the inversion (`high` waits
at least 15 ms, so the scenario does what it should), that the mutex rounds don't (at most 3 ms),
and that `low` reports running at priority 3 under the mutex and 1 under the semaphore.
`la.py analyze --inversion` gives the analyser's view of every round. CI builds the inversion
firmware on every push, and `hil.yml` runs it on the board before the demo.

### Locking it again: a recursive mutex

A function that takes a lock can't be called by one that already holds it: with `Mutex` the second
`lock` would wait for itself forever, so the kernel panics. `RecursiveMutex` lets the owner lock
again, and releases the lock only after as many `unlock`s.

It is a `Mutex` and a one-byte count of the locks **beyond the first**:

- `lock()` by the owner only adds to the count. By anyone else it is `Mutex::lock()`, and waiting,
  lending priority and timeouts are the mutex's.
- `unlock()` takes one off the count. When the count is already 0 it is `Mutex::unlock()`, which
  hands the lock to the highest-priority waiter and drops the borrowed priority. That also catches a
  task that doesn't hold it.

Counting only the extra locks means the count is 0 whenever the lock changes hands, so the new owner
starts with one lock and the handover needs no new code. It goes up to 256 locks deep; the next one
panics. It is separate from `Mutex`, as FreeRTOS gives it its own calls, so that `Mutex` keeps
treating a second lock as the bug it usually is. The images that don't use it are byte-identical to
before.

**Tests.** Five unit tests, and the [model test](#model-based-random-tests) now makes each of its
mutexes recursive in half the runs. On the board, the `prims` image has a new task `e` (priority 3).
`driver` (priority 1) locks three deep, the third time with `lock_timeout(0)`, and tells `e` to lock
it: `e` preempts, waits, and lends its priority. Two `unlock`s must change nothing; the third must
hand the lock to `e`, which runs before that `unlock` returns. Two images with a bug planted in the
kernel showed that the checks can fail:

- A relock counted twice: `handed over at the third and freed no`.
- Released one `unlock` early: the board printed its banner and nothing else, failing 28 of the 31
  checks. The third `unlock` is then by a task that no longer holds the lock, which the kernel
  panics on.

**What the eighth task cost.** With `e` in the `prims` image, the wakes that look through every
task for who is waiting got slower: a semaphore give gets its waiter running in 56–60 µs (52–56
before), a give from an interrupt in 76 µs (72), and a set that wakes two tasks in 112 and 160 µs
(104 and 152). A notification goes straight to its task and still takes 52 µs. The numbers are the
same with the new round's call taken out, so it is the extra task that costs, not the mutex.

## The bench reset bug

From the priority-inheritance commit on, the `bench` build restarted after almost every report:
the banner, a "yield round trip" line, then a fresh banner, sometimes garbled ("0 tasks, 161 ms
slices, UART 16842751 baud"). The new semaphore/mutex line rarely got out. The demo and the
inversion build ran fine, and hil's bench check passed, because the round-trip lines kept coming.

**Finding it.** Three tools, each built for this hunt:

- A loop that flashes an image, reads the serial port for a few seconds and counts the banners
  after the first: each one is a restart.
- A crash catcher: a strong `__init` replaces the C runtime's weak one, so the reset vector lands
  in our code first. A real reset stops Timer1, so if it is still running, the CPU got to address 0
  some other way. Then the catcher raises D27 for the analyser and dumps the registers, SP, MCUSR
  and all of RAM over the still-configured UART before starting normally.
- Markers: D27 pulses at chosen points of the switch path, on the analyser next to the tick (D11)
  and the task ID (D23–D25).

Every dump told the same story. The tick had preempted `pinger` right after a semaphore give's
`out SREG` turned interrupts back on, so the saved PC was the `cli` that opens the next critical
section. When `ponger` yielded back, `yield_now`'s `ret` returned into the tick handler's `reti`
(`call preempt; reti`, FreeRTOS's AVR arrangement), the `reti` returned to that `cli`, and the CPU
went off the rails with interrupts on and ended up at the reset vector. Every such resume crashed,
about one a second.

**Not a race.** Nothing in the code treats that resume differently from any other, so the
experiments went after the chip:

- With the CPU clock halved (CLKPR /2, 8 MHz, every instruction the same), the same firmware
  survived all 52 such resumes in a capture.
- At 16 MHz, a `sei` in that slot crashed too; a `nop` or a `jmp` there survived.
- 3 extra cycles anywhere in the last ~15 before the `reti` made it survive; 3 or 6 extra cycles
  earlier in the path didn't.
- VCC was 5.2 V, measured against the chip's bandgap reference.

So this ATmega2560 at 16 MHz has no margin for one instruction sequence: a context restore, `ret`
into `reti`, into an instruction that writes the I flag. What goes wrong inside the chip is more
than the pins can show, and the fix is to never run that sequence.

**The fix.** `__vector_17` is now `sbi` (awake pin), save the frame, `call on_tick`, restore the
frame, `ret`. The CPU clears I when it enters a handler, so the saved SREG has I clear; `on_tick`
sets it in the saved copy (the task had interrupts on, or the tick couldn't have fired), and
restoring SREG gives them back. Tick frames and yield frames now have the same layout and the same
exit, and the tick never resumes a task through a `reti`. With a marker on exactly that resume: 193
of them in 24 s and no restarts in 3 × 14 s. The handler is one call level shorter too:
`bench-preempt` tick → next task running went from 29.33 to 29.0 µs, and the ISR toggles D22 9.0 µs
after the edge.

One instance of the shape was left: the UART handlers called `yield_now` inside the handler when
they woke a higher-priority task, so the interrupted task later resumed through the rest of the
handler and its compiler-generated `reti`. They now ask for the switch through a software
interrupt instead ([Waking a task from an interrupt](#waking-a-task-from-an-interrupt)).

**Catching it next time.** Every hil mode now checks that the board booted exactly once. Run
against the buggy bench image, it fails on that check alone: every number on the serial port was
still inside its gate.

## The kernel crate

The scheduler's decisions are plain code over plain data: which task runs next, the sleeper list,
wait channels, semaphore counts, and mutex ownership with priority inheritance. They now live in
their own crate, `kernel/` (`mega-rtos-kernel`, `no_std`), as a `Sched<N>`. `src/sched.rs` keeps
one in a static and does the mechanism: critical sections, stacks, registers, the tick, switching.
Nothing in `kernel/` touches the hardware, so it builds for the PC too, and its unit tests run
there in milliseconds:

- `pick`: the highest Ready priority wins, idle when nothing else is Ready, equal priorities take
  turns with the current task last, and the boot context starts the scan at task 0.
- Sleepers: sorted by deadline, equal deadlines in arrival order; only a new head moves
  `next_wake`; `wake_due` pops only the due tasks and says whether one outranks the running task.
- Wait channels: `wake` readies only the tasks blocked on that channel.
- Mutexes: an uncontended lock and unlock touch only the mutex; a waiter lends its priority and
  the lock is handed straight to it, highest waiter first and the lowest id among equals; the boost
  follows a chain of owners, stops at an owner already high enough and ends around a deadlock
  cycle; unlocking keeps the boost owed to waiters on other mutexes; relocking a held mutex and
  unlocking someone else's are caught.

Breaking `pick`'s order or the priority lending on purpose makes them fail.

```bash
# On the PC; CI runs the same with --target x86_64-unknown-linux-gnu
cargo test --manifest-path kernel/Cargo.toml --target x86_64-pc-windows-gnu -Zbuild-std=std
```

Use your own host triple (`rustc -vV` prints it as `host:`). The repo's `.cargo/config.toml` builds
for the AVR with `build-std = ["core"]`; `-Zbuild-std=std` on the command line overrides that, so
the first run compiles std from source (about 40 s). The AVR-only `rustflags` moved under
`[target.avr-none]` so they don't reach the PC build, and the firmware images stayed byte-identical.

**What it cost.** On the board, against the separate statics it replaced:

| `bench`, cycles | separate statics | `Sched`, `usize` indices in `pick` | `Sched`, **`u8` indices** |
|---|---|---|---|
| yield round trip, min | 674 | 715 | **664** |
| yield round trip, avg | 687–688 | – | 677–679 |
| slowest round (a tick lands in it) | 960 | 1 001 | **950** |
| semaphore take + give | 106 | 109 | 109 |
| mutex lock + unlock | 75 | 74 | 74 |
| `bench-detail`: `next_task` / `pick` (with the timer stamps) | 165 / 90 | – | 168 / 93 |

With all the state in one struct, LLVM walked `pick`'s arrays with a pointer and kept a 16-bit
index beside it for the result, so `next_task` saved and restored four more registers on every
switch. Byte-wide indices (`N` ≤ 255, checked at compile time) fit the loop into call-clobbered
registers, and `next_task` now saves none, two fewer than with the separate statics. M6 found the
opposite (`u8` made `pick` worse), so the lesson stands: check the disassembly. `bench-detail`'s
stamps change the code around them, which is why it shows `pick` 3 cycles slower while the plain
build's round trip got 10 faster. `bench-preempt`: tick → next task running 28.92 µs (29.0
before). The demo passes all its hil checks.

**The semaphore's shortcut.** With the decisions testable on the PC, the semaphore got the mutex's
waiter count. `take` counts itself in before it blocks, and `give` scans the tasks only when the
count isn't 0, then sets it back to 0: `wake` readies every waiter, and one that finds the
semaphore taken again counts itself again. Three new tests cover it, and leaving out either the
count or the reset makes two of them fail. Uncontended take + give went from 109 to **49** cycles,
now cheaper than the mutex's 74, and its hil gate from 120 to 60.

## A short frame for `yield_now`

Every switch used to save the whole 38-byte frame. The tick and INT6 interrupt a task anywhere, so
they must, but `yield_now` is an ordinary call: the compiler already treats r0, r18–r27 and r30–r31
as destroyed by any call, and keeps r1 at 0 around it. So a yield now saves a short frame of 22
bytes: the return address, SREG (for the I flag) and the registers a called function must keep,
r2–r17, r28 and r29. RAMPZ and EIND are left out as well. In every image only the C runtime's
start-up code writes them (both 0), apart from the context restores writing the same zeros back,
so every task sees the same values.

The restore has to know which kind it is popping, and the frame can't say: its top byte is EIND
(always 0) in one and r29 (anything) in the other. So `next_task` records the kind for the task it
suspends (`SHORT`, one byte per task) and returns the next task's kind beside its SP, as a `u32`
whose top half lands in r25:r24 and whose low byte lands in r22. One `tst r22` / `brne` picks the
pops. Both kinds end the same way, restore SREG, then `ret`, so a task the tick preempted can be
resumed by another task's yield and the other way round. The inversion build does both every
round, and its waits stay the same to within one 4 µs timer step.

| On the board | whole frame always | **short frame for `yield_now`** |
|---|---|---|
| `bench`: yield round trip, min / avg | 664 / 677–679 cycles | **560** / 570–571 |
| per cooperative switch | ≈ 332 cycles, 20.75 µs | **≈ 280 cycles, 17.5 µs** |
| slowest round (a tick lands in it) | 950 | 850 |
| `bench-detail`: `next_task` / `pick`, with the timer stamps | 168 / 93 | 172 / 93 |
| `bench-preempt`: tick → next task running, median | 28.92 µs | 29.75 µs |
| demo: receive interrupt → `shell` chosen, median | 53.0 µs | 53.25 µs |
| demo: worst wake after a semaphore give | 100 µs | 92 µs |
| demo: deepest stack of `blink` / `producer` (they only ever wait through a yield) | 67 / 86 B | 51 / 70 B |
| flash: demo / `bench` | 15 078 / 6 674 B | 15 206 / 6 754 B |

The assembly of a cooperative switch shrinks by about 65 cycles (save 77 → 42, restore 75 → 44,
one `ldi` more), and keeping the flag costs `next_task` 4. The preemptive path pays for the flag
without getting anything back: 13 cycles (0.83 µs) more from the tick to the next task running.
Every hil check passes, a 30 s bench run and a 60 s demo run (590 producer → consumer events)
booted once, and the bench gates came down to 600 and 920 cycles.

## Message queues

A semaphore tells a task that something happened; a queue also tells it what. `sched::Queue<T, C>`
holds up to `C` items of any `Copy` type, copied in by `send` and out by `receive`, first in, first
out. `send` waits while the queue is full and `receive` while it is empty: FreeRTOS's `xQueueSend` /
`xQueueReceive` with an infinite timeout. The decisions live in the
[kernel crate](#the-kernel-crate) beside the semaphore's, with six new host tests (29 in all).

- **The buffer** is a ring of `C` slots with a head, a tail and a count, all bytes. The indices
  wrap with a compare, not `%`, which the AVR turns into a call (M6's lesson from `pick`).
- **Two kinds of waiter.** Receivers wait for an item and senders for room, each kind on its own
  wait channel: the address of its own waiter count. A send wakes only receivers and a receive only
  senders, and like the semaphore's `give`, each skips the scan over the tasks when the count says
  nobody waits. Every waiter of that kind is woken; one that finds the queue empty (or full) again
  counts itself again.
- **Tasks only, at first.** An interrupt handler can't wait, so it needs a send that gives up
  when the queue is full (FreeRTOS's `xQueueSendFromISR`). That came next, with the UART's receive
  buffer as its first user: [Sending to a queue from an interrupt](#sending-to-a-queue-from-an-interrupt).

**In the demo**, `producer` now sends `consumer` its events through a four-slot queue, instead of
giving a semaphore and leaving a timestamp in a shared variable. Each event carries a sequence
number and the time it was sent. Once a second `producer` sends a burst of six instead, two more
than fit: the fifth `send` finds the queue full and waits, `consumer` (priority 2) runs, and its
first `receive` wakes `producer` (priority 3), which takes the CPU straight back. The sixth goes the
same way. `consumer` counts the events that arrive out of sequence, and hil checks that bursts came
and that the count stayed at 0: a queue that dropped or overwrote an event when full would leave a
gap. A test build whose `send` dropped the item when the queue was full printed 1, 2, 3 out of
sequence, one gap per burst, and failed that check and no other.

`consumer` now runs 80 µs after a send (88 µs after the semaphore's give before). The worst case is
120 µs, every 500 ms: on that tick `blink` wakes too, and with `consumer`'s priority and an earlier
place in `pick`'s scan, it runs first. Whether the two met used to depend on whether a tick
boundary fell between their first runs, which moves whenever the image changes. The image before
the queue escaped it (worst 92 µs); the first queue image didn't, and shifting `blink` by 1 ms took
its worst case back to 88 µs. Both tasks now count their deadlines from boot, so every image has
the collision and the gate always sees the worst case.

Measuring the queue showed a weakness in the bench: timing the queue in the same loop as the
semaphore moved the semaphore from 49 to 56 cycles without touching its code, because the loop's
registers changed. Each timing loop is now a function of its own (`#[inline(never)]`), and every
number came out at or below the old one.

| On the board | semaphore before | **queue** |
|---|---|---|
| `bench`: uncontended semaphore take + give / mutex lock + unlock | 49 / 74 cycles | **47 / 74** |
| `bench`: uncontended queue send + receive (a 2-byte item) | – | **91 cycles** |
| `bench`: yield round trip, min / slowest | 560 / 850 | 559 / 849 |
| demo: `consumer` runs after the give / send, usually / at worst | 88 / 92 µs | **80 / 120 µs** (above) |
| demo: busy, ticks/s (15 events a second now, not 10) | 1.07 %, 16 | 1.23 %, 18 |
| flash: demo | 15 696 B | 17 030 B |

Most of the demo's extra flash is `consumer` (1 096 B now, its line formats five numbers with
`ufmt` inlined) and `send` for the demo's event type (292 B). All four hil modes pass; the demo has
12 checks now.

## A stack overflow check

Every task has a fixed 320-byte stack, and nothing stopped a task from running off the end of it.
The next stack down holds that task's saved registers, and below task 0's lies the kernel's own
data, so an overflow showed up later as a crash somewhere else. `stack_used` could only say
afterwards how deep each stack had been.

Now the bottom four bytes of every stack are a guard. `spawn` paints the whole stack with 0xA5, as
it did for `stack_used`, and `next_task` checks the guard each time it switches away from a task,
before any other task runs. If a guard byte has changed, the task (or an interrupt on top of it)
got within four bytes of the end, and the firmware stops. It moves to a stack nothing else uses
(the top of RAM: `main`'s stack, never resumed once the scheduler has started), sends whatever the
UART still had queued, prints the report by polling and halts with interrupts off:

```
stack overflow: task 1 wrote into the last 4 bytes of its 320 B stack; halted
```

This is FreeRTOS's `configCHECK_FOR_STACK_OVERFLOW = 2`, which checks 16 bytes. Like it, the check
can miss an overflow that jumps the guard without writing to it, such as a large local array that
a function never fills; calls and pushes write every byte on the way down.

**Testing it.** `--features overflow` builds a task that recurses one level deeper every 20 ms. A
level is only the 3-byte return address its `call` pushes (checked in the disassembly), one byte
less than the guard, so the first dive that reaches the guard writes guard bytes and nothing past
them. hil's `--mode overflow` checks that the board halts after exactly that dive: on the board the
task's stack went 311, 314, then 317 B, past the 316 B that leave the guard alone, and the report
came right after that dive, with nothing after it. Built without the check, the same image ran on
past its stack and the board restarted 8 times in 6 s with no report, failing four of the checks.
Every other mode now checks that no overflow was reported.

**The cost** is four loads and compares per switch. Getting it down to that took three versions,
measured on the bench's round trip (two switches):

| Version of the check | round trip, min | per switch |
|---|---|---|
| none | 559 cycles | – |
| one 32-bit compare, in Rust | 666 | +53 |
| four byte compares, in Rust | 621 | +31 |
| four `ld X+` / `cpi` in `asm!`, branching to the report | **609** | **+25** |

For the 32-bit compare the AVR backend first made a 0/1 value and then branched on it, and holding
all four bytes at once pushed `pick`'s loop out of its registers, so `next_task` saved two more.
Byte by byte, it copied the pointer before every load. The `asm!` version branches to a local
`rjmp` to reach the report, which lies beyond `brne`'s 64 words. What is left is the lookup of the
task's stack base (7 cycles) and four times `ld`, `cpi` and a branch (17), 25 cycles measured:
about 9 % of a cooperative switch.

| On the board | before | **with the guard check** |
|---|---|---|
| `bench`: yield round trip, min / slowest | 559 / 849 cycles | **609 / 899** |
| `bench-detail`: `next_task` / `pick`, with the timer stamps | 172 / 93 | 197 / 93 |
| `bench-preempt`: tick → next task running, median (12 MHz) | 29.75 µs | 31.33 µs |
| demo: `consumer` runs after a send, worst | 120 µs | 124 µs |
| inversion: `high` waits behind the semaphore / mutex | 22 656 / 2 176 µs | 22 672 / 2 180 µs |
| demo: flash / RAM (data + bss) | 17 030 / 2 806 B | 17 764 / 2 884 B |

The report's formatting is most of the extra flash, and its text the extra RAM (string constants
live in RAM on the AVR). The round-trip gates moved up by the same 50 cycles, to 650 and 970.

## Sending to a queue from an interrupt

A task that finds a queue full waits for room. An interrupt handler can't. It runs on top of
whichever task it interrupted, so "block the current task" would stop that task, which has nothing
to do with the queue, and the handler itself would spin with interrupts off. Handlers get a send of
their own, FreeRTOS's `xQueueSendFromISR`. `Queue::send_from_isr` puts the item in if there is
room; otherwise it drops it and returns false. It never marks the running task as anything. If a
receiver was waiting, it wakes it, and if that receiver outranks the interrupted task, it asks for
a switch through INT6, as `wake_from_isr` does (FreeRTOS's `pxHigherPriorityTaskWoken` and
`portYIELD_FROM_ISR`).

**The UART's receive side is its first user.** The 16-byte ring, its two indices and the
`RX_WAITING` flag are gone. Received bytes go through a `Queue<u8, 16>`, `read_byte` is the queue's
`receive`, and the receive interrupt sends each byte with `send_from_isr` and counts the ones it
drops. It still stamps the time when a reader is waiting, so the key → `shell` gate measures what
it did before. The transmit side stays a ring. There the interrupt is the receiver, and it wakes the
writer only once half the buffer is free, which a queue's `receive` doesn't do.

**In the kernel crate**, `send_from_isr` reports whether receivers were waiting, and
`wake_from_isr` wakes them and compares them with the interrupted task (the next part explains the
split). Three new host tests (32 in all) cover:

- the wake, and the comparison with the interrupted task's priority;
- a full queue, which drops the newest item and blocks nobody;
- the boot context, which has no priority to compare with: the receiver is woken, but no switch is
  requested.

Five deliberate mutations each fail at least one of them: blocking on a full queue, leaving the
receiver count, never reporting waiting receivers, `current_prio()` for the boot context, and never
asking for a switch.

**Keeping the wake out of the handler.** An interrupt handler saves every register it uses on
every run, whichever path it takes. It took three tries to keep the receive handler's own cost
down:

1. The first version inlined the scan over the tasks into the handler. It pushed and popped six
   more registers (r12–r17) on every byte, 24 cycles, even when nobody waited.
2. Behind a call, one extra register was left. The byte, read from UDR0 before the stamp's call,
   had to survive that call in r17. Reading UDR0 after the stamp fixed it: the USART keeps the byte,
   and the interrupt stays pending until it is read.
3. The wake was then two calls, the kernel's scan and `cut_stretch`, each saving its own
   registers. `shell` was chosen 1.4 µs later than before after a receive interrupt, and 1.25 µs
   later after a transmit one. Now one out-of-line function in `sched` does the scan and the stretch
   cut together, as the old `wake_from_isr` did for both UART handlers. That is why the kernel only
   reports that receivers wait instead of waking them itself.

What is left is 18 cycles on every received byte, counted along the path in the disassembly
(129 → 147). 10 are the new byte counter. The other 8 are the queue: it reads its receiver count
twice and wraps its tail with a compare where the ring used a mask. The analyser agrees: the
receive interrupt gets `shell` chosen 1.1 µs later.

**Testing it.** hil now types `t` and 23 spaces. The spaces arrive within 4 ms, while the shell
prints `top` for about 50 ms. The `t` has already been taken out, so 16 spaces fill the queue and
the receive interrupt has to drop the other 7. The line the shell prints after `top` must read
`rx: 24 bytes, 7 dropped (queue full)`, and on the board it does. Two test builds show the check
can fail:

- A receive interrupt that called the task-side `send` hung the board halfway through printing
  `top`, at the space that found the queue full. It blocked the task it had interrupted and then
  spun with interrupts off. Five checks failed, this one included.
- A receive buffer that overwrote its oldest byte when full (a common design for UART buffers)
  printed `24 bytes, 0 dropped` and failed only this check.

| On the board | ring buffer | **queue** |
|---|---|---|
| receive interrupt → `shell` chosen, median of 8 keys (analyser) | 62.75 µs | **63.87 µs** |
| transmit interrupt (room again) → `shell` chosen, median | 56.25 µs | 56.25 µs |
| demo: key → `shell` running (the firmware's stamp, in 4 µs steps) | 64 µs | 68 µs |
| demo: busy and ticks/s in the second with `t` | 1.24 %, 25 | 1.28 %, 26 |
| demo: `consumer` runs after a send, usually / at worst | 84 / 124 µs | 84 / 124 µs |
| inversion: `high` waits behind the semaphore / mutex | 22 672 / 2 180 µs | 22 672 / 2 180 µs |
| demo: flash / RAM (data + bss) | 17 764 / 2 884 B | 18 608 / 2 924 B |

The firmware's own key figure moved by one 4 µs step of Timer1. The busiest second has the 24
receive interrupts and the `rx:` line on top of `top`. The extra flash is `shell`, 820 B larger: its
new line (`ufmt` inlines its formatting at every `{}`) and the queue's `receive`, inlined into it.
The UART handlers and `wake_from_isr` together came out 10 B smaller. The extra RAM is mostly the
new line's text. The `bench`, `bench-detail` and `bench-preempt` images are byte-identical to
before, because they keep the polled UART. All four hil modes pass, and the demo has 14 checks now.

## Blocking with a timeout

Until now every wait was forever: `take`, `lock`, `send` and `receive` returned only once they had
what they waited for. FreeRTOS gives each of them an `xTicksToWait`. Here they get a `_timeout`
twin that takes milliseconds: `Semaphore::take_timeout`, `Mutex::lock_timeout`,
`Queue::send_timeout` and `Queue::receive_timeout`. Each returns `false` (or `None`) if the time ran
out first. The deadline is the tick `now + ms`, and the current tick is already under way, so the
wait lasts between `ms − 1` and `ms` ms, as in FreeRTOS. A timeout of 0 only tries.

**A timed wait is a wait plus a sleep.** The task is Blocked on its wait channel as before, and it
also goes on the sorted sleeper list with its deadline, flagged `timed`. Nothing new wakes it: the
tick's `wake_due` and tickless idle's `NEXT_WAKE` already handle deadlines. Whichever comes first
undoes the other, with interrupts off, so they can't both happen:

- **What it waited for comes first.** `wake` (a give, a send, a receive) or `unlock`'s handover
  finds `timed` set and takes the task off the sleeper list (`cancel_timeout`). If it was the head,
  `next_wake` moves to the new head. If the list is now empty, `next_wake` stays where it was, and
  the only cost is one tick that finds nothing due.
- **The deadline comes first.** The tick pops the task like any sleeper, but it is still counted
  in the object's waiter count, and a mutex waiter is still lending its priority. The kernel finds
  the count from the wait channel alone, because every object's channel is now the address of its
  own count: it takes the task back out and makes it Ready. For a mutex, `give_back` then lowers
  the owner to what it is still due: its own priority, or the highest priority still waiting for a
  mutex it holds. It does the same down the chain of owners and stops at the first one that
  doesn't change. FreeRTOS's `vTaskPriorityDisinheritAfterTimeout` only fixes the direct owner,
  just as its `lock` only raises the direct owner. Last, the tick checks again whether a Ready task
  now outranks the running one. That running task may be the owner that just lost a lent
  priority, which is exactly the case the inversion build shows below.

The task side is a loop in `src/sched.rs`. `take_until` either takes the semaphore (`Done`), says
the deadline has passed (`TimedOut`), or blocks (`Waiting`), and then the task yields and asks
again. A semaphore's waiters are all woken and try again, so asking again is the normal path. A
mutex is handed over, so after the yield `lock_timeout` only checks whether it now holds it.

**Keeping it off the tick's hot path.** `wake_sleepers` is called from the tick interrupt, and like
a handler it pays for every register it uses, on every path. The first version undid a timed-out
wait right inside `wake_due`'s pop loop. The call in the loop made the compiler keep the loop's
values in callee-saved registers, so it saved 11 instead of 8. Now the loop only notes that a
deadline came due. A cold, out-of-line `time_out_due` undoes the waits after the loop, finding them
by `timed`, Blocked and a passed deadline. That leaves 9 saved registers. Counted along the path in
the disassembly, a tick that wakes one sleeper costs 194 cycles instead of 177, and a tick that
wakes nobody 116 instead of 107. A wake (`give`, `send`, the receive interrupt's) checks one flag
per woken task.

The inversion build showed one more cost, in the test itself. Inlined into `high`, the two timeout
loops grew its stack frame past 63 bytes, the most an AVR load reaches from the frame pointer in one
instruction. Every local beyond that took `in`, `adiw`, `ldd`, `sbiw`, `out`, and the analyser saw
`high`'s share of the old rounds grow by 2.7 µs. The timeout rounds now go through their own
`#[inline(never)]` function.

**Testing it.** Eight new host tests (40 in all) cover:

- a timed wait sits on the sleeper list, and a give cancels its deadline;
- a deadline that comes first undoes the wait, and a zero timeout only tries;
- an early wake unlinks a task from the middle of the list, and cancelling the last one keeps
  `next_wake`;
- queue deadlines on both sides leave their own waiter count;
- a lock timeout gives the lent priority back, and the same tick sees that the running owner is now
  outranked;
- along a chain of owners, a timeout gives back only what it lent and keeps what other waiters
  lend;
- `unlock` hands over to a timed waiter and cancels its deadline.

Fourteen deliberate mutations each fail at least one of them. Among them: a wake or a handover that
leaves the deadline set, a cancel that leaves `next_wake` or the list's links behind, a timeout
that leaves the waiter counted or keeps the lent priority, a `give_back` that stops at the direct
owner or forgets what other waiters lend, a tick that doesn't check again who outranks the running
task, a `receive_until` that blocks past its deadline.

On the board, the inversion build takes turns between four kinds of rounds: the semaphore and the
mutex as before, then both again with a 1 ms timeout. `high` asks at t0 + 1 ms while `low` holds the
lock for 3 ms, so it must give up at t0 + 2, the same tick that wakes `medium`. hil checks that
`high` gave up in every timeout round, not before the deadline, and within 1 100 µs. It also checks
that `low` is back at priority 1 right after `high` gave up on its mutex. Otherwise `low` would
still be running at 3 for a lock nobody wants, and keeping `medium` out. A test build whose timeout
skipped `give_back` printed `low then at prio 3` and failed that check. Because `low` never dropped
back, five other checks failed with it: the later rounds went wrong too.

| On the board | before timeouts | **with timeouts** |
|---|---|---|
| `bench`: round trip min / slowest, cycles | 609 / 899 | 609 / 899 |
| `bench`: semaphore / mutex / queue, cycles | 47 / 74 / 91 | 47 / **70 / 90** |
| `bench-preempt`: tick → next task running, median (analyser) | 31.33 µs | 31.29 µs |
| demo: receive interrupt → `shell` chosen, median of 8 keys (analyser) | 63.75 µs | 64.50 µs |
| demo: transmit interrupt (room again) → `shell` chosen, median (analyser) | 56.25 µs | 56.75 µs |
| demo: key → `shell` running (the firmware's 4 µs stamp) | 68 µs | 72 µs |
| demo: busy, `consumer` after a send, last / worst | 1.28 %, 84 / 124 µs | 1.28 %, 88 / 124 µs |
| inversion: `high` waits behind the semaphore / mutex (stamp) | 22 672 / 2 180 µs | 22 676 / 2 184 µs |
| inversion: the same on the analyser | 22 856.5 / 2 200.5 µs | 22 860.3 / 2 203.7 µs |
| inversion: `high` gives up after 1 ms, semaphore / mutex (stamp) | – | 1 024 / 1 032 µs |
| inversion: the same on the analyser, all 10 timeout rounds | – | 1 028.8–1 034.8 µs |
| flash / RAM: demo, bench | 18 608 / 2 924, 8 634 / 1 380 B | 19 488 / 2 930, 9 416 / 1 384 B |

The bench's mutex and queue got 4 and 1 cycles faster only because the registers came out
differently; no instruction on their path is new. The old inversion rounds are 3–4 µs slower on the
analyser: the tick that wakes `medium` inside the wait (+17 cycles), the unlock or give (a flag
check), and less than 1 µs in `high`. Giving up takes about 30 µs past the deadline tick:
`wake_sleepers`, `time_out_due` (with `give_back` for the mutex, 6 µs more), and the switch.
Every image carries this code whether it uses timeouts or not: about 800 B of flash, a flag per
task, and the tick's 9–17 cycles. FreeRTOS makes features like this optional (`INCLUDE_…`); here a
cargo feature could do the same if it ever matters. All five hil modes pass (demo, bench, preempt,
inversion, overflow), and the inversion mode has 12 checks now.

## Task notifications, event groups and software timers

Three more of FreeRTOS's primitives, each built on the wait channels and timed waits the kernel
already had. Notifications let one task or interrupt wake a particular task. Event groups are
shared flags that several tasks can wait for. Software timers run a function later, or every
period, in a task of their own.

### Task notifications

Every task has 32 notification bits. `sched::notify(task, bits)` sets some of them, and
`notify_wait(mask)` waits until one of the bits in `mask` is set, then returns those bits and
clears them. This is FreeRTOS's `xTaskNotify` with `eSetBits` and `xTaskNotifyWait`, with one
difference: FreeRTOS's wait returns on any notification, while this one waits for its mask, and
bits outside the mask stay set for a later wait. So two users of one task's bits, a driver and the
application, leave each other's alone. `notify_wait_timeout` gives up after `ms` milliseconds, and
interrupt handlers have `notify_from_isr`, which asks for a switch when the woken task outranks the
interrupted one, as `wake_from_isr` does.

A notify names its task, so it needs no object and no scan: it sets the bits and, if that task
waits for one of them, makes it Ready. Each task's `notify_waiting` byte says whether it waits, and
its address is the task's wait channel. That keeps timeouts working with nothing new: a deadline
undoes the wait through the channel, as it does for a semaphore's waiter count.

**The UART's transmit side is the first user.** A writer that finds the 128-byte buffer full used to
block on the buffer's address, and the transmit interrupt woke it with `wake_from_isr`, which
scans the tasks for waiters on that channel. Only one task writes at a time (the callers share the
UART through a lock), so the interrupt can know exactly whom to wake. The writer now notes its
task id and waits for bit 31 (`NOTIFY_ROOM`, the top bit, so tasks keep the low ones), and the
interrupt notifies it once half the buffer is free. The wait first made `write_byte` save 12
registers on every byte, full buffer or not. Moved into a cold, out-of-line `wait_for_room`, it
left `write_byte` at 50 instructions and 3 saved registers, against 86 and 7 before. That saving
comes from moving the wait out of line, not from notifications: the old wait could have been moved
out the same way.

**What it costs.** In the bench, a task notifying itself and taking the bit costs 93 cycles,
against 35 for a semaphore's take + give (100 and 47 before [a fix to the
benchmark](#clean-timing-windows-in-the-benchmark)). Each half finds the task's 4-byte bits and
mask by multiplying its id by 4, in its own critical section that reloads `current`.
On the board a notify
to a waiting higher-priority task gets it running 48–52 µs later, and a semaphore give 48 µs: the
same at the stamp's 4 µs resolution. **So notifications are not faster here.** FreeRTOS's are,
because its semaphores are queues underneath, while this kernel's semaphore is already a counter
with a waiter count. What notifications add is a wake aimed at one task without an object, and 32
independent bits per task.

### Event groups

`EventGroup` holds 32 bits that tasks `set`, `clear` and `wait` for (FreeRTOS's
`xEventGroupSetBits`, `xEventGroupClearBits`, `xEventGroupWaitBits`). A task waits for any bit of a
mask, or with `event::ALL` for all of them, and with `event::CLEAR` the bits of its mask are cleared
when its wait ends. `wait_timeout` gives up after `ms` milliseconds. Where a semaphore counts, these
are flags: setting a bit twice is setting it once. They suit state that several tasks look at
("the network is up", "all three sensors have a reading").

Waiters block on the group's channel, the address of its waiter count. `set` ORs the bits in, and
with nobody waiting that is all. Otherwise `settle` scans the tasks blocked on the group and wakes
every one whose condition now holds. Two details follow FreeRTOS:

- **Each woken task gets the bits as they were at the `set`** (kept per task in `wait_got`). By the
  time it runs, another waiter's clear-on-exit or a `clear` may have changed the group.
- **Clear-on-exit happens after the scan.** The bits to clear are collected while waking and
  cleared at the end, so two waiters for the same bit both get it, even if the first one woken
  clears it.

A wait for a group and a wait for notifications share the per-task mask: a task waits for one
thing at a time, and a notify only looks at the mask when that task's `notify_waiting` is set.
Interrupt handlers have `set_from_isr`, which settles the waiters right in the handler. FreeRTOS
hands that job to its timer task; [why not here](#set-in-the-handler-not-in-the-daemon).

### Software timers

`Timer::new(id, callback)` makes a timer, usually in a static, and `start(after, period)` runs the
callback `after` ms from now, then every `period` ms, or once if `period` is 0. `start_at` takes an
absolute tick, so a timer can line up with other deadlines, and `stop` and `active` do what they
say. The callbacks run one after another in a task of their own, the timer daemon (FreeRTOS's timer
service task), with interrupts on. They may take locks, send, notify, and start or stop timers,
but they must not block, or every other timer waits too.

The table lives in the kernel crate (`kernel::Timers`), so its rules have host tests:

- An auto-reload timer's next expiry is its last one plus the period, not the time the daemon got
  round to it. A late daemon delays one callback but doesn't shift the ones after it.
- A daemon more than a period behind gets the timer once for each period it missed, as FreeRTOS
  (10.5 on) calls the callback for each.
- Expiries are compared by their signed difference, like the sleeper list's deadlines, so they
  keep working across the `u32` wrap.

FreeRTOS's `xTimerStart` sends a command to the daemon through a queue. Here `start` and `stop`
change the table themselves, with interrupts off, and `start` notifies the daemon (bit `WAKE`) so it
works out again how long it may sleep. A notification that comes while the daemon is busy stays
set, so the daemon sees it before it sleeps, and no start is missed. `stop` doesn't wake it: at
worst the daemon wakes once for nothing, finds nothing due, and sleeps again.

The daemon's loop asks the table one question, `pop_due(now)`, which answers `Run(id)` (that timer
expired and has moved on, or stopped if it was a one-shot), `At(tick)` (nothing is due before that
tick), or `Idle` (no timer runs). It runs the callback outside the critical section and asks again,
or waits for `WAKE` until the tick, or without a deadline.

**In the demo, task 2 is now the daemon**, and `blink` is a 250 ms timer callback instead of a task
that slept. The daemon shares `consumer`'s priority and comes first in `pick`'s scan, so on the
ticks it shares with `producer` (every 500 ms) `consumer` waits for it, as it waited for `blink`.
That is the demo's worst wake-up, and the daemon made it slower: **124 → 156 µs** (88 µs on the
other ticks, as before). The first version was 168 µs. Its daemon asked the table three times per
wake (is a timer due, is another, when is the next), and each scan was an out-of-line call that
saved 8 registers and reloaded the best expiry from the table at every step: about 140 cycles a
scan. Now one question answers both "what is due" and "until when", and the scan, inlined, keeps
the best expiry in registers: about 90 cycles with one timer running. The rest is what a general
daemon does that `blink` didn't: a second scan after the callback (a callback may start or stop
timers, so the table must be read again), an indirect call, and a notification wait with a
deadline instead of a sleep, which checks the bits before and after. The gate moved to 180 µs.

**One scan per callback (2026-12-13).** The demo has two spare task-ID codes, 6 and 7, so a test
build had the daemon show them at points in its loop, and the analyser split its run (70.75 µs
with the markers):
switching in and the first scan 23.75 µs, `blink` 2 µs, the second scan 10.5 µs, the wait and
switching out 34.5 µs. The daemon wakes at the tick its last scan named, and when nothing has
started or stopped a timer meanwhile, the table still holds exactly what that scan saw. So the
table now keeps that scan's answer (`soonest`, while `fresh`); `start`, `stop` and every pop clear
`fresh`, and `pop_due` scans only when it is clear. The fields became private so nothing else can
change the table behind the answer's back. Switching in plus the first scan fell to 17.0 µs. Storing
the answer first made the other scan 2 µs slower: `earliest` returned an `Option`, and turning `None`
into the stored pair took three compare-and-selects. It now returns the pair itself, `(M, 0)` for no
timer, with byte-wide ids as in `pick`, and that scan is back to 10.75 µs.

| On the board | before | after |
|---|---|---|
| the daemon's run, ID 2 shown → the next task's ID (analyser, demo) | 67.75–69.75 µs | 60.75–63.0 µs |
| `consumer` running after a shared tick (analyser) | 222.5 / 291.0 µs | 215.75 / 284.0 µs |
| demo: `consumer`'s worst wake after a send (the firmware's 4 µs stamp) | 156 µs | 148 µs |
| prims: a 10 ms timer's callback after its tick | 104 µs | 96 µs |

The rest of the run is the wait, 14 µs (the notification check, blocking, the sleeper-list
insert), and the switch's save half, 21 µs (the registers, the run-time charge, `pick` over six
tasks); neither repeats work the way the second scan did. A new host test restarts, stops and adds
timers between a scan and the wake it named; leaving out any one of the three places that clear
`fresh` fails it and the model test.

One more cost shows on the stacks. Interrupts run on whichever task they interrupt, usually
`idle`. Every 250 ms the tick now times out the daemon's wait through `time_out_due`, which saves 14
registers, a path `blink`'s plain sleep never took. `idle`'s deepest stack grew by exactly those
17 B (14 registers plus a 3-byte return address), 57 → 74 B, and `report`'s by 13 B.

### Testing them

Nineteen new host tests (59 in all) cover:

- notifications: a wake only for a bit the task waits for, a notify that comes before the wait
  (kept, and repeats collapse into one), a task waiting for other bits staying blocked, a deadline
  and its cancel, and a notify from an interrupt (compared with the interrupted task, never a
  switch at boot);
- event groups: any and all, a shared bit with clear-on-exit, a pulse (set and cleared before the
  waiter runs), a wait that is already met, a woken waiter that outranks the setter, a deadline and
  its cancel, and notifications and groups kept apart;
- timers: a one-shot, phase kept, catch-up, ordering and ties, stop and restart, the `u32` wrap,
  and `pop_due`'s answers.

40 deliberate mutations (12 for notifications, 17 for event groups, 11 for timers) each fail at
least one of them.

On the board, a new image (`--features prims`, `hil --mode prims`) runs one round after another and
prints three lines a round, which hil checks in every round (a fourth, interrupt wakes inside a
tickless stretch, came with [the tickless fix](#now-behind-after-a-cut-fixed-2026-12-10)):

- **Notifications.** `driver` notifies `a` with a bit `a` doesn't wait for (it must stay blocked),
  then with the one it waits for: `a` outranks `driver`, so it must have run by the time `notify`
  returns. `a` then takes the first bit, which must still be set. `driver` times the wake, and a
  semaphore give to `a` the same way, then waits 20 ms for a notification that never comes.
- **Event groups.** `driver` sets one of the two bits `a` waits for (all of them, with
  clear-on-exit), then the bit `b` waits for along with `a`'s second one. That one `set` completes
  both waits: `a` and then `b` must run before it returns, both seeing `a`'s bits, and `a`'s clear
  must leave the group empty. Then a 20 ms wait for a bit nobody sets.
- **Timers.** A 10 ms auto-reload timer must run exactly 100 times in 990 ms, then stay stopped. A
  50 ms one-shot must run once, 49–50 ms after its start. Last, `driver` starts a 1 s one-shot and
  then, while the daemon sleeps until it, a 15 ms one, which only fires on time if `start` woke
  the daemon.

Both timeouts must end between `ms − 1` and `ms`, and the board's answer is 19.57–19.81 ms of 20.
The three lines (about 300 bytes) also overfill the transmit buffer every round, so `driver`
waits for room through `notify_from_isr` each time. The timer runs 96 µs after its tick on every
one of the 100 runs: the tick that ends idle's stretched period times out the daemon's wait, the
switch, and the scan. Gates: a notify wake ≤ 64 µs, a timer ≤ 120 µs late, and notify + wait ≤ 120
cycles in the bench.

Twelve deliberately broken images, each one line different, show that every new check can fail:

| Broken | What hil saw |
|---|---|
| `notify` doesn't switch to the task it woke | switched at once `no`, and the wake gate |
| `notify_wait` clears every bit, not only its mask's | only the banner (below): 13 of the 16 checks then failed |
| `set` wakes only the first waiter whose condition holds | only the banner: 13 failed |
| `settle` ignores clear-on-exit | only the banner: 13 failed |
| a woken waiter reads the group, not what was set | both got the bits `no` (`a`'s clear had emptied it) |
| a timeout's deadline a tick late | timeouts after 20.81 ms (notify) and 20.77 ms (event) of 20 |
| an auto-reload period a tick long | 91 runs instead of 100, and the late gate |
| the daemon sleeps a tick past each expiry | 99 runs, 1 096 µs late, both one-shots 1 ms late |
| `stop` does nothing | stopped `no` |
| `start` expires a tick late | both one-shots 1 ms late |
| `start` doesn't wake the daemon | no timer ran at all: the daemon slept from boot |
| `notify` yields even with nobody to wake (bench) | notify + wait 697 cycles, gate 120 |

The three that printed only the banner failed the same way. Each bug left `EV_B` set with nobody
to clear it: `a` stuck waiting for a bit already cleared, `a` never woken, or no clear at all. `b`
waits for any of `EV_B`, so its wait returned at once, every time, and it looped forever above
`driver`. The tool tests keep the real lines from these runs (`test_prims_broken_builds`).

**A bug the no-wake build turned up.** That build also failed a check it wasn't aimed at: in some
rounds its 20 ms notify timeout ended after 18.64–18.72 ms, a tick early. The cause is older, in
tickless idle, and that build's timing happened to hit it. When an interrupt woke a task within
32 µs (`MARGIN`, since removed) of a millisecond boundary, `cut_stretch` couldn't end the period at
that boundary, because the counter might pass the new compare value before the write landed. So it
ended the period at the boundary after that, 2 ms after the last credited tick. For the millisecond
in between, the woken task ran with `now()` one tick behind, and a deadline it computed then came a
tick early. An instrumented build caught it: every short wait started 1.44 ms into a cut 2 ms
period, and the others in a plain 1 ms one. Reading the code, `cut_stretch`'s other early return
(the stretch ends within a millisecond or two anyway) left `now()` behind the same way. The normal
images hadn't hit it in any run, but it broke the `ms − 1` promise. It is fixed now:
[`now()` behind after a cut](#now-behind-after-a-cut-fixed-2026-12-10).

| On the board | before | **after** |
|---|---|---|
| `bench`: round trip min / slowest, cycles | 609 / 899 | 609 / 899 |
| `bench`: semaphore / mutex / queue / **notify + wait**, cycles | 47 / 70 / 90 / – | 47 / 70 / 90 / **100** |
| demo: busy (busiest second after start-up) | 1.28–1.29 % | 1.22 % |
| demo: `consumer` runs after a send, usually / at worst | 88 / 124 µs | 88 / **156 µs** |
| demo: key → `shell` running (the firmware's 4 µs stamp) | 68 µs | 72 µs |
| demo: receive / transmit interrupt → `shell` chosen (analyser, median) | 64.50 / 56.75 µs | 65.00 / **54.25 µs** |
| bench-preempt: tick → next task running (analyser, median) | 31.29–31.33 µs | 31.25–31.33 µs |
| demo: deepest stack of `idle` / `report` / task 2 | 57 / 154 / 53 B | 74 / 167 / 52 B |
| inversion: `high` waits behind the semaphore / mutex; gives up after | 22 676 / 2 184; 1 024 / 1 032 µs | the same |
| overflow: halts at | 314 → 317 B | the same |
| prims: notify / semaphore wake; timer late; timeouts of 20 ms | – | 48–52 / 48 µs; 96 µs; 19 568–19 808 µs |
| flash / RAM: demo, bench | 19 488 / 2 930, 9 416 / 1 384 B | 21 570 / 3 060, 10 272 / 1 444 B |

The demo's "before" column is the previous commit's image, run the same evening; the rest are
that commit's own measurements, from the day before. The key figure moved by one 4 µs step of the
stamp, and the old image gave 68 µs this evening and 72 µs the day before. The demo's busy time fell
a little, already in a build with only the new `write_byte` (1.21 %): printing costs less per byte. The extra RAM is 14 bytes per task (bits,
mask, `notify_waiting`, the group flags and `wait_got`), plus in the demo the timer table (36 B)
and its callbacks. All six hil modes pass (demo, bench, preempt, inversion, overflow, prims), and
the rebuilt images are byte-identical to the ones the board ran.

The analyser rows came a night later (the analyser had dropped off the USB hub), with both images
flashed in turn, two runs each. The transmit interrupt now wakes the writer with `notify_from_isr`,
which names the task, where the old buffer channel's wake scanned for waiters: `shell` is chosen
2.5 µs sooner. The receive side still scans; its 0.5 µs is two steps of the analyser's 0.25 µs.

## Giving, setting and starting timers from an interrupt

Interrupt handlers could send to a queue and notify a task. Now they can also give a semaphore, set
bits in an event group, and start or stop a software timer: `Semaphore::give_from_isr`,
`EventGroup::set_from_isr`, `Timer::start_from_isr` and `stop_from_isr` (FreeRTOS's
`xSemaphoreGiveFromISR`, `xEventGroupSetBitsFromISR`, `xTimerStartFromISR` and `xTimerStopFromISR`).
They keep the rules [`send_from_isr`](#sending-to-a-queue-from-an-interrupt) set. They never block
and never treat the interrupted task as the caller. Each task they wake is compared with the
interrupted task's priority, and if one outranks it, they cut the tickless stretch and ask for a
switch through INT6. Before the scheduler starts there is no interrupted task; the kernel then
compares with the highest possible priority, so nothing outranks it and no switch is asked for.

### Give

The kernel's `give_from_isr` adds one to the count and says whether anyone waits. When someone
does, the out-of-line `wake_from_isr` that the UART's receive interrupt uses wakes them and cuts the
stretch. The counting part is inlined into the handler, so a give that wakes nobody calls nothing.

### Set in the handler, not in the daemon

FreeRTOS's `xEventGroupSetBitsFromISR` doesn't set the bits. It queues the set for its timer task.
A set walks every task waiting on the group, an unknown number, and FreeRTOS doesn't do work of
unknown length inside an interrupt or with interrupts off. Its timer task does the walk with the
scheduler locked and interrupts on. Neither reason holds here. Every kernel operation already runs
with interrupts off, the task-side `set` included, so deferring would not make the walk
interruptible. It would only move it into a task. And the walk has a bound: it looks at each task
once, 7 in the prims image.

So both were built, as scratch prims images whose `driver` ran only the from-interrupt rounds. The
awake pin (D26) marks the handler's first instruction, and D27 falls at the end of its body. The
deferred one ORs the
bits into a pending word and notifies the daemon, which calls the task-side `set`. Each image was
flashed in turn and captured for 3 s, 41 interrupts of each kind:

| From Timer3's compare C interrupt (analyser, median) | **set in the handler** | set deferred to the daemon |
|---|---|---|
| the handler, first instruction to the end of its body | 58.75 µs | 23.75 µs |
| first task chosen | 87.0 µs (`c`) | 51.5 µs (the daemon) |
| the daemon's `set`, with interrupts off | – | 41.75 µs |
| `c` chosen / `d` chosen | **87.0 / 135.75 µs** | 145.75 / 194.25 µs |
| `c` / `d` running (the firmware's 4 µs stamp) | 104 / 152 µs | 160 / 208 µs |

**It stays in the handler.** The waiters run about 58 µs sooner. Deferring makes the handler 35 µs
shorter and gets the first switch 35.5 µs sooner, but that switch goes to the daemon, which then
spends 42 µs with interrupts off on the same walk. So deferring splits the time with interrupts off
into two pieces, 24 and 42 µs instead of 59, which would only matter to an interrupt that can't wait
59 µs. It also needs somewhere to keep the pending bits (FreeRTOS's timer queue, which can be full,
so its set from an interrupt can fail), puts a trip through the daemon before any waiter runs, and
ties the waiters' latency to the daemon's priority.

The set's handler takes 28.5 µs longer than a give's (58.75 against 30.25 µs). Most of that is
`settle`, out of line: it saves 18 registers, keeps a 12-byte frame for the 32-bit values it runs
out of registers for, and looks at all 7 tasks. A cheaper `settle` would speed up the task-side
`set` too. That is left for later.

### Timers, and a stale `now()`

`start_from_isr` writes the timer table itself (interrupts are already off) and wakes the daemon
with `notify_from_isr`, which compares the daemon with the interrupted task like every wake from a
handler. FreeRTOS posts a command to its timer task's queue instead, and that can also be full.
`stop_from_isr` only clears the table entry. As with the task-side `stop`, the daemon isn't woken;
at worst it wakes once for nothing (one such wake blinded a check, below).

**Starting a timer has to cut the stretch first.** In a stretched period the tick count only moves
when something ends or cuts the period, so 7.5 ms into a stretch `now()` still says the tick the
stretch began on. Tasks never see that, because they only run after a cut. A handler does see it:
`start_from_isr` reads `now()` to work out the expiry, before anything has cut. A 5 ms timer
started there would expire 2 ticks in the past and run at once. So `start_from_isr` calls
`cut_stretch` before it reads the clock, whether or not the daemon will outrank the interrupted
task.

### Testing them

**Host tests.** Seven new ones (66 in all) cover a give and a set from an interrupt: the wake (every
waiter a set completes) and the comparison with the interrupted task, nobody waiting (the give only
counts, the set only sets), a woken waiter's deadline cancelled, and never a switch at boot. One
more puts the timer table and `notify_from_isr` together: a timer started from an interrupt wakes
the daemon out of its timed wait. 12 deliberate mutations of the new code each fail at least one
test. One of them, a give that blocks the interrupted task, is caught when the test build checks
one of the kernel's `assert_unchecked` hints: at boot there is no current task to block, and the
check aborts the run. `settle` now takes the priority to compare with, so the 40
older mutations were run again too, and all are still caught.

**On the board.** The prims image gets two more tasks, `c` (priority 3) and `d` (priority 2), and
Timer3's compare C interrupt (vector 34; compare B does the edge sweep) makes one call per
interrupt, half-way through a millisecond of a 20 ms stretch: stop a running 10 ms one-shot 5.5 ms
in, give the semaphore `c` waits on 3.5 ms in, set the bit `c` and `d` wait for 7.5 ms in, and
start a 5 ms one-shot 7.5 ms in. `c`, `d` and the timer's callback read Timer3 when they run, so
each latency counts from the interrupt itself. Eight new checks, 27 in all:

- every interrupt came inside an unbroken stretch: the handler notes `now()` first, and it must be
  exactly as many ticks stale as the interrupt is into the stretch (give 3, set 7, start 7, stop 5;
  below, why);
- a give wakes `c`, running within 90 µs (72 now);
- one set wakes `c` and then `d`, both get the bit, and their clear-on-exit empties the group; `c`
  runs within 130 µs (104 now; deferred, it would be 160);
- a timer started from the handler runs, 4–5 ms after the interrupt and not early (4 600 µs now);
- a timer stopped from the handler never runs.

**The first broken images found two holes in the check itself.** Of eight images, one per check,
six failed the checks they were aimed at. The other two:

- **A start that didn't cut the stretch passed everything.** Its timer ran 4 604 µs after the
  interrupt, like the good image's. The analyser showed why: the daemon woke 7 ms into the start
  round, half a millisecond before the interrupt, and that tick ended the stretch, so `now()` was
  right anyway. The wake-up was left over from FAR, the 1 s one-shot the timer part stops after
  32 ms. A task-side `stop` doesn't wake the daemon, so it sleeps on toward FAR's old expiry. With
  the from-interrupt rounds added after the edge sweep, that expiry came 19 ms after the first of
  them began: 7 ms into the start round. (In the builds that asked for no switch, the give and set
  rounds lasted until then, so the same tick ended their stretches 19 and 15 ms in, not 20.) Now
  the stop round comes first. Its
  `STOPPED.start` makes the daemon plan again, which drops the stale wake-up. And the handler's
  `now()` check makes the condition visible: a stretch that ends early fails the run, where before
  it quietly blinded the other checks.
- **A give that never woke `c` printed only the banner.** With `c` still on the semaphore, the set
  woke only `d`, which didn't clear the bit. So EV_S stayed set, and `d`'s next wait returned at
  once, forever, above `driver`: the trap three of the event-group images fell into. `d` now clears
  too.

Run again with both fixes, and with a ninth image that puts the stop round back last, each image
fails what it was aimed at:

| Broken | What hil saw |
|---|---|
| `give_from_isr` counts but never wakes the waiters | give woke `c` `no`; `c`, still on the semaphore, missed the set too |
| the give wakes but asks for no switch (and cuts no stretch) | `c` ran 16 572 µs after the interrupt, when the stretch ended; the give gate |
| `set_bits_from_isr` sets the bits but wakes nobody | set `no`; from the second round on, give `no` too (`c` still waited on the group) |
| the set wakes but asks for no switch | `c` ran 12 572 µs after the interrupt; the set gate |
| a woken waiter reads the group after clear-on-exit | both got the bit `no`, here and in the event-group round |
| `start_from_isr` reads `now()` without cutting the stretch | the timer ran 88 µs after the interrupt instead of 4–5 ms |
| `start_from_isr` doesn't wake the daemon | the timer never ran |
| `stop_from_isr` does nothing | the stopped timer ran once |
| the stop round last again | `now()` 0 ticks stale in the start round, and every other check passed, the start check included |

The tool tests keep these lines (`test_prims_broken_from_isr_builds`).

**What it costs.** Nothing outside the prims image. The other six images build to the same flash
bytes as before: the new calls are only used there, and the kernel change (`wake` and `settle` now
take the priority to compare with) compiles to the same instructions. Their hil runs give the
numbers they gave before: bench 609 / 899 cycles a round trip, 47 / 70 / 90 / 100 for semaphore,
mutex, queue and notify; inversion 22 676 / 2 184 µs; overflow halts at 314 → 317 B; the demo 1.22 %
busy, `consumer` 88 / 156 µs after a send, and a key 64 µs (the firmware's 4 µs stamp, one step
under the 68 µs of the last runs). All six modes pass.

| prims, on the board | before | **after** |
|---|---|---|
| notify / semaphore wake; timer late; timeouts of 20 ms | 48–52 / 44–48 µs; 96 µs; 19 772–19 808 µs | 52 / 52–56 µs; 104 µs; 19 748–19 796 µs |
| from an interrupt: give → `c` running; set → `c` / `d`; a 5 ms timer ran after | – | **72; 104 / 152; 4 600 µs** |
| flash / RAM | 20 072 / 2 630 B | 24 296 / 3 561 B |

The prims image has two more tasks and two more timers, so its kernel scans more each time. Its
older wake figures moved by one or two of the stamp's 4 µs steps, and the 20 ms timeouts now end
19.75–19.80 ms in, still inside `ms − 1` to `ms`. Which scan accounts for which step wasn't
measured. The gates stay where they were.

## Model-based random tests

Each unit test sets up one situation and checks one decision. None of them can find the situation
nobody thought to write down: a deadline that ends a wait while a priority is lent down a chain, a
give from an interrupt that wakes the task at the head of the sleeper list, a handover to a timed
waiter in the tick its deadline comes. `kernel/tests/model.rs` generates sequences like these at
random and checks the kernel against a small reference model after every step.

**The harness** drives `Sched` the way `src/sched.rs` does. Idle and five tasks (priorities 1 to 4,
drawn for each run, so equal priorities are common) share two semaphores, three mutexes (each
recursive in half the runs), a two-item queue, a 6-byte stream buffer and an event group. Each step
is one of three things:

- **The running task makes a call.** It can sleep, take, give, lock, unlock, send, receive, notify,
  wait for notification bits, set, wait for or clear event bits, write to or read from the stream
  buffer, or yield. Half the blocking calls
  have a deadline: 0 to 5 ticks ahead, or up to 15 for a mutex. Tasks hold mutexes for a while
  (each call unlocks one with a chance of 15 %), so waits for mutexes pile up into chains. It may
  lock a recursive one it holds again. A task that blocked makes its call again when it next runs,
  as the firmware's wrappers loop.
- **A tick.** `wake_due` runs when `next_wake` has come, and the 5-tick time slice applies.
- **An interrupt.** A give, send, notify, set or stream send from an interrupt.

Whenever a call says to switch, or the task blocked, the harness picks the next task.

**The model** keeps the same facts in the plainest form: each task's state and what it waits for,
semaphore counts, mutex owners and lock depths, the queue and the stream buffer as `VecDeque`s, and
the event and notification bits. The kernel caches some facts: waiter counts, the sorted sleeper list and inherited priorities. The model
recomputes these every time.

Take inherited priorities. The model starts from each task's own priority, raises it to that of
every task waiting for a mutex it holds, and repeats until nothing changes. The kernel gets there
step by step: `lend` when a task starts to wait, `give_back` when a wait times out, and `keep` on
unlock. The model shares none of that code or its shortcuts.

**After every step** the test checks:

- **The highest-priority Ready task runs.** `pick` takes turns among equals in the documented order.
  Every switch flag a call returns is exactly "a Ready task now outranks the running (or
  interrupted) one", so a missed switch and a needless one both fail.
- **Nothing is lost or woken twice.** These all match the model:
  - each task's state, wait channel, deadline and wait mask;
  - each count, owner, lock depth and waiter count;
  - the queue's items, in order, each received once;
  - the stream buffer's bytes, each read once and in order;
  - the event and notification bits;
  - every value a call returns.
- **Inherited priorities come back exactly.** Each task's priority equals the model's, no higher and
  no lower.
- **The sleeper list is right.** It holds exactly the tasks with a deadline, soonest first across
  the `u32` wrap, and `next_wake` is never after its head.

**Range of the runs.**

- Runs start at tick 0, just before the `u32` wrap, or just before the signed half-way point.
- Tasks lock mutexes in index order, so the runs never deadlock.
- The unit test `the_chain_walk_ends_around_a_deadlock_cycle` covers cycles. A cycle doesn't give
  up a lent priority when an outside waiter times out. Its tasks are all blocked, so nothing
  runs at the stale priority. They give it up when one of their own waits times out.
- The timer table gets its own random test against a sorted list. Due timers come out soonest
  first, the lowest id among equals, and an auto-reload timer comes out once per period.

**Seeds and reproducibility.**

- The random numbers come from a 64-bit xorshift seeded through splitmix64: about 15 lines and no
  new dependency.
- The seeds are fixed (0 to 399, 400 steps each), so CI runs the same 160 000 steps every time.
  They take about a second.
- A failure prints the seed and the last 40 calls. `MODEL_SEED=n` replays one seed, and
  `MODEL_SEED_BASE`, `MODEL_SEEDS` and `MODEL_STEPS` explore other runs.

The test also counts how often it reaches the interesting cases, and fails if any count falls below
a floor. That way a change to the harness can't quietly stop testing them. The 400 runs reach:

- 8 925 blocked calls, at least 572 of each kind;
- 3 066 waits ended by their deadline, 717 of them waits for a mutex;
- 570 handovers;
- a lent priority on 34 788 steps, and one lent down a chain on 11 603;
- 6 129 switch flags;
- 2 074 items dropped by a send from an interrupt into a full queue;
- 1 829 locks of a recursive mutex by the task already holding it;
- 4 432 stream sends that found room for only part of their bytes;
- 830 suspends and 193 deletes, and 17 resumes that handed over a mutex freed while its only
  waiters were suspended.

**What it found in the kernel.** Nothing. Further runs all matched the model at every step:

- 100 000 more seeds of 400 steps;
- 2 000 seeds of 20 000 steps.

Both were run with the first version of the harness (see below), again with the finished one, and
once more after it learned recursive mutexes and stream buffers, and again with suspend, resume and
delete: 400 million steps in all.

**Does it notice a broken kernel?** Earlier milestones left 52 deliberate mutations: small,
plausible bugs in notifications, event groups, timers and the calls from an interrupt. For this test
26 more break the core: `pick`'s turn-taking, the sleeper list's order across the wrap, `wake_due`
and `time_out_due`, lending and giving back priorities down a chain, the handover on unlock, the
queue's wrap, and which tasks a send or receive wakes. The watchdog, the recursive mutex, the
stream buffer and suspend/resume/delete added theirs later. Each was applied on its own, and the unit
tests and the model test (400 seeds) run against it:

| Mutations of | Count | Unit tests | Model test |
|---|---|---|---|
| task notifications | 12 | 12 | 11 |
| event groups | 17 | 17 | 17 |
| software timers | 11 | 11 | 11 (its timer test) |
| calls from an interrupt | 12 | 12 | 11 |
| the core (new) | 26 | 26 (24 before this test) | 26 |
| the task watchdog (2026-12-13) | 2 | 2 | 2 (its own model test) |
| the recursive mutex (2026-12-13) | 5 | 5 | 3 |
| the stream buffer (2026-12-13) | 11 | 11 | 11 |
| suspend, resume and delete (2026-12-13) | 13 | 13 | 13 |

The model test misses four, which the unit tests cover. Two only change what an interrupt does
before the scheduler starts (the boot context's priority), which the harness never reaches. The other
two let a task unlock a recursive mutex it doesn't hold, and allow one lock too few: the harness
makes no illegal call and never gets 256 deep.

The first run of the mutations showed three gaps, all now closed:

- **A free mutex with a deadline that has come.** A `lock_until` that gave up at once instead of
  taking it passed every unit test; the model test caught it. New unit test:
  `a_deadline_that_has_come_still_takes_a_free_mutex`.
- **Giving back a raised priority.** When a wait times out, `give_back` recomputes each owner's
  priority from its waiters. A version that counted the waiters' own priorities instead of their
  raised ones passed both. It takes a chain (a task boosted by its own waiter, itself waiting for a
  mutex) and a timeout of another waiter on the same mutex. In the first harness, with priorities
  1 to 3, all waits 0 to 5 ticks and each call unlocking a held mutex with a chance of 30 %, about
  1.5 seeds in 1 000 reached that; none of the 400 in CI did. With priorities 1 to 4, more locking,
  longer holds and mutex deadlines up to 15 ticks, the first failing seed was 37, and every block of
  1 000 seeds tried (ten) had one. New unit test:
  `a_timeout_keeps_what_a_waiter_lends_for_its_own_waiters`.
- **A give from an interrupt that always reports waiters.** The harness ignored the value, so this
  cost nothing but a wasted scan. It now checks what `give_from_isr` and `send_from_isr` return.

## A task watchdog

A task can stop without crashing: two tasks each waiting for the other's mutex, a wait for a byte
that never comes, a loop that never ends. The other tasks carry on, the tick keeps running, and
nothing notices. The ATmega2560 has a hardware watchdog, a timer on its own 128 kHz oscillator that
resets the chip unless the program executes `wdr` in time, but on its own it only catches a CPU that
has stopped altogether: while the tick runs, whatever feeds the watchdog keeps feeding it.

So the firmware feeds it only while every watched task is on time. A task calls
`watchdog::watch(period_ms)` and from then on must call `check_in()` at least once per period, and
`unwatch()` before it waits longer than that on purpose. FreeRTOS has nothing like this built in;
ESP-IDF's task watchdog is the nearest match. The bookkeeping is plain data in the kernel crate,
`Watch<N>`: a period, a deadline and an on flag per task, and `overdue(now)`, which names the task
whose deadline passed longest ago. Six unit tests and a model test (a plain list of periods and
deadlines, compared after every random watch, check-in, unwatch and tick) cover it. Of two bugs
planted in it, a task counted late on its deadline tick itself and a tie going to the higher task
id, each fails both.

Every 100 ticks the tick handler asks `overdue`. If nobody is late it executes `wdr`; if a task is,
it writes a note, shortens the hardware watchdog's timeout to 16 ms and waits for it with
interrupts off. The first `watch` sets the hardware watchdog to 0.5 s. An image that never calls
`watch` never turns it on, and the compiler drops all of it there: the demo has no watchdog symbols.

**A note that survives the restart.** The usual way for the next boot to learn why it restarted is
the WDRF flag in MCUSR, but on this board it always reads 0. A read-only dump of the bootloader
showed Arduino's stk500v2 bootloader, which clears MCUSR before it starts the application (its fix
for a watchdog reset that would otherwise loop in the bootloader). So the watchdog leaves a note in
RAM, which a reset doesn't clear: a magic number, the task, its deadline, the tick it was noticed on
and a check word. The startup code only fills `.data` and clears `.bss`, and the note sits at
`__heap_start`, the first byte past both (nothing here uses a heap). A static in a `.noinit` section
was the first try, but rustc marked that section as loadable, so the ELF that avrdude flashes would
have carried bytes for an address in RAM. At boot, `main` prints the note if the magic number and
check word match, and clears it:

```
watchdog reset: task 1 missed its check-in (deadline tick 1051, noticed at 1101)
```

The ticks are those of the run before the restart.

**Tickless idle.** With every task waiting, idle stretches the tick period up to 255 ms, and the
check only runs on a tick. So while a task is watched, idle's stretch ends at the watchdog's next
look at the latest (`watchdog::cap`): a missed deadline is noticed within 100 ms, and the hardware
watchdog gets its `wdr` at least every 100 ms, well inside its 0.5 s.

**Testing it.** `--features watchdog` builds a worker that is watched with a 200 ms period and checks
in every 50 ms. After eight check-ins it pauses for 400 ms, unwatched. Once it has received an `h`
on the serial port, it says so and waits for a notification nobody sends. It hangs only on the key,
so a run has exactly one restart. hil's `--mode watchdog` sends the `h` after the pause, and its 9
checks are:

- the pause didn't restart the board;
- the board restarted exactly once, after the worker stopped;
- the note came right after the second banner and named task 1;
- the deadline was one period after the last check-in;
- the stop was noticed within 100 ms of the deadline;
- the worker checked in again after the restart.

On the board the worker stopped at 851 ms, its deadline was 1051, and the watchdog noticed it at
1101, at its first look after the deadline. Built without the cap, the same run noticed it at 1106:
the tick had stretched the full 255 ms from 851. That's within 100 ms here only because the stretch
began at the worker's last check-in; if a stretch began just before a deadline, it would end up to
254 ms after it.

**What it costs.** In the demo, which watches nothing, the hil numbers didn't move: busy 1.22 %,
worst wake 148 µs, key 68 µs, and the prims image's latencies are the same too. In the demo the boot
report adds 80 B of RAM, for its strings (string constants live in RAM on the AVR). The demo's flash went from 21 544 to
21 366 B: with the second print in `main`, the compiler inlined the banner's formatting there
instead of keeping it as a 1 116 B function, which saved more than the note's code adds. The
benchmarks leave the module out.

## Stream buffers

A queue moves one item of a fixed size per call and wakes its reader for each. Bytes often come a
few at a time, from a UART or a sensor, and the reader would rather wake once for a useful block.
A `StreamBuffer<C>` is a ring of up to `C` bytes (255 at most), written and read in slices of any
length, with a **trigger level**: a reader that finds it empty sleeps until that many bytes are in.

- `receive(buf)` takes what is there and returns at once, even below the level. Only an empty
  buffer makes the reader wait, and then it waits for the level.
- `receive_timeout(buf, ms)` gives up after `ms` and takes what has arrived, which may be nothing.
  This is how the last few bytes of a message get out.
- `send(data)` puts in all of it, waiting for room as often as it takes, so data longer than the
  buffer goes through in pieces. `send_timeout` returns how many bytes went in.
- `send_from_isr(data)` can't wait: what doesn't fit is dropped, and it returns how much went in.
- One writer and one reader. With two writers, their pieces could interleave.

The reader's rules are FreeRTOS's. `xStreamBufferSend()` returns how many bytes it wrote, which
can be fewer than asked; `send` here keeps going until all of them are in.

**How it works.** `kernel::StreamBuffer` holds the bytes, the two ends, the length and two waiter
counts, which double as the wait channels, as `Queue`'s do. A send wakes the reader only once the
length has reached the level, and a receive that takes anything wakes the writer. The firmware's
`send` is a loop: put in what fits, block if some is left, try again with the rest.

**Tests.** Seven unit tests. The [model test](#model-based-random-tests) writes to and reads from a
6-byte buffer with a level drawn for each run, with sends of up to 8 bytes and sends from
interrupts. The bytes count up, so a lost, repeated or reordered one shows. Both catch all 11 bugs
[planted](#model-based-random-tests) in it. The first run missed three: a level off by one and a
send with a deadline that woke nobody got past the unit tests, and a receive that waited past its
deadline got past the model. One changed unit test and one new check in the model closed them.

**On the board.** In `prims`, task `e` reads an 8-byte buffer with a level of 4. Three bytes leave
it asleep and the fourth wakes it. Two more reach it when its 5 ms timeout comes. Twenty go through
the eight in order. Four sent by Timer3's compare C interrupt wake it, and it has them 92 µs after
the compare match. An image that wakes the reader at 1 byte fails the first two of these checks.

## Suspend, resume and delete

Sometimes one task has to stop another: pause a producer while its buffer is being read out, or end
a task whose job is done.

- `suspend(id)`: the task doesn't run until `resume`. What it was doing goes on: a sleep's or a
  wait's deadline still passes, and a wake-up still reaches it. A mutex it holds stays held. A task
  may suspend itself. Calls don't count: one `resume` undoes any number of them.
- `resume(id)`: the task runs again, at once if it outranks the caller. A task that was suspended
  in the middle of its work carries on from that instruction.
- `delete(id)`: the task is gone for good. It leaves whatever it was waiting for, and the
  [task watchdog](#a-task-watchdog) stops watching it. A mutex it holds is never released, so
  delete a task only when it holds none. Its slot and stack go to the next task that
  [`create`](#a-stack-pool-new-tasks-in-deleted-tasks-slots) starts.

A suspended task that the watchdog watches stops checking in, and the watchdog restarts the board.
`unwatch` it first (only the task itself can).

**How it works.** No new field. Only the idle task has priority 0 of its own, so a suspended task
is any other at 0: `pick` never chooses it, and waking it outranks nobody, so neither needed a new
check. A deleted task is one whose base priority is 0 as well, which `resume` leaves alone. The
work is in the mutexes:

- A suspended owner stays at 0: a waiter doesn't lend it a priority, and a timeout doesn't give it
  one back.
- `unlock` passes over suspended waiters, so a mutex can be free while a task still waits for it.
  `resume` gives it to that task.
- Suspending a task that waits for a mutex takes back the priority it lent. That can leave the
  caller itself outranked, and then `suspend` has to switch. Writing the model test's version of
  this showed that the first draft didn't.

**Tests.** Fourteen unit tests. The [model test](#model-based-random-tests) suspends, resumes and
deletes tasks at random, more often ones that wait for a mutex.

**On the board.** `--features suspend` is its own image (`src/suspend.rs`), so that the numbers
measured in the other images don't move. Each round a driver task suspends another before notifying
it (it must not run until resumed, and then before `resume` returns: 52 µs), has it suspend
itself, resumes a sleeper before and after its deadline, stops a task that never waits in the
middle of its loop, and suspends a task that waits for the driver's mutex. It also checks that a
task that deleted itself stays gone, and that a `give` isn't lost on a deleted waiter. An image
that doesn't take the lent priority back fails that one check.

The mutexes' checks for a suspended task cost the other images 28 to 86 bytes of flash. The
context switch didn't change.

## A stack pool: new tasks in deleted tasks' slots

In FreeRTOS, `vTaskDelete` gives the task's stack back to the heap, and a later `xTaskCreate` can
use that memory. There is no heap here: every task's 320-byte stack is a fixed part of `STACKS`, set
aside at build time. So those stacks are the pool, and `create(prio, entry)` starts a new task in a
slot that is free, either because its task was deleted or because no task was spawned in it. It
returns the new task's id, or `None` if every slot is taken.

**How it works.** The kernel already marks a free slot: its base priority is 0, which only the idle
task has otherwise. `free_slot` finds the lowest such slot, and `reuse` gives it to the new task.
`delete` already took the old task out of every wait and off the sleeper list, so all `reuse` clears
is notification bits, which other tasks can still send to a deleted task. Then the firmware paints
the stack again and builds the first frame, the same code `spawn` runs at boot. It also resets the
slot's run-time count, so `top` shows the new task's share from zero.

`create` takes 172 µs on the board. About 110 µs of that is painting the stack: `memset` stores two
bytes per 11-cycle pass, 1 760 cycles for 320 bytes. That is too long to keep interrupts off, since
every interrupt would wait for it. So `reuse` leaves the new task suspended: the slot is taken, but
nothing can run on its stack. The painting then runs with interrupts on, and a `resume` at the end
starts the task. If the new task outranks the caller, it runs before `create` returns.

A mutex is the one thing a slot can't be cleared of. Mutexes record their owner as a slot number,
and the kernel has no list of them. If a deleted task held one, the new task in its slot owns it.
This is one more reason to delete only a task that holds no mutex, and the model test never reuses
such a slot.

**Tests.** Five unit tests, and a `create` step in the [model test](#model-based-random-tests): it
fills a deleted task's slot with a task at a random priority, 109 times over the seeds. The first
`reuse` reset nine per-task fields. Taken out one at a time, seven of those resets changed no test's
result, and an eighth failed only a unit test that read the field itself: `delete` or the task's
next wait already sets them, so the eight went. Without the reset of the notification bits, or with
the new task Ready rather than suspended, both a unit test and the model test fail.

**On the board.** The suspend image's driver task now also creates two tasks below its own priority
each round. They must take the slots of the two tasks deleted earlier, with stacks that hold only
their 38-byte first frame, and a third `create` must find no slot. They must run once the driver
sleeps, and each deletes itself. A task created above the driver must run before `create` returns.
All four checks passed in each of 7 rounds, and the first `create` took 172 µs every time.

The kernel's two new calls are only linked into an image that calls `create`. The demo, inversion,
overflow, prims and watchdog images are byte for byte what they were, and the benchmark images are
the same size.

## Clean timing windows in the benchmark

The bench times each operation between two reads of Timer3, counting CPU cycles, and takes off
what the two reads cost on their own. That only measures the operation if nothing else runs
between the reads, and the compiler decides what does. The mutex's figure read 70 cycles in some
runs and 73 in others, so I read the disassembly (`avr-objdump -d`) between each pair of reads:

- The semaphore and the mutex shared one loop. The compiler had moved the semaphore's
  bookkeeping, keeping its lowest count so far, to just after the mutex's first read: about 22
  cycles inside the mutex's window, 3 more on a round that found a new lowest.
- Every loop's 32-bit round counter was incremented and saved to the stack right after the first
  read: 12 cycles in each window, about 20 in notify's.
- The yield round trip's window held 4 one-cycle register copies, saving the loop's values across
  the call.

Now each operation has a small function that reads the counter, does the operation once and reads
it again, and the 1 000 rounds run in the caller. With no loop inside, the compiler has nothing of
its own to put between the reads; the disassembly shows only the operation there.

| bench on the board, cycles | before | **after** |
|---|---|---|
| yield round trip, min / slowest | 609 / 899 | **605 / 895** |
| semaphore take + give | 47 | **35** |
| mutex lock + unlock | 70 or 73 | **48** |
| queue send + receive of a 2-byte item | 90 | **81** |
| a task notifying itself + taking the bit | 100 | **93** |

The round trip, semaphore and mutex drop by exactly what their windows held: 4, 12 and 22 cycles.
Queue and notify drop by less than their loops' 12 and 20. Called once, notify works out the task's
addresses inside the window, which the loop did once, before it (seen in the disassembly); I
haven't traced queue's missing 3 cycles. A task calls them once, too, so these are the figures to
quote. Only the `bench` and `bench-detail` images changed (228 bytes smaller); the kernel's code is
the same. The gates in `hil.py` moved down with the figures, keeping about the same room: semaphore
≤ 50, mutex ≤ 70, queue ≤ 100, notify ≤ 115 cycles.

## What a late start costs a control loop

Why should an RTOS care whether a task starts 50 µs or 8 ms after its tick? A control loop is the
usual answer, and `--features pid` shows it on the board with no parts attached: a PID controller
holds a simulated plant at a setpoint while another task takes the CPU in bursts.

- **The plant** is two lags in series, like a heater element warming the sensor that reads it,
  with time constants of 8 and 32 ms. It lives in `kernel::control` and moves only when the
  controller looks at it: each sample first catches it up to the present, a millisecond at a time,
  with the drive held where it was. That's all a real plant does between samples, so it needs no
  task of its own. The time constants are powers of two so that a millisecond's step is two
  shifts: the AVR has no divide instruction, and does a 32-bit division in a software loop.
- **The controller** runs every 10 ms (`sleep_until` on fixed deadlines). Its setpoint flips
  between 0 and 1 000 units every 250 ms, and a round lasts 4 s, so each round has 16 steps to
  follow. The driver makes it for each round with [`create`](#a-stack-pool-new-tasks-in-deleted-tasks-slots),
  at the priority the round needs, and it deletes itself at the end.
- **The bursts** come from a task at priority 3 that keeps the CPU busy for 1–8 ms after gaps of
  2–12 ms, from a fixed seed, so every round meets the same bursts.

On the board, every pass of the four rounds prints the same lines:

| Round | Controller | Samples that started after their tick | Latest start | Mean error (units) |
|---|---|---|---|---|
| 1 | alone, priority 2 | 0 of 400 | 48 µs after its tick | 43.5 |
| 2 | below the bursts (priority 2 under 3); takes every step to be 10 ms | 161 of 400 | 8 220 µs | 59.4 (+37 %) |
| 3 | the same, but times each step and uses that | 161 of 400 | 8 220 µs | 60.9 (+40 %) |
| 4 | above the bursts, priority 4 | 0 of 400 | 60 µs | 43.5 |

- **Late starts cost 37 % more error**, though the controller still ran once every period.
- **Timing each step didn't win any of it back; it made the error slightly worse.** A late sample
  means the plant spent up to 8 ms longer with the old drive. Using the true step fixes the
  integral's and the derivative's arithmetic, but it can't give the plant those milliseconds back.
- **Priority fixed it entirely.** Above the bursts every sample started in its own tick, and the
  error was round 1's to the digit. That's the idea behind rate-monotonic scheduling: the task
  whose timing matters most, usually the one with the shortest period, gets the highest priority.

The board printed exactly the numbers the PC predicts: the same `kernel::control` code runs in
`cargo test`, which models the bursts and the late starts and asserts 43.5, 59.4 and 60.9 units
and 161 late samples. `hil.py --mode pid` checks those numbers, that round 4 equals round 1, and
that two passes agree, so a scheduler change that made the controller start a tick late
somewhere would change the numbers and fail the run.

One limit: the plant moves in 1 ms steps, so a start that's late but still inside its tick (the 48
and 60 µs above) costs nothing here. A real plant would feel those too; this one can't show it.

## Measuring (M6) and testing (M7)

| Analyser channel (silkscreen) | Mega pin | Signal |
|---|---|---|
| D5 (CH6) | D11 (OC1A) | Timer1 toggles it **in hardware** at every tick |
| D1 (CH2) | D22 | the tick ISR toggles it in software |
| D2–D4 (CH3–CH5) | D23–D25 | running task ID, bits 0–2 (`bench-preempt`: D23–D24 only; D25 is set by the running task itself) |
| D6 (CH7) | D26 | high while the CPU is awake (raised by the tick and UART vectors, lowered by idle before `sleep`) |

D0 (CH1) and the analyser's GND lead stay on the Raspberry Pi for the PREEMPT_RT study, so nothing
moves on the Pi's header. The Mega shares ground with the analyser through the laptop's USB.

```bash
# Firmware images (demo, and the context-switch benchmark)
cargo build --release && cp target/avr-none/release/mega-rtos.elf target/fw/mega-rtos-demo.elf
cargo build --release --features bench && cp target/avr-none/release/mega-rtos.elf target/fw/mega-rtos-bench.elf
cargo build --release --features bench-detail   # bench plus next_task/pick timings (a few cycles slower)
cargo build --release --features bench-preempt && cp target/avr-none/release/mega-rtos.elf target/fw/mega-rtos-preempt.elf
cargo build --release --features inversion && cp target/avr-none/release/mega-rtos.elf target/fw/mega-rtos-inversion.elf
cargo build --release --features overflow && cp target/avr-none/release/mega-rtos.elf target/fw/mega-rtos-overflow.elf
cargo build --release --features prims && cp target/avr-none/release/mega-rtos.elf target/fw/mega-rtos-prims.elf
cargo build --release --features watchdog && cp target/avr-none/release/mega-rtos.elf target/fw/mega-rtos-watchdog.elf
cargo build --release --features suspend && cp target/avr-none/release/mega-rtos.elf target/fw/mega-rtos-suspend.elf
cargo build --release --features pid && cp target/avr-none/release/mega-rtos.elf target/fw/mega-rtos-pid.elf

# Flash the demo and open the serial console at 57600 baud: t = top, h = help
cargo run --release

# Flash, read the serial output, check the numbers, print JSON (exit 0 = pass)
uv run --no-project --with pyserial python tools/hil.py --elf target/fw/mega-rtos-demo.elf --mode demo
uv run --no-project --with pyserial python tools/hil.py --elf target/fw/mega-rtos-bench.elf --mode bench
uv run --no-project --with pyserial python tools/hil.py --elf target/fw/mega-rtos-preempt.elf --mode preempt  # banner only
uv run --no-project --with pyserial python tools/hil.py --elf target/fw/mega-rtos-inversion.elf --mode inversion
uv run --no-project --with pyserial python tools/hil.py --elf target/fw/mega-rtos-overflow.elf --mode overflow  # leaves the board halted
uv run --no-project --with pyserial python tools/hil.py --elf target/fw/mega-rtos-prims.elf --mode prims
uv run --no-project --with pyserial python tools/hil.py --elf target/fw/mega-rtos-watchdog.elf --mode watchdog  # sends h: one restart
uv run --no-project --with pyserial python tools/hil.py --elf target/fw/mega-rtos-suspend.elf --mode suspend
uv run --no-project --with pyserial python tools/hil.py --elf target/fw/mega-rtos-pid.elf --mode pid  # reads for 36 s: two passes

# Logic analyser: 2 s at 4 MHz, then tick jitter, real clock, ISR latency, task timeline,
# awake time, wake-ups/s and the gaps between tick interrupts (tickless idle stretches them)
python tools/la.py capture --out target/la/demo.vcd
python tools/la.py analyze target/la/demo.vcd
# With bench-preempt on the board: tick edge -> ID change -> next task running, per switch.
# 12 MHz works for short captures (0.083 us per sample, about 1.3 CPU cycles).
python tools/la.py capture --out target/la/preempt.vcd --seconds 0.5 --rate 12m
python tools/la.py analyze --preempt target/la/preempt.vcd
# With the inversion build on the board: high's wait for the lock in every round (the timeout
# rounds apart), and what ran meanwhile
python tools/la.py capture --out target/la/inversion.vcd
python tools/la.py analyze --inversion target/la/inversion.vcd

# Offline tests for the tools (also run in CI)
python -m unittest discover -s tools -p "test_*.py"
# The kernel crate's unit tests and model-based random tests, on the PC (also run in CI; see
# "The kernel crate" and "Model-based random tests")
cargo test --manifest-path kernel/Cargo.toml --target x86_64-pc-windows-gnu -Zbuild-std=std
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

Two things broke the Windows runner before its first green run:

- **The wrong bash.** `shell: bash` runs whichever `bash.exe` comes first on the runner's PATH, and
  on Windows that can be WSL's launcher in `%LOCALAPPDATA%\Microsoft\WindowsApps`, which can't open
  the Windows path of the step's script. Put Git Bash first: here the runner's logon task starts a
  small `.cmd` that prepends `C:\Program Files\Git\bin` to PATH and then calls the runner's `run.cmd`.
- **Tools the runner can't see.** Anything installed from a terminal inside an MSIX-packaged desktop
  app lands in that app's private copy of AppData (`AppData\Local\Packages\<app>\LocalCache`). It
  works in that app's terminals and nowhere else. The Arduino CLI's `Arduino15` folder (`avr-gcc`,
  `avrdude`) was installed that way, so the job failed with "linker `avr-gcc` not found" even though
  `avr-gcc` was on its PATH, until the folder was copied to the real `%LOCALAPPDATA%\Arduino15`.
  Install the toolchain from an ordinary terminal.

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
