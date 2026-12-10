use crate::{Result, status};
use core::{ffi::c_void, mem, ptr};
use r_efi::{
    efi,
    protocols::{file, loaded_image, simple_file_system},
};

pub struct File(*mut file::Protocol);

impl Drop for File {
    fn drop(&mut self) {
        unsafe {
            ((*self.0).close)(self.0);
        }
    }
}

impl File {
    pub fn root(bs: &efi::BootServices, image: efi::Handle) -> Result<Self> {
        fn protocol<T>(
            bs: &efi::BootServices,
            handle: efi::Handle,
            mut guid: efi::Guid,
        ) -> Result<*mut T> {
            let mut out = ptr::null_mut::<c_void>();
            status((bs.handle_protocol)(handle, &mut guid, &mut out))?;
            if out.is_null() {
                return Err(efi::Status::DEVICE_ERROR);
            }
            Ok(out.cast())
        }
        let loaded = protocol::<loaded_image::Protocol>(bs, image, loaded_image::PROTOCOL_GUID)?;
        let fs = protocol::<simple_file_system::Protocol>(
            bs,
            unsafe { (*loaded).device_handle },
            simple_file_system::PROTOCOL_GUID,
        )?;
        let mut root = ptr::null_mut();
        status(unsafe { ((*fs).open_volume)(fs, &mut root) })?;
        Ok(Self(root))
    }

    pub fn open(&self, name: &[u8]) -> Result<Self> {
        let mut path = [0u16; 128];
        if name.len() >= path.len() || !name.is_ascii() || name.contains(&0) {
            return Err(efi::Status::INVALID_PARAMETER);
        }
        for (dest, &src) in path.iter_mut().zip(name) {
            *dest = src.into();
        }
        let mut child = ptr::null_mut();
        status(unsafe {
            ((*self.0).open)(self.0, &mut child, path.as_mut_ptr(), file::MODE_READ, 0)
        })?;
        Ok(File(child))
    }

    pub fn size(&self) -> Result<usize> {
        let mut info = Info::default();
        let mut length = mem::size_of_val(&info);
        status(unsafe {
            ((*self.0).get_info)(
                self.0,
                &mut file::INFO_ID.clone(),
                &mut length,
                info.0.as_mut_ptr().cast(),
            )
        })?;
        Ok(info.header(length)?.file_size as usize)
    }

    pub fn read_at(&self, offset: u64, mut dest: &mut [u8]) -> Result<()> {
        status(unsafe { ((*self.0).set_position)(self.0, offset) })?;
        while !dest.is_empty() {
            let mut size = dest.len();
            status(unsafe { ((*self.0).read)(self.0, &mut size, dest.as_mut_ptr().cast()) })?;
            if size == 0 || size > dest.len() {
                return Err(efi::Status::END_OF_FILE);
            }
            dest = &mut dest[size..];
        }
        Ok(())
    }

    pub fn visit(&self, mut entry: impl FnMut(&[u8], usize) -> Result<()>) -> Result<()> {
        loop {
            let mut info = Info::default();
            let mut length = mem::size_of_val(&info);
            status(unsafe { ((*self.0).read)(self.0, &mut length, info.0.as_mut_ptr().cast()) })?;
            if length == 0 {
                return Ok(());
            }
            let header = info.header(length)?;
            if header.attribute & file::DIRECTORY != 0 {
                continue;
            }
            let mut name = [0u8; crate::handoff::NAME_BYTES];
            let offset = mem::offset_of!(file::Info, file_name);
            let chars = unsafe {
                core::slice::from_raw_parts(
                    info.0.as_ptr().cast::<u16>().add(offset / 2),
                    (header.size as usize - offset) / 2,
                )
            };
            let end = chars
                .iter()
                .position(|&ch| ch == 0)
                .ok_or(efi::Status::VOLUME_CORRUPTED)?;
            if end == 0 || end >= name.len() {
                return Err(efi::Status::BAD_BUFFER_SIZE);
            }
            for (i, &ch) in chars[..end].iter().enumerate() {
                let byte = u8::try_from(ch).map_err(|_| efi::Status::UNSUPPORTED)?;
                if !(byte.is_ascii_alphanumeric() || b"_-.".contains(&byte)) {
                    return Err(efi::Status::UNSUPPORTED);
                }
                name[i] = byte;
            }
            entry(&name[..end], header.file_size as usize)?;
        }
    }
}

#[repr(align(8))]
struct Info([u8; 1024]);
impl Default for Info {
    fn default() -> Self {
        Self([0; 1024])
    }
}
impl Info {
    fn header(&self, length: usize) -> Result<&file::Info> {
        if !(mem::size_of::<file::Info>()..=self.0.len()).contains(&length) {
            return Err(efi::Status::VOLUME_CORRUPTED);
        }
        let header = unsafe { &*self.0.as_ptr().cast::<file::Info>() };
        if header.size as usize > length || (header.size as usize) < mem::size_of::<file::Info>() {
            return Err(efi::Status::VOLUME_CORRUPTED);
        }
        Ok(header)
    }
}
