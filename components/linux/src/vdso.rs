use crate::mapping::page_from_bytes;
use crate::memory::{Frame, Memory};
use alloc::sync::Arc;
use iface_domain::{AddressSpace, ExecutablePage, PAGE_SIZE, Protection, RegionMode, RegionPage};
use iface_platform::TscClock;

const IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/linux-vdso.so.1"));
const _: () = assert!(IMAGE.len() <= PAGE_SIZE);

#[derive(Clone)]
pub(super) struct Vdso {
    variables: Arc<RegionPage>,
    image: Arc<ExecutablePage>,
}

impl Vdso {
    pub fn new(clock: TscClock, realtime: Option<(u64, u64)>) -> Self {
        let (wall_ns, monotonic_ns) = realtime.unwrap_or_default();
        let words = [
            clock.epoch_tsc(),
            clock.frequency_hz().get(),
            wall_ns,
            monotonic_ns,
            u64::from(realtime.is_some()),
        ];
        let mut bytes = [0; 40];
        for (dst, word) in bytes.chunks_exact_mut(8).zip(words) {
            dst.copy_from_slice(&word.to_le_bytes());
        }
        Self {
            variables: page_from_bytes(&bytes),
            image: ExecutablePage::seal(page_from_bytes(IMAGE))
                .ok()
                .expect("unique vDSO page"),
        }
    }

    pub fn install(
        &self,
        memory: &mut Memory,
        space: &dyn AddressSpace,
        data: u64,
    ) -> Result<u64, &'static str> {
        let text = data + PAGE_SIZE as u64;
        memory
            .reserve(data..text, Some(Protection::Read), false)
            .map_err(|_| "reserve vvar")?;
        memory
            .reserve(
                text..text + PAGE_SIZE as u64,
                Some(Protection::ReadExecute),
                false,
            )
            .map_err(|_| "reserve vDSO")?;
        space
            .map_region(
                data,
                PAGE_SIZE,
                Protection::Read,
                RegionMode::CopyOnWrite,
                core::slice::from_ref(&self.variables),
            )
            .map_err(|_| "map vvar")?;
        space
            .map_executable(text, PAGE_SIZE, core::slice::from_ref(&self.image))
            .map_err(|_| "map vDSO")?;
        memory.initial(data, Frame::Data(self.variables.clone()));
        memory.initial(text, Frame::Text(self.image.clone()));
        Ok(text)
    }
}
