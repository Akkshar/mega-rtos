//! USART0 (pins D0/D1, wired to the USB-serial chip), configured register by register.
//!
//! The baud rate comes from a 12-bit divider, UBRR0. In double-speed mode (U2X0 = 1)
//! the datasheet's formula is
//!
//!     baud = F_CPU / (8 · (UBRR + 1))   ⇔   UBRR = F_CPU / (8 · baud) − 1
//!
//! UBRR has to be an integer, so most baud rates come out slightly off. A UART
//! resynchronises on every start bit, so roughly ±2 % total error between the two
//! ends still works. Double speed halves the divider step, which halves the worst-case
//! rounding error; that's why it's on.
//!
//! In the demo both directions are interrupt-driven. Writes go into a 128-byte ring
//! buffer that the "data register empty" interrupt drains one byte at a time (the
//! USART holds only one byte besides the one it is shifting out, and the ATmega2560 has
//! no DMA). A task that finds it full blocks instead of spinning, and the interrupt
//! notifies it (`sched::notify_from_isr`, bit `NOTIFY_ROOM`) once half of it is free.
//! Only one task can be writing (the callers share the UART through a lock), so the
//! interrupt knows exactly whom to wake. Received bytes go through
//! a 16-slot `sched::Queue`: the receive interrupt sends each one with
//! `Queue::send_from_isr`, which never waits (a byte that finds the queue full is
//! dropped and counted), and `read_byte` is the queue's `receive`. The benchmarks keep
//! the polled version, so no UART interrupt lands in a switch they measure.

use arduino_hal::pac::USART0;
use core::convert::Infallible;
#[cfg(not(feature = "bench"))]
use {crate::sched, avr_device::interrupt, core::arch::asm, core::arch::naked_asm};

pub const F_CPU: u32 = 16_000_000;

pub struct Uart0 {
    usart: USART0,
    ubrr: u16,
}

impl Uart0 {
    /// 8 data bits, no parity, 1 stop bit (8N1), transmitter and receiver enabled.
    pub fn new(usart: USART0, baud: u32) -> Self {
        let ubrr = ubrr_for(baud);

        // Write every control register in full: the bootloader ran USART0 at 115200
        // before jumping to us, so nothing can be assumed to be at its reset value.
        usart.ucsr0a().write(|w| w.u2x0().set_bit());
        usart.ubrr0().write(|w| w.set(ubrr));
        // UCSZ0 = 0b11 → 8-bit characters. The other fields are left at 0, which means
        // asynchronous mode, parity off and 1 stop bit.
        usart.ucsr0c().write(|w| w.ucsz0().chr8());
        usart.ucsr0b().write(|w| {
            let w = w.txen0().set_bit().rxen0().set_bit();
            // The demo receives by interrupt ("receive complete"). The transmit
            // interrupt is switched on only while there is something to send.
            if cfg!(feature = "bench") { w } else { w.rxcie0().set_bit() }
        });

        Uart0 { usart, ubrr }
    }

    /// Busy-waits until the transmit buffer is free, then queues one byte.
    #[cfg(feature = "bench")]
    pub fn write_byte(&mut self, byte: u8) {
        // UDRE0 ("data register empty") is set once the previous byte has moved
        // from UDR0 into the shift register.
        while self.usart.ucsr0a().read().udre0().bit_is_clear() {}
        self.usart.udr0().write(|w| w.set(byte));
    }

    /// Queues one byte for the transmit interrupt, blocking while the buffer is full.
    #[cfg(not(feature = "bench"))]
    pub fn write_byte(&mut self, byte: u8) {
        // Before the scheduler starts (main's banner), interrupts are off: nothing would
        // drain the buffer, and there is no task to block. Then send by polling.
        let interrupts_on = interrupts_enabled();
        interrupt::free(|_| unsafe {
            while TX_HEAD.wrapping_sub(TX_TAIL) as usize == TX_SIZE {
                if interrupts_on {
                    wait_for_room();
                } else {
                    while self.usart.ucsr0a().read().udre0().bit_is_clear() {}
                    self.usart.udr0().write(|w| w.set(TX[TX_TAIL as usize % TX_SIZE]));
                    TX_TAIL = TX_TAIL.wrapping_add(1);
                }
            }
            TX[TX_HEAD as usize % TX_SIZE] = byte;
            TX_HEAD = TX_HEAD.wrapping_add(1);
            // Fires at once if UDR0 is free, and then once per byte until the buffer is empty.
            self.usart.ucsr0b().modify(|_, w| w.udrie0().set_bit());
        });
    }

