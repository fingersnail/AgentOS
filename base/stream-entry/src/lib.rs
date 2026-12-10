#![no_std]

//! Bind the stream publisher and executable backend during kernel assembly.
#[cfg(target_os = "none")]
mod direct;
#[cfg(target_os = "none")]
mod publisher;
#[cfg(target_os = "none")]
pub use publisher::{KernelPublisher, Published};

#[cfg(target_os = "none")]
extern crate alloc;

#[cfg(target_os = "none")]
pub fn install(registry: &mut agent_assembly::Registry) {
    use alloc::sync::Arc;
    use iface_stream::NativePublisher;

    registry.provide::<stream::Publish>(|image, proof| Ok(Arc::new(KernelPublisher.publish(image, proof)?)));
    registry.provide(stream::direct::Backend {
        publish: direct::publish,
        publish_batch: direct::publish_batch,
        prepare: direct::prepare,
    });
}
