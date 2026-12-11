//! Privileged x86 operations. Device components receive a specific capability.
use crate::apic::DeferredPoll;
use crate::sync::{InstallSlot, IrqGuard, IrqSpinLock, ThreadLock, irq_lock};
use alloc::{boxed::Box, collections::VecDeque, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use core::{
    arch::asm,
    fmt::{self, Write},
};
use iface_platform::{Carriers, Locked};
use iface_serial::{ReadyWake, SerialDevice, SerialError};

pub(crate) unsafe fn out8(port: u16, value: u8) {
    unsafe {
        asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack));
    }
}

pub(crate) unsafe fn in8(port: u16) -> u8 {
    unsafe {
        let value: u8;
        asm!("in al, dx", in("dx") port, out("al") value, options(nomem, nostack));
        value
    }
}

const COM1: u16 = 0x3f8;
static CONSOLE_PRESENT: AtomicBool = AtomicBool::new(false);
static DEBUG_EXIT: AtomicBool = AtomicBool::new(false);
const UART_POLLS: usize = 65_536;
const FIFO: usize = 16;
const TX_BATCH_BYTES: usize = 1024;
const HIGH_WATER: usize = 64 * 1024;
const TX_VECTOR: u8 = 0x54;
static BUFFERED: AtomicBool = AtomicBool::new(false);
const FIFO_FREE: u8 = 0;
const FIFO_OWNED: u8 = 1;
const FIFO_WAITER: u8 = 2;
// Set on shutdown. An in-flight owner clears its own bits after its port write.
const FIFO_CLOSING: u8 = 4;
static DRAINING: AtomicU8 = AtomicU8::new(FIFO_FREE);
// Only the FIFO owner advances this after its port write. Queue length also
// reflects concurrent producers and cannot tell a waiting writer about progress.
static TX_SENT: AtomicU64 = AtomicU64::new(0);
static TX_POLL: InstallSlot<DeferredPoll> = InstallSlot::new();
static TX: ThreadLock<VecDeque<u8>> = ThreadLock::new(VecDeque::new());
struct Uart {
    interrupts: u8,
    waiters: Vec<ReadyWake>,
    ready: usize,
}
impl Uart {
    fn interrupt(&mut self, bit: u8, enable: bool) {
        let next = if enable {
            self.interrupts | bit
        } else {
            self.interrupts & !bit
        };
        if next != self.interrupts {
            self.interrupts = next;
            unsafe {
                out8(COM1 + 1, next);
            }
        }
    }

    fn latch_input(&mut self) -> bool {
        self.interrupt(1, false);
        let changed = self.ready < self.waiters.len();
        self.ready = self.waiters.len();
        changed
    }
}
static UART: IrqSpinLock<Uart> = irq_lock!(
    Uart {
        interrupts: 0,
        waiters: Vec::new(),
        ready: 0,
    },
    uart_irq
);
static INPUT: crate::carriers::Event = crate::carriers::Event::new();
static INPUT_WORKER: AtomicU8 = AtomicU8::new(0);

// One carrier handles arbitrary callbacks in thread context. The UART interrupt
// only latches the prefix already registered and signals the worker.
fn ensure_input_worker() -> bool {
    match INPUT_WORKER.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => {
            let started = crate::apic::LocalCpu
                .dispatch_service(crate::smp::current(), Box::new(input_worker))
                .is_ok();
            INPUT_WORKER.store(if started { 2 } else { 0 }, Ordering::Release);
            started
        }
        Err(state) => state == 2,
    }
}

fn input_worker() {
    loop {
        let seen = INPUT.generation();
        let wakes = UART.with(|u| {
            let count = core::mem::take(&mut u.ready);
            if count == 0 {
                return Vec::new();
            }
            if count == u.waiters.len() {
                return core::mem::take(&mut u.waiters);
            }
            u.waiters.drain(..count).collect()
        });
        if wakes.is_empty() {
            INPUT.wait(seen);
        }
        for wake in wakes {
            wake();
        }
    }
}

pub(crate) fn init_console() {
    unsafe {
        out8(0x21, 0xff);
        out8(0xa1, 0xff);
        if in8(COM1 + 5) == 0xff {
            return;
        }
        let scratch = in8(COM1 + 7);
        out8(COM1 + 7, 0x55);
        let first = in8(COM1 + 7);
        out8(COM1 + 7, 0xaa);
        let second = in8(COM1 + 7);
        out8(COM1 + 7, scratch);
        if (first, second) != (0x55, 0xaa) {
            return;
        }
        out8(COM1 + 1, 0);
        out8(COM1 + 3, 0x80);
        out8(COM1, 1); // 115200 baud
        out8(COM1 + 1, 0);
        out8(COM1 + 3, 3);
        out8(COM1 + 2, 0xc7);
        out8(COM1 + 4, 0x0b);
        CONSOLE_PRESENT.store(true, Ordering::Release);
    }
}

