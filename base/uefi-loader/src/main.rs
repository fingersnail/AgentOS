#![no_std]
#![no_main]
use core::{
    fmt::{self, Write},
    mem, ptr, slice,
};
use r_efi::efi;
mod elf;
mod files;
#[path = "../../src/handoff.rs"]
mod handoff;
use handoff::{BootHandoff, Buffer};

type Result<T> = core::result::Result<T, efi::Status>;
fn status(result: efi::Status) -> Result<()> {
    if result.is_error() {
        Err(result)
    } else {
        Ok(())
    }
}

struct Console(*mut r_efi::protocols::simple_text_output::Protocol);
impl fmt::Write for Console {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if self.0.is_null() {
            return Err(fmt::Error);
        }
        for b in text.bytes() {
            let mut ch = [u16::from(b), 0];
            if (unsafe { ((*self.0).output_string)(self.0, ch.as_mut_ptr()) }).is_error() {
                return Err(fmt::Error);
            }
        }
        Ok(())
    }
}

struct Memory<'a> {
    bs: &'a efi::BootServices,
    console: Console,
    pages: [(u64, usize); handoff::MAX_FILES + 80],
    used: usize,
}
impl Drop for Memory<'_> {
    fn drop(&mut self) {
        for &(addr, n) in self.pages[..self.used].iter().rev() {
            (self.bs.free_pages)(addr, n);
        }
    }
}
impl Memory<'_> {
    fn allocate(&mut self, how: u32, address: u64, bytes: usize, kind: u32) -> Result<u64> {
        if self.used == self.pages.len() {
            return Err(efi::Status::OUT_OF_RESOURCES);
        }
        let n = bytes.div_ceil(4096).max(1);
        let mut addr = address;
        let rc = (self.bs.allocate_pages)(how, kind, n, &mut addr);
        if rc.is_error() {
            let _ = write!(
                self.console,
                "wAgent: AllocatePages type={how} address={address:#x} pages={n} status={:#x}\r\n",
                rc.as_usize()
            );
            if how == efi::ALLOCATE_ADDRESS {
                let mut map = [0u64; 2048];
                let (mut len, mut key, mut stride, mut version) = (mem::size_of_val(&map), 0, 0, 0);
                if !(self.bs.get_memory_map)(
                    &mut len,
                    map.as_mut_ptr().cast(),
                    &mut key,
                    &mut stride,
                    &mut version,
                )
                .is_error()
                    && stride >= 40
                {
                    for offset in (0..len).step_by(stride) {
                        let d = unsafe {
                            ptr::read_unaligned(
                                map.as_ptr()
                                    .cast::<u8>()
                                    .add(offset)
                                    .cast::<efi::MemoryDescriptor>(),
                            )
                        };
                        if d.physical_start < address + 4096 * n as u64
                            && d.physical_start + d.number_of_pages * 4096 > address
                            && d.r#type != efi::CONVENTIONAL_MEMORY
                        {
                            let _ = write!(
                                self.console,
                                "  EFI type={} base={:#x} pages={}\r\n",
                                d.r#type, d.physical_start, d.number_of_pages
                            );
                        }
                    }
                }
            }
            return Err(rc);
        }
        self.pages[self.used] = (addr, n);
        self.used += 1;
        unsafe { ptr::write_bytes(addr as *mut u8, 0, n * 4096) };
        Ok(addr)
    }
    fn low(&mut self, bytes: usize) -> Result<u64> {
        self.allocate(
            efi::ALLOCATE_MAX_ADDRESS,
            (1 << 30) - 1,
            bytes,
            efi::LOADER_DATA,
        )
    }
    fn kernel(&mut self, bytes: usize) -> Result<&mut [u8]> {
        let address = self.allocate(
            efi::ALLOCATE_MAX_ADDRESS,
            (1 << 30) - 1,
            bytes,
            efi::LOADER_CODE,
        )?;
        Ok(unsafe { slice::from_raw_parts_mut(address as *mut u8, bytes) })
    }
    fn read(&mut self, file: &files::File, bytes: usize) -> Result<Buffer> {
        if bytes == 0 {
            return Ok(Buffer::default());
        }
        let addr = self.low(bytes)?;
        file.read_at(0, unsafe {
            slice::from_raw_parts_mut(addr as *mut u8, bytes)
        })?;
        Ok(Buffer {
            address: addr,
            length: bytes,
        })
    }
}