    /// The baud rate the hardware really runs at, after UBRR's integer rounding.
    pub fn actual_baud(&self) -> u32 {
        F_CPU / (8 * (self.ubrr as u32 + 1))
    }

    pub fn ubrr(&self) -> u16 {
        self.ubrr
    }
}

/// UBRR rounded to the nearest integer: adding half a step (4 · baud) before the
/// division rounds instead of truncating.
const fn ubrr_for(baud: u32) -> u16 {
    ((F_CPU + 4 * baud) / (8 * baud) - 1) as u16
}

// The transmit ring. The indices are free-running u8s: the fill level is head − tail
// (wrapping), and `% SIZE` (a power of two, so just a mask) picks the slot. All of this
// is touched only with interrupts off: by tasks inside `interrupt::free`, and by the
// handlers.
#[cfg(not(feature = "bench"))]
const TX_SIZE: usize = 128;
/// Received bytes the queue holds (tools/hil.py's RX_SLOTS).
#[cfg(not(feature = "bench"))]
const RX_SLOTS: usize = 16;
#[cfg(not(feature = "bench"))]
static mut TX: [u8; TX_SIZE] = [0; TX_SIZE];
#[cfg(not(feature = "bench"))]
static mut TX_HEAD: u8 = 0;
#[cfg(not(feature = "bench"))]
static mut TX_TAIL: u8 = 0;
/// The task blocked on a full buffer, plus 1; 0 if none.
#[cfg(not(feature = "bench"))]
static mut TX_WRITER: u8 = 0;
/// The notification bit `on_udre` sets for a blocked writer once the buffer has room.
/// The top bit, so tasks can use the low ones as they like.
#[cfg(not(feature = "bench"))]
pub const NOTIFY_ROOM: u32 = 1 << 31;
/// Received bytes, from the receive interrupt to `read_byte`.
#[cfg(not(feature = "bench"))]
static RX: sched::Queue<u8, RX_SLOTS> = sched::Queue::new();
/// Bytes the receive interrupt has taken from the USART, and those it dropped because
/// the queue was full (both wrap). Only the handler writes them.
#[cfg(not(feature = "bench"))]
static mut RX_BYTES: u16 = 0;
#[cfg(not(feature = "bench"))]
static mut RX_DROPPED: u16 = 0;
/// When `on_rx` last woke a reader blocked in `read_byte` (see `take_rx_wake`).
#[cfg(not(feature = "bench"))]
static mut RX_WOKE_AT: Option<crate::tick::Stamp> = None;
/// UART interrupts so far (wraps), for the demo's report.
#[cfg(not(feature = "bench"))]
static mut INTERRUPTS: u16 = 0;

/// Blocks the calling task until `on_udre` says the buffer has room (interrupts off).
/// Out of line and cold: inlined, the wait made `write_byte` save 5 more registers on
/// every byte, full buffer or not.
#[cfg(not(feature = "bench"))]
#[cold]
#[inline(never)]
unsafe fn wait_for_room() {
    unsafe { TX_WRITER = sched::current() as u8 + 1 };
    sched::notify_wait(NOTIFY_ROOM); // `on_udre` notifies us
}

#[cfg(not(feature = "bench"))]
fn interrupts_enabled() -> bool {
    let sreg: u8;
    // SAFETY: reads SREG (I/O address 0x3F); the I flag is bit 7.
    unsafe { asm!("in {0}, 0x3f", out(reg) sreg) };
    sreg & 0x80 != 0
}

/// Takes the next received byte, blocking until one arrives.
#[cfg(not(feature = "bench"))]
pub fn read_byte() -> u8 {
    RX.receive() // `on_rx` sends, and wakes us if we wait
}

/// Bytes received so far and bytes dropped because the queue was full (both wrap).
#[cfg(not(feature = "bench"))]
pub fn rx_counts() -> (u16, u16) {
    interrupt::free(|_| unsafe { (RX_BYTES, RX_DROPPED) })
}

/// When the receive interrupt last woke a reader blocked in `read_byte`, once: the next
/// call returns None until it wakes one again. The demo's shell uses it to time its own
/// wake-up, which hil.py checks (the switch goes through INT6, see sched.rs).
#[cfg(not(feature = "bench"))]
pub fn take_rx_wake() -> Option<crate::tick::Stamp> {
    interrupt::free(|_| unsafe { (*(&raw mut RX_WOKE_AT)).take() })
}

