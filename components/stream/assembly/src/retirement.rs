use alloc::sync::Arc;
use stream::RetiredPublication;

#[cfg(target_os = "none")]
pub(super) fn install() -> Arc<dyn Fn(RetiredPublication) + Send + Sync> {
    use agent_base::{apic::LocalCpu, carriers::Event, sync::ThreadLock};
    use alloc::{boxed::Box, vec::Vec};
    use iface_platform::{Carriers, Locked};

    let queue = Arc::new((
        ThreadLock::new(Vec::<RetiredPublication>::new()),
        Event::new(),
    ));
    let worker = queue.clone();
    LocalCpu
        .dispatch_service(
            0,
            Box::new(move || {
                loop {
                    let (pending, ready) = worker.as_ref();
                    let observed = ready.generation();
                    let mut batch = pending.with(core::mem::take);
                    // Completing a publication and dropping its lease may wake an exclusive
                    // borrower. Both happen outside the queue lock.
                    batch.retain(|dirty| dirty.publish().is_err());
                    if batch.is_empty() {
                        ready.wait(observed);
                    } else {
                        pending.with(|next| next.append(&mut batch));
                        ready.wait_for_ms(observed, 10);
                    }
                }
            }),
        )
        .expect("start atomic publication retries");

    Arc::new(move |dirty| {
        queue.0.with(|pending| pending.push(dirty));
        queue.1.signal();
    })
}

#[cfg(not(target_os = "none"))]
pub(super) fn install() -> Arc<dyn Fn(RetiredPublication) + Send + Sync> {
    Arc::new(stream::retry_publication_on_host)
}