fn wait_line_status(mask: u8) -> bool {
    for _ in 0..UART_POLLS {
        let status = unsafe { in8(COM1 + 5) };
        if status == 0xff {
            break;
        }
        if status & mask != 0 {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

fn put(byte: u8) -> bool {
    if CONSOLE_PRESENT.load(Ordering::Acquire) && wait_line_status(0x20) {
        unsafe { out8(COM1, byte) };
        return true;
    }
    false
}

pub(crate) fn enable_buffered_console() {
    if !CONSOLE_PRESENT.load(Ordering::Acquire) {
        return;
    }
    TX.with(|q| q.reserve(HIGH_WATER));
    let poll = DeferredPoll::register(poll_output).expect("COM1 transmit service");
    assert!(TX_POLL.install(poll));
    crate::apic::install_handler(TX_VECTOR, crate::apic::Handler::Uart).expect("COM1 vector");
    crate::ioapic::route(4, TX_VECTOR, false);
    BUFFERED.store(true, Ordering::Release);
}

pub(crate) fn uart_irq(_: iface_platform::Interrupt) {
    loop {
        match unsafe { in8(COM1 + 2) } & 0x0f {
            4 | 12 => {
                if UART.with(Uart::latch_input) {
                    INPUT.signal();
                }
            }
            2 => {
                // THRE is a one-shot wake for a busy hardware FIFO.
                UART.with(|u| u.interrupt(2, false));
                schedule_output();
                break;
            }
            _ => break,
        }
    }
}

fn schedule_output() {
    TX_POLL.get_ref().unwrap().schedule();
}

pub(crate) fn schedule_wait_notice() {
    if let Some(poll) = TX_POLL.get_ref() {
        poll.schedule();
    }
}

fn report_wait_notices() {
    crate::sync::take_wait_notices(|error| {
        debug_assert!(interrupts_enabled());
        print(format_args!(
            "blocking wait in NoSwitch at {}, held_locks={}\n",
            error.location, error.held_locks
        ));
    });
}

enum TxProgress {
    Remaining(usize),
    HardwareBusy,
    Contended,
    Unavailable,
}

// A continuously writable UART gets one bounded batch per deferred poll.
// A producer racing the last dequeue schedules the next empty-to-nonempty edge.
fn poll_output() {
    // The reserved worker enters with interrupts enabled. Formatting may
    // allocate, which is unsafe at the point where a violation is captured.
    report_wait_notices();
    for _ in 0..TX_BATCH_BYTES / FIFO {
        match pump_fifo() {
            TxProgress::Remaining(0) | TxProgress::Unavailable => return,
            TxProgress::Remaining(_) => {}
            TxProgress::Contended => {
                // The owner posts the next poll on release. If release already
                // won this race, publish the work ourselves.
                if DRAINING.compare_exchange(
                    FIFO_OWNED,
                    FIFO_WAITER,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) == Err(FIFO_FREE)
                {
                    schedule_output();
                }
                return;
            }
            TxProgress::HardwareBusy => {
                if TX.with(|q| !q.is_empty()) {
                    UART.with(|u| u.interrupt(2, true));
                }
                return;
            }
        }
    }
    schedule_output();
}

// Hold ownership from dequeue through the port write to preserve byte order
// with synchronous flushes. Interrupts stay masked for this one FIFO.
fn pump_fifo() -> TxProgress {
    let _irq = IrqGuard::new();
    if DRAINING
        .compare_exchange(FIFO_FREE, FIFO_OWNED, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        return TxProgress::Contended;
    }
    let status = unsafe { in8(COM1 + 5) };
    let progress = if status == 0xff {
        TxProgress::Unavailable
    } else if status & 0x20 != 0 {
        let mut bytes = [0u8; FIFO];
        let (n, remaining) = TX.with(|q| {
            let n = q.len().min(FIFO);
            for b in &mut bytes[..n] {
                *b = q.pop_front().unwrap();
            }
            (n, q.len())
        });
        if n != 0 {
            write_fifo(&bytes[..n]);
            let sent = TX_SENT.load(Ordering::Relaxed);
            TX_SENT.store(sent.wrapping_add(n as u64), Ordering::Relaxed);
        }
        TxProgress::Remaining(remaining)
    } else {
        TxProgress::HardwareBusy
    };
    if DRAINING.fetch_and(FIFO_CLOSING, Ordering::AcqRel) == FIFO_WAITER {
        schedule_output();
    }
    progress
}

// The caller owns the transmit FIFO and has observed THRE since its last write.
fn write_fifo(bytes: &[u8]) {
    debug_assert!(bytes.len() <= FIFO);
    unsafe {
        asm!("rep outsb", in("dx") COM1, inout("rsi") bytes.as_ptr() => _,
            inout("rcx") bytes.len() => _, options(nostack, readonly));
    }
}

fn enqueue(fill: impl FnOnce(&mut VecDeque<u8>)) -> bool {
    if TX.with(|q| q.len() >= HIGH_WATER)
        && !crate::carriers::on_interrupt_worker()
        && !drain_to(HIGH_WATER / 2)
    {
        return false;
    }
    // Apply backpressure before admission. Once accepted, the queue owns the
    // entire write, including bytes a concurrent FIFO owner may already have sent.
    let start_output = TX.with(|q| {
        let idle = q.is_empty();
        fill(q);
        idle && !q.is_empty()
    });
    if start_output {
        schedule_output();
    }
    true
}

fn drain_to(limit: usize) -> bool {
    let stall_ticks = crate::apic::timer_rates_hz().0;
    let mut last_sent = TX_SENT.load(Ordering::Relaxed);
    let mut since = crate::apic::tsc();
    loop {
        match pump_fifo() {
            TxProgress::Remaining(n) if n <= limit => return true,
            TxProgress::Unavailable => return false,
            _ => {}
        }
        let now = crate::apic::tsc();
        let sent = TX_SENT.load(Ordering::Relaxed);
        if sent != last_sent {
            since = now;
            last_sent = sent;
        } else if now.saturating_sub(since) >= stall_ticks {
            return false;
        }
        core::hint::spin_loop();
    }
}

/// Wait until buffered writes have reached the UART data register.
pub fn flush_console() {
    if CONSOLE_PRESENT.load(Ordering::Acquire) && (!BUFFERED.load(Ordering::Acquire) || drain_to(0))
    {
        wait_line_status(0x40);
    }
}

pub struct Serial;
impl SerialDevice for Serial {
    fn write(&self, bytes: &[u8]) -> Result<(), SerialError> {
        let written = if BUFFERED.load(Ordering::Acquire) {
            enqueue(|q| q.extend(bytes))
        } else {
            bytes.iter().copied().all(put)
        };
        written.then_some(()).ok_or(SerialError::Io)
    }
    fn try_read(&self) -> Result<Option<u8>, SerialError> {
        if !CONSOLE_PRESENT.load(Ordering::Acquire) {
            return Err(SerialError::Io);
        }
        let (byte, wake) = UART.with(|u| unsafe {
            if in8(COM1 + 5) & 1 == 0 {
                return (None, false);
            }
            (Some(in8(COM1)), u.latch_input())
        });
        if wake {
            INPUT.signal();
        }
        Ok(byte)
    }

    fn notify_readable(&self, wake: ReadyWake) -> bool {
        if !BUFFERED.load(Ordering::Acquire) || !ensure_input_worker() {
            return false;
        }
        let immediate = UART.with(|u| {
            if unsafe { in8(COM1 + 5) } & 1 != 0 {
                return Some(wake);
            }
            u.waiters.push(wake);
            u.interrupt(1, true);
            None
        });
        if let Some(wake) = immediate {
            wake();
        }
        true
    }
}

struct Writer;
impl Write for Writer {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            if !put(b) {
                return Err(fmt::Error);
            }
        }
        Ok(())
    }
}

fn interrupts_enabled() -> bool {
    let flags: usize;
    unsafe {
        asm!("pushfq", "pop {}", out(reg) flags, options(preserves_flags));
    }
    flags & (1 << 9) != 0
}

/// An infallible park has violated its contract. The checked path has already
/// recorded the site. It also restored the caller's interrupt state. Do not
/// enter the general panic handler (it disables IRQs before writing COM1).
pub(crate) fn abort_wait(error: crate::sync::WaitWhileLocked) -> ! {
    if interrupts_enabled() {
        // The carrier can still hold allocator or device locks. Bound the
        // entire last-chance report even if the host stops draining the UART.
        struct TerminalWriter(u64);
        impl Write for TerminalWriter {
            fn write_str(&mut self, message: &str) -> fmt::Result {
                for byte in message.bytes() {
                    while unsafe { in8(COM1 + 5) } & 0x20 == 0 {
                        if crate::apic::tsc() >= self.0 {
                            return Err(fmt::Error);
                        }
                        core::hint::spin_loop();
                    }
                    unsafe {
                        out8(COM1, byte);
                    }
                }
                Ok(())
            }
        }
        let deadline = crate::apic::tsc().saturating_add(crate::apic::timer_rates_hz().0 / 4);
        // Finish any FIFO already in progress. Keep the port through exit so
        // a deferred writer on another CPU cannot interleave the assertion.
        while DRAINING
            .compare_exchange(FIFO_FREE, FIFO_OWNED, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            if crate::apic::tsc() >= deadline {
                exit_status(false);
            }
            core::hint::spin_loop();
        }
        let mut writer = TerminalWriter(deadline);
        let _ = writeln!(
            writer,
            "panic: blocking wait in NoSwitch at {}, held_locks={}",
            error.location, error.held_locks
        );
    }
    // An outer IRQ guard may protect a lock also used by an interrupt handler.
    // In that case do not enable IRQs or wait for a worker to report the fault.
    exit_status(false)
}

pub fn print(args: fmt::Arguments<'_>) {
    if BUFFERED.load(Ordering::Acquire) {
        if let Some(s) = args.as_str() {
            enqueue(|q| q.extend(s.bytes()));
        } else {
            let line = alloc::fmt::format(args);
            enqueue(|q| q.extend(line.bytes()));
        }
    } else {
        let _ = Writer.write_fmt(args);
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    // An exception can interrupt the console lock holder. Panic output must
    // still reach the host, and the machine is shutting down.
    unsafe {
        asm!("cli", options(nostack));
    }
    let _ = writeln!(Writer, "panic: {info}");
    exit(false)
}

#[cfg(feature = "diagnostics")]
pub(crate) fn debug_words(port: u16, words: &[[u64; 4]]) {
    // OUTS reads initialized little-endian words from the live slice one byte
    // at a time. QEMU consumes them synchronously on the selected debug port.
    unsafe {
        asm!("rep outsb", in("dx") port, inout("rsi") words.as_ptr() => _,
             inout("rcx") core::mem::size_of_val(words) => _, options(nostack, readonly));
    }
}

pub fn exit(success: bool) -> ! {
    #[cfg(feature = "workload-trace")]
    if success {
        crate::heap_traffic::finish();
        crate::mem_calls::finish();
        crate::wake_trace::finish();
    }
    #[cfg(feature = "diagnostics")]
    crate::block_trace::export();
    if interrupts_enabled() {
        if success {
            report_wait_notices();
        }
        let _ = crate::sync::write_wait_diagnostics(&mut Writer);
    }
    if BUFFERED.load(Ordering::Acquire) {
        exit_with_console(success);
    }
    exit_status(success)
}

fn exit_with_console(success: bool) -> ! {
    // Stop new FIFO owners, then join the batch already dequeued by another CPU.
    // A fault can leave either the FIFO or the queue locked. Allow a second for
    // that handoff, independent of the number of polling iterations on this CPU.
    DRAINING.fetch_or(FIFO_CLOSING, Ordering::AcqRel);
    let deadline = crate::apic::tsc().saturating_add(crate::apic::timer_rates_hz().0);
    loop {
        if DRAINING.load(Ordering::Acquire) == FIFO_CLOSING {
            // Keep the queue locked through exit so every accepted write is
            // either in this snapshot or already in the UART.
            let _ = TX.try_with(|queue| {
                let (head, tail) = queue.as_slices();
                for bytes in head.chunks(FIFO).chain(tail.chunks(FIFO)) {
                    if !wait_line_status(0x20) {
                        exit_status(false);
                    }
                    write_fifo(bytes);
                }
                let sent = wait_line_status(0x40); // TEMT includes the shift register.
                exit_status(success && sent)
            });
        }
        if crate::apic::tsc() >= deadline {
            exit_status(false);
        }
        core::hint::spin_loop();
    }
}

pub(crate) fn enable_debug_exit() {
    DEBUG_EXIT.store(true, Ordering::Release);
}

pub use crate::acpi::reboot;

fn exit_status(success: bool) -> ! {
    unsafe {
        asm!("cli", options(nostack));
        if DEBUG_EXIT.load(Ordering::Acquire) {
            asm!("out dx, eax", in("dx") 0xf4u16,
             in("eax") if success { 0x10u32 } else { 0x11u32 }, options(nostack));
        }
        crate::acpi::shutdown();
        loop {
            asm!("hlt", options(nomem, nostack));
        }
    }
}
