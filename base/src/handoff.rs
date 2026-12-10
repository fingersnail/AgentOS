//! Versioned data passed from BOOTX64.EFI while firmware memory is identity mapped.
//! Physical buffers belong to LoaderData pages and survive ExitBootServices.
pub const MAGIC: u64 = u64::from_le_bytes(*b"wAgent01");
pub const MAX_FILES: usize = 128;
pub const NAME_BYTES: usize = 56;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Buffer {
    pub address: u64,
    pub length: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct File {
    pub name: [u8; NAME_BYTES],
    pub body: Buffer,
}

#[repr(C)]
pub struct BootHandoff {
    pub magic: u64,
    pub memory_map: Buffer,
    pub descriptor_size: usize,
    pub rsdp: u64,
    pub trampoline: u64,
    pub config: Buffer,
    pub file_count: usize,
    pub files: [File; MAX_FILES],
}

#[cfg(target_os = "none")]
impl Buffer {
    // Caller guarantees the loader-owned physical range is still mapped and
    // reserved. Empty files have no allocation and may carry a zero address.
    pub(crate) unsafe fn bytes(&self) -> &'static [u8] {
        if self.length == 0 {
            return &[];
        }
        assert!(
            self.address != 0
                && self
                    .address
                    .checked_add(self.length as u64)
                    .is_some_and(|end| end <= 1 << 30)
        );
        unsafe { core::slice::from_raw_parts(self.address as *const u8, self.length) }
    }
}
#[cfg(target_os = "none")]
impl BootHandoff {
    pub(crate) fn settings(&self) -> crate::boot_config::Settings {
        let text = core::str::from_utf8(unsafe { self.config.bytes() })
            .expect("EFI configuration encoding");
        crate::boot_config::Settings::parse(text.into()).expect("EFI configuration syntax")
    }
}
#[cfg(target_os = "none")]
impl iface_platform::BootFiles for &'static BootHandoff {
    fn names(&self) -> alloc::vec::Vec<&str> {
        self.files[..self.file_count]
            .iter()
            .map(|f| f.name())
            .collect()
    }
    fn get(&self, name: &str) -> Option<&[u8]> {
        self.files[..self.file_count]
            .iter()
            .find(|f| f.name() == name)
            .map(|f| unsafe { f.body.bytes() })
    }
}
#[cfg(target_os = "none")]
impl File {
    fn name(&self) -> &str {
        let n = self
            .name
            .iter()
            .position(|&c| c == 0)
            .expect("EFI file name");
        core::str::from_utf8(&self.name[..n]).expect("EFI file encoding")
    }
}
