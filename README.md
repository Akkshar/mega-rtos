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
- [ ] **M2: timebase.** Timer1 in CTC mode at 1 kHz (prescaler 64 → OCR1A = 249), an ISR that
  increments a tick counter and toggles D22. Measure period and jitter on the analyser.
  *Learn:* interrupts, critical sections (a `u32` tick isn't atomic on an 8-bit CPU), ISR latency.
  Reference: avr-hal's `examples/arduino-uno/src/bin/uno-millis.rs`.
- [ ] **M3: context switch (cooperative).** Two tasks, each with its own stack (~256 B), and a
  `yield_now()` that saves r0–r31 + SREG, swaps SP, and restores.
  *Learn:* the AVR calling convention (call-saved r2–r17, r28–r29), naked functions + `naked_asm!`
  (AVR asm needs `#![feature(asm_experimental_arch)]`). **Gotcha:** the ATmega2560 has a 17-bit PC,
  so calls and interrupts push **3** return-address bytes, not 2, and EIND matters for `eicall`/`eijmp`.
- [ ] **M4: preemption.** Switch tasks from the Timer1 ISR: round-robin first, then fixed priorities.
  Write the running task's ID to PORTA (D22–D29) so the analyser shows a scheduler timeline.
- [ ] **M5: primitives.** `sleep(ticks)`, a semaphore/mutex, and an idle task that uses sleep mode.
- [ ] **M6: measure and write up.** Context-switch time (cycles), ISR entry latency, tick jitter,
  cooperative vs preemptive. Put the numbers and analyser screenshots in this README.
- [ ] **M7: hardware-in-the-loop CI.** The Mega lives on the Pi; a self-hosted runner flashes it
  on every push and checks serial output plus analyser timings.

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
