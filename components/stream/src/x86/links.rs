//! Link position-independent copies of verified register-only fragments. Each
//! patched exit keeps its original spill path for invalidation or a timer cut.
use super::*;

const _: () = assert!(core::mem::size_of::<iface_stream::LinkStep>() == 24);
const _: () = assert!(core::mem::offset_of!(iface_stream::LinkTrace, steps) == 8);
const _: () = assert!(iface_stream::LINK_LIMIT <= 127);

pub(crate) fn link_images(
    images: &[&NativeImage],
    routes: &BTreeMap<(usize, u32), usize>,
) -> Option<NativeImage> {
    let first = images.first()?;
    let mut bytes = Vec::new();
    let mut entries = Vec::new();
    let mut bodies = Vec::new();
    for (index, image) in images.iter().enumerate() {
        if image.is_linked() || image.view_count() != 0 || image.entry_offset(0)? != 0 {
            return None;
        }
        entries.push((u32::try_from(index).ok()?, bytes.len()));
        bodies.push(bytes.len() + *image.source.as_ref()?.starts.first()?);
        bytes.extend_from_slice(image.bytes());
    }
    for (index, image) in images.iter().enumerate() {
        for &(edge, stub, stop) in &image.link_exits {
            let Some(&destination) = routes.get(&(index, edge)) else {
                continue;
            };
            let original = entries[index].1 + stub;
            let guard = bytes.len();
            // The original stub is "mov rax,stop; jmp spill". Reuse the
            // original jump on a miss; the fall-through is never executable.
            bytes[original] = 0xe9;
            patch(&mut bytes, original + 1, guard).ok()?;
            guard_exit(
                &mut bytes,
                edge,
                destination as u32,
                *bodies.get(destination)?,
                stop,
                original + 10,
            )?;
        }
    }
    Some(NativeImage {
        hash: first.hash(),
        bytes,
        entries,
        source: None,
        view_count: 0,
        constant_pages: Arc::from([]),
        link_exits: Vec::new(),
        linked: true,
        direct: false,
        group_entries: Vec::new(),
    })
}

fn timestamp(bytes: &mut Vec<u8>, displacement: u8) {
    if iface_environment::timing::ENABLED {
        // The entry clock uses this CPU's calibrated invariant TSC.
        bytes.extend_from_slice(&[
            0x0f,
            0xae,
            0xe8,
            0x0f,
            0x31,
            0x48,
            0xc1,
            0xe2,
            32,
            0x48,
            0x09,
            0xd0,
            0x48,
            0x89,
            0x47,
            displacement,
        ]);
    }
}

fn guard_exit(
    bytes: &mut Vec<u8>,
    edge: u32,
    destination: u32,
    body: usize,
    stop: NativeStop,
    spill_jump: usize,
) -> Option<()> {
    // rdi is the register frame, rcx the timer flag, and rsi the three checked descriptors.
    bytes.extend_from_slice(&[
        0x48,
        0x8b,
        0x56,
        32,
        0x48,
        0x8b,
        0x02,
        0x48,
        0x83,
        0xf8,
        iface_stream::LINK_LIMIT as u8,
    ]);
    let full = relative(bytes, Some(0x83)); // jae spill
    bytes.extend_from_slice(&[0x57, 0x48, 0x6b, 0xc0, 24, 0x48, 0x8d, 0x7c, 0x02, 8]); // rdi = &steps[count]
    timestamp(bytes, 8);
    bytes.extend_from_slice(&[0x80, 0x39, 0]);
    let timer = relative(bytes, Some(NOT_EQUAL));
    let mut misses = [timer; 3];
    for (i, displacement) in [0u8, 16].into_iter().enumerate() {
        bytes.extend_from_slice(&[
            0x48,
            0x8b,
            0x46,
            displacement,
            0x48,
            0x8b,
            0x00,
            0x48,
            0x3b,
            0x46,
            displacement + 8,
        ]); // load generation and compare with admitted epoch
        misses[i + 1] = relative(bytes, Some(NOT_EQUAL));
    }
    bytes.extend_from_slice(&[0xc7, 0x07]);
    bytes.extend_from_slice(&edge.to_le_bytes());
    bytes.extend_from_slice(&[0xc7, 0x47, 4]);
    bytes.extend_from_slice(&destination.to_le_bytes());
    bytes.extend_from_slice(&[0x48, 0x8b, 0x56, 32, 0x48, 0xff, 0x02]); // ++trace.count
    timestamp(bytes, 16);
    bytes.push(0x5f);
    let jump = relative(bytes, None);
    patch(bytes, jump, body).ok()?;
    let restore = bytes.len();
    for field in misses {
        patch(bytes, field, restore).ok()?;
    }
    bytes.push(0x5f);
    let miss = bytes.len();
    patch(bytes, full, miss).ok()?;
    bytes.extend_from_slice(&[0x48, 0xb8]);
    bytes.extend_from_slice(&stop.encode().to_le_bytes());
    let jump = relative(bytes, None);
    patch(bytes, jump, spill_jump).ok()?;
    Some(())
}
