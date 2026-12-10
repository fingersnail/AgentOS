use crate::{ContentHash, ObjectError};
use alloc::{sync::Arc, vec::Vec};
use core::{any::Any, ops::Deref};

/// Immutable block and one lazily decoded representation. Its cache follows
/// the resident bytes through collection and eviction.
pub struct ResidentBlock {
    bytes: Vec<u8>,
    decoded: spin::Once<Arc<dyn Any + Send + Sync>>,
}

impl ResidentBlock {
    pub fn new(bytes: &[u8]) -> Self {
        Self {
            bytes: bytes.to_vec(),
            decoded: spin::Once::new(),
        }
    }

    fn copy_bytes(bytes: &[u8]) -> Result<Vec<u8>, ObjectError> {
        let mut copy = Vec::new();
        copy.try_reserve_exact(bytes.len()).map_err(|_| ObjectError::OutOfMemory)?;
        copy.extend_from_slice(bytes);
        Ok(copy)
    }

    /// Store already owned bytes without a second allocation for the payload.
    pub fn from_owned(bytes: Vec<u8>) -> Result<Arc<Self>, ObjectError> {
        Arc::try_new(Self { bytes, decoded: spin::Once::new() })
            .map_err(|_| ObjectError::OutOfMemory)
    }

    pub fn try_copy(bytes: &[u8]) -> Result<Arc<Self>, ObjectError> {
        Self::from_owned(Self::copy_bytes(bytes)?)
    }

    pub fn try_to_vec(&self) -> Result<Vec<u8>, ObjectError> {
        Self::copy_bytes(&self.bytes)
    }

    /// Returns the shared value and whether this call materialized it.
    pub fn decode<T: Any + Send + Sync>(
        &self,
        parse: impl Fn(&[u8]) -> Result<T, ObjectError>,
    ) -> Result<(Arc<T>, bool), ObjectError> {
        let mut fresh = false;
        let slot = self.decoded.try_call_once(|| {
            fresh = true;
            Ok(Arc::new(parse(&self.bytes)?) as Arc<dyn Any + Send + Sync>)
        })?;
        match slot.clone().downcast::<T>() {
            Ok(value) => Ok((value, fresh)),
            // A different interpretation of the same bytes can still be read.
            Err(_) => Ok((Arc::new(parse(&self.bytes)?), true)),
        }
    }
}

impl Deref for ResidentBlock {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_block_keeps_its_allocation_and_mutable_read_has_its_own_bytes() {
        let data = alloc::vec![9; 65536];
        let original = data.as_ptr();
        let block = ResidentBlock::from_owned(data).unwrap();
        assert_eq!(block.as_ptr(), original);
        let mut copy = block.try_to_vec().unwrap();
        copy[0] = 10;
        assert_eq!(block[0], 9);
        assert_eq!(ResidentBlock::try_copy(&copy).unwrap()[0], 10);
    }
}

/// Child hashes referenced by immutable block bytes. A staged parent keeps
/// its children alive until publication or abandonment, including across swap.
pub trait LinkedBlocks: Send + Sync {
    fn put_linked_block_pinned(
        &self,
        bytes: &[u8],
        children: &[ContentHash],
    ) -> Result<(ContentHash, Arc<dyn Any + Send + Sync>), ObjectError>;
}