/// UART interrupts so far, wrapping at 65 536.
#[cfg(not(feature = "bench"))]
pub fn interrupts() -> u16 {
    interrupt::free(|_| unsafe { INTERRUPTS })
}

/// USART0 "receive complete" (vector 25) and "data register empty" (vector 26). Like
/// the tick vector, each raises the awake pin (D26) with its first instruction and then
/// jumps to the handler, which saves the registers it uses and ends in `reti`.
#[cfg(not(feature = "bench"))]
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn __vector_25() {
    naked_asm!("sbi 0x02, 4", "jmp {h}", h = sym on_rx);
}

#[cfg(not(feature = "bench"))]
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn __vector_26() {
    naked_asm!("sbi 0x02, 4", "jmp {h}", h = sym on_udre);
}

#[cfg(not(feature = "bench"))]
extern "avr-interrupt" fn on_rx() {
    unsafe {
        INTERRUPTS = INTERRUPTS.wrapping_add(1);
        RX_BYTES = RX_BYTES.wrapping_add(1);
        // A reader only waits on an empty queue, so this byte will wake it: stamp the
        // time first, as before the queue (`send_from_isr` may cut a tick stretch).
        if RX.receiver_waiting() {
            RX_WOKE_AT = Some(crate::tick::stamp());
        }
        // Reading UDR0 clears the interrupt. Only after the stamp: a byte read before the
        // call would have to survive it in a callee-saved register, one more push and pop.
        let byte = USART0::steal().udr0().read().bits();
        // A handler can't wait for room: a byte that finds the queue full is dropped.
        if !RX.send_from_isr(byte) {
            RX_DROPPED = RX_DROPPED.wrapping_add(1);
        }
    }
}

#[cfg(not(feature = "bench"))]
extern "avr-interrupt" fn on_udre() {
    unsafe {
        INTERRUPTS = INTERRUPTS.wrapping_add(1);
        let usart = USART0::steal();
        if TX_HEAD != TX_TAIL {
            usart.udr0().write(|w| w.set(TX[TX_TAIL as usize % TX_SIZE]));
            TX_TAIL = TX_TAIL.wrapping_add(1);
        }
        let left = TX_HEAD.wrapping_sub(TX_TAIL) as usize;
        if left == 0 {
            // The interrupt stays pending as long as UDR0 is empty: switch it off.
            usart.ucsr0b().modify(|_, w| w.udrie0().clear_bit());
        }
        // Wake a blocked writer once half the buffer is free, not after every byte.
        if TX_WRITER != 0 && left <= TX_SIZE / 2 {
            let writer = (TX_WRITER - 1) as usize;
            TX_WRITER = 0;
            sched::notify_from_isr(writer, NOTIFY_ROOM);
        }
    }
}

/// Sends by polling, for the one message the firmware prints before it stops for good
/// (`sched`'s stack overflow report). Whatever the transmit interrupt hasn't sent yet
/// goes out first, so the output stays in order.
pub struct Polled(());

impl Polled {
    /// SAFETY: interrupts must be off and stay off: this takes over the transmitter.
    pub unsafe fn take_over() -> Self {
        #[cfg(not(feature = "bench"))]
        unsafe {
            USART0::steal().ucsr0b().modify(|_, w| w.udrie0().clear_bit());
            while TX_HEAD != TX_TAIL {
                send_polled(TX[TX_TAIL as usize % TX_SIZE]);
                TX_TAIL = TX_TAIL.wrapping_add(1);
            }
        }
        Polled(())
    }
}

fn send_polled(byte: u8) {
    // SAFETY: `Polled::take_over` made this the only code using the transmitter.
    let usart = unsafe { USART0::steal() };
    while usart.ucsr0a().read().udre0().bit_is_clear() {}
    usart.udr0().write(|w| w.set(byte));
}

impl ufmt::uWrite for Polled {
    type Error = Infallible;

    fn write_str(&mut self, s: &str) -> Result<(), Infallible> {
        s.bytes().for_each(send_polled);
        Ok(())
    }
}

impl ufmt::uWrite for Uart0 {
    type Error = Infallible;

    fn write_str(&mut self, s: &str) -> Result<(), Infallible> {
        for &b in s.as_bytes() {
            self.write_byte(b);
        }
        Ok(())
    }
}
