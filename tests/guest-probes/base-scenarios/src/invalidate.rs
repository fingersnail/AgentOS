use crate::samples::collect;
use agent_assembly::Registry;
use agent_base::{carriers, native::WritableCode, smp, sync::ThreadLock};
use alloc::{boxed::Box, format, sync::Arc, vec::Vec};
use iface_platform::{Carriers, Locked};
use stream::{NativeFrame, NativeStop, direct::Backend, translate, verify};

// An exclusive writable slice can be handed to a different CPU. Its hardware
// access must remain visible when the allocating CPU finally seals the page.
fn remote_writer(service: &dyn Carriers) {
    let code = WritableCode::allocate(64).unwrap();
    let back = Arc::new(ThreadLock::new(Some(code)));
    let peer = back.clone();
    service
        .dispatch(
            1,
            Box::new(move || {
                peer.with(|slot| {
                    slot.as_mut().unwrap().bytes_mut()[0] = 0;
                })
            }),
        )
        .unwrap();
    carriers::run_until_idle();
    let code = back.with(Option::take).unwrap();
    let before = smp::direct_invalidations();
    let sealed = code.seal();
    let after = smp::direct_invalidations();
    assert_eq!(after.0 - before.0, 1);
    assert_eq!(after.1[1] - before.1[1], 1);
    drop(sealed);
}

pub fn run(r: &Registry) {
    let service = r.require::<Arc<dyn Carriers>>();
    remote_writer(service.as_ref());
    let backend = r.require::<Backend>();
    let proofs: Vec<_> = (0..1000)
        .map(|i| {
            verify(
                &format!(".entry e\n.exit next\ne:\nmov r8,{i}\nexit next"),
                &[],
            )
            .unwrap()
        })
        .collect();
    let images: Vec<_> = proofs
        .iter()
        .map(|proof| (Arc::new(translate(proof).unwrap()), proof))
        .collect();
    let mut index = 0;
    collect(r, || {
        let before = smp::direct_invalidations();
        let code = (backend.publish_batch)(&images, None).unwrap();
        let after = smp::direct_invalidations();
        let sent: usize = after
            .1
            .iter()
            .zip(before.1)
            .map(|(new, old)| new - old)
            .sum();
        assert_eq!(code.len(), 1000);
        let mut frame = NativeFrame::default();
        assert_eq!(
            code[index].0.enter(0, &mut frame, &mut [], &[]),
            Ok(NativeStop::Exit(0))
        );
        assert_eq!(frame.words[0], index as u64);
        index = (index + 1) % code.len();
        [(after.0 - before.0) as u64, sent as u64]
    });
}

#[cfg(target_os = "none")]
pub(crate) fn install(r: &mut agent_assembly::Registry) {
    r.scenario("m8-invalidate", run);
}