fn boot(image: efi::Handle, st: &efi::SystemTable) -> Result<()> {
    let bs = unsafe { &*st.boot_services };
    let mut memory = Memory {
        bs,
        console: Console(st.con_out),
        pages: [(0, 0); handoff::MAX_FILES + 80],
        used: 0,
    };
    let address = memory.low(mem::size_of::<BootHandoff>())?;
    // allocate() zeroed the structure, all fields are integers.
    let h = unsafe { &mut *(address as *mut BootHandoff) };
    h.magic = handoff::MAGIC;
    let entry = {
        let root = files::File::root(bs, image)?;
        let volume = root.open(br"\EFI\agent-os")?;
        let entry = elf::load(&volume.open(b"kernel.elf")?, &mut memory)?;
        match volume.open(b"boot.cfg") {
            Ok(file) => {
                let n = file.size()?;
                if n > 65536 {
                    return Err(efi::Status::BAD_BUFFER_SIZE);
                }
                h.config = memory.read(&file, n)?;
            }
            Err(efi::Status::NOT_FOUND) => {}
            Err(e) => return Err(e),
        }
        match volume.open(b"files") {
            Ok(dir) => {
                let mut total = 0usize;
                dir.visit(|name, size| {
                    total = total
                        .checked_add(size)
                        .ok_or(efi::Status::BAD_BUFFER_SIZE)?;
                    if total > 32 << 20 || h.file_count == h.files.len() {
                        return Err(efi::Status::BAD_BUFFER_SIZE);
                    }
                    let slot = &mut h.files[h.file_count];
                    slot.name[..name.len()].copy_from_slice(name);
                    slot.body = memory.read(&dir.open(name)?, size)?;
                    h.file_count += 1;
                    Ok(())
                })?;
            }
            Err(efi::Status::NOT_FOUND) => {}
            Err(e) => return Err(e),
        }
        entry
    };
    if st.number_of_table_entries != 0 {
        let tables =
            unsafe { slice::from_raw_parts(st.configuration_table, st.number_of_table_entries) };
        for guid in [efi::ACPI_20_TABLE_GUID, efi::ACPI_10_TABLE_GUID] {
            if let Some(t) = tables.iter().find(|t| t.vendor_guid == guid) {
                h.rsdp = t.vendor_table as u64;
                break;
            }
        }
    }
    h.trampoline = memory.allocate(efi::ALLOCATE_MAX_ADDRESS, 0xf_ffff, 4096, efi::LOADER_CODE)?;
    let mut capacity = 16384;
    let mut map = memory.low(capacity)?;
    let mut attempted_exit = false;
    loop {
        let (mut n, mut key, mut stride, mut version) = (capacity, 0, 0, 0);
        let rc = (bs.get_memory_map)(&mut n, map as *mut _, &mut key, &mut stride, &mut version);
        if rc == efi::Status::BUFFER_TOO_SMALL {
            capacity = n.checked_add(4096).ok_or(efi::Status::OUT_OF_RESOURCES)?;
            map = memory.low(capacity)?;
            continue;
        }
        status(rc)?;
        if stride < mem::size_of::<efi::MemoryDescriptor>() || n % stride != 0 || version != 1 {
            return Err(efi::Status::UNSUPPORTED);
        }
        h.memory_map = Buffer {
            address: map,
            length: n,
        };
        h.descriptor_size = stride;
        let rc = (bs.exit_boot_services)(image, key);
        if rc == efi::Status::INVALID_PARAMETER && !attempted_exit {
            attempted_exit = true;
            continue;
        }
        status(rc)?;
        // No firmware calls (including destructors) may follow success.
        mem::forget(memory);
        let jump: extern "sysv64" fn(*const BootHandoff) -> ! =
            unsafe { mem::transmute(entry as usize) };
        jump(h);
    }
}

#[unsafe(no_mangle)]
pub extern "efiapi" fn efi_main(image: efi::Handle, system: *mut efi::SystemTable) -> efi::Status {
    boot(image, unsafe { &*system })
        .err()
        .unwrap_or(efi::Status::SUCCESS)
}
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {
        core::hint::spin_loop()
    }
}
