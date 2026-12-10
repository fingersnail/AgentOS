//! Fallible capacity growth for data owned by a user request. Buffers keep
//! the normal global allocator and can be dropped by a different CPU.
use alloc::{string::String, vec::Vec};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OutOfMemory;

#[cfg(target_os = "none")]
pub struct UserHeap {
    pub available: fn() -> bool,
    pub reserve: fn(&mut dyn FnMut() -> bool) -> bool,
}

#[cfg(target_os = "none")]
static HEAP: spin::Once<UserHeap> = spin::Once::new();

#[cfg(target_os = "none")]
pub fn install(heap: UserHeap) {
    HEAP.call_once(|| heap);
}

/// Check admission at an operation boundary. Each actual heap or frame
/// growth checks the reserve again under the allocator lock.
pub fn admit() -> Result<(), OutOfMemory> {
    #[cfg(target_os = "none")]
    if let Some(heap) = HEAP.get() && !(heap.available)() {
        return Err(OutOfMemory);
    }
    Ok(())
}

fn reserve(mut grow: impl FnMut() -> bool) -> Result<(), OutOfMemory> {
    #[cfg(target_os = "none")]
    if let Some(heap) = HEAP.get() {
        return (heap.reserve)(&mut grow).then_some(()).ok_or(OutOfMemory);
    }
    grow().then_some(()).ok_or(OutOfMemory)
}

pub fn try_reserve<T>(buf: &mut Vec<T>, additional: usize) -> Result<(), OutOfMemory> {
    if additional <= buf.capacity() - buf.len() {
        return Ok(());
    }
    reserve(|| buf.try_reserve(additional).is_ok())
}

pub fn try_reserve_exact<T>(buf: &mut Vec<T>, additional: usize) -> Result<(), OutOfMemory> {
    if additional <= buf.capacity() - buf.len() {
        return Ok(());
    }
    reserve(|| buf.try_reserve_exact(additional).is_ok())
}

pub fn try_string(text: &str) -> Result<String, OutOfMemory> {
    let mut result = String::new();
    if !text.is_empty() {
        reserve(|| result.try_reserve_exact(text.len()).is_ok())?;
        result.push_str(text);
    }
    Ok(result)
}

pub fn zeroed_bytes(len: usize) -> Result<Vec<u8>, OutOfMemory> {
    let mut bytes = Vec::new();
    try_reserve_exact(&mut bytes, len)?;
    bytes.resize(len, 0);
    Ok(bytes)
}

pub fn copy_bytes(src: &[u8]) -> Result<Vec<u8>, OutOfMemory> {
    let mut bytes = Vec::new();
    try_reserve_exact(&mut bytes, src.len())?;
    bytes.extend_from_slice(src);
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_growth_preserves_owned_bytes() {
        let mut bytes = copy_bytes(b"keep").unwrap();
        assert_eq!(try_reserve_exact(&mut bytes, usize::MAX), Err(OutOfMemory));
        assert_eq!(try_reserve(&mut bytes, usize::MAX), Err(OutOfMemory));
        assert_eq!(bytes, b"keep");
    }
}
