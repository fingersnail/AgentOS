//! QEMU PC selector/data ports, used exclusively by the boot CPU during startup.
use crate::{
    boot_config::Settings,
    boot_files::{Directory, Item},
    frames::PAGE,
    memory::Pages,
};
use alloc::{collections::BTreeMap, string::String, vec, vec::Vec};
use core::{arch::asm, ops::Range};
use iface_platform::BootFiles;

use core::sync::atomic::{AtomicBool, Ordering};
static PRESENT: AtomicBool = AtomicBool::new(false);

pub(crate) fn present() -> bool {
    PRESENT.load(Ordering::Acquire)
}

pub(crate) fn probe() {
    select(0);
    let mut signature = [0; 4];
    read(&mut signature);
    PRESENT.store(&signature == b"QEMU", Ordering::Release);
}

fn select(key: u16) {
    unsafe {
        asm!("out dx, ax", in("dx") 0x510u16, in("ax") key, options(nostack));
    }
}
fn read(bytes: &mut [u8]) {
    // Each byte read advances the device cursor. REP batches the port reads
    // into the exclusively borrowed slice; the destination is in kernel RAM.
    unsafe {
        asm!(
            "cld", "rep insb",
            in("dx") 0x511u16,
            inout("rdi") bytes.as_mut_ptr() => _,
            inout("rcx") bytes.len() => _,
            options(nostack),
        );
    }
}

// The PC DMA address register takes the high word first; writing its low
// word starts the transfer. All descriptor fields use big-endian byte order.
#[repr(C, align(16))]
struct DmaRead {
    control: u32,
    length: u32,
    destination: u64,
}

fn dma_available() -> bool {
    select(1); // FW_CFG_ID, little-endian feature bitmap
    let mut id = [0; 4];
    read(&mut id);
    u32::from_le_bytes(id) & 2 != 0
}

fn read_file(item: Item, bytes: &mut [u8], dma: bool) {
    assert_eq!(bytes.len(), item.size);
    if bytes.is_empty() {
        return;
    }
    if !dma {
        select(item.selector);
        read(bytes);
        return;
    }
    let mut request = DmaRead {
        control: ((u32::from(item.selector) << 16) | 0x08 | 0x02).to_be(),
        length: u32::try_from(bytes.len())
            .expect("fw_cfg file too large")
            .to_be(),
        destination: (bytes.as_mut_ptr().addr() as u64).to_be(),
    };
    let address = (&raw mut request).addr() as u64;
    // The boot stack and the destination Pages are identity mapped. The boot
    // CPU owns both until the device clears the control field or reports an
    // error. The port writes are also compiler memory barriers.
    unsafe {
        asm!("out dx, eax", in("dx") 0x514u16, in("eax") ((address >> 32) as u32).to_be(), options(nostack));
        asm!("out dx, eax", in("dx") 0x518u16, in("eax") (address as u32).to_be(), options(nostack));
        loop {
            let status = u32::from_be(core::ptr::read_volatile(&raw const request.control));
            assert_eq!(status & 1, 0, "fw_cfg DMA read failed");
            if status == 0 {
                break;
            }
            core::hint::spin_loop();
        }
    }
}

pub fn cpus() -> u32 {
    if !PRESENT.load(Ordering::Acquire) {
        return 1;
    }
    select(5);
    let mut n = [0; 2];
    read(&mut n);
    u16::from_le_bytes(n).into()
}

fn settings(config: Option<Item>) -> Option<Settings> {
    let input = if let Some(item) = config {
        let mut bytes = vec![0; item.size];
        select(item.selector);
        read(&mut bytes);
        String::from_utf8(bytes).ok()?
    } else {
        String::new()
    };
    Settings::parse(input)
}

pub(crate) struct Files {
    storage: Option<Pages>,
    ranges: BTreeMap<String, Range<usize>>,
}
impl BootFiles for Files {
    fn names(&self) -> Vec<&str> {
        self.ranges.keys().map(String::as_str).collect()
    }
    fn get(&self, name: &str) -> Option<&[u8]> {
        let range = self.ranges.get(name)?;
        let bytes = self.storage.as_ref().map_or(&[][..], Pages::as_slice);
        Some(&bytes[range.clone()])
    }
}

pub(crate) fn inputs() -> (Settings, Files) {
    let dir = if PRESENT.load(Ordering::Acquire) {
        select(0x19); // Read every directory row before changing selector.
        Directory::read(read).expect("invalid fw_cfg directory")
    } else {
        Directory::default()
    };
    let config = settings(dir.config).expect("invalid boot configuration");
    // File bodies can exceed the entire 8 MiB heap. Pack them in owned frames
    // and expose immutable borrows after initialization, with no further port I/O.
    let mut storage = (dir.total != 0)
        .then(|| Pages::allocate(dir.total.div_ceil(PAGE)).expect("out of boot file frames"));
    let bytes = storage.as_mut().map_or(&mut [][..], Pages::as_mut_slice);
    let mut ranges = BTreeMap::new();
    let mut offset = 0;
    let dma = !dir.files.is_empty() && dma_available();
    for (name, item) in dir.files {
        let range = offset..offset + item.size;
        read_file(item, &mut bytes[range.clone()], dma);
        offset = range.end;
        ranges.insert(name, range);
    }
    (config, Files { storage, ranges })
}
