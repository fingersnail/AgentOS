use agent_assembly::{Registry, RunUntilIdle};
use agent_base::machine::print;
use alloc::{boxed::Box, format, string::String, sync::Arc};
use iface_context::{Contexts, Part, SegmentKind};
use iface_display::gateway::GatewayObservation;
use iface_object::{ObjectId, ObjectStore, Objects};
use iface_platform::Clock;
use web_agent_assembly::{GatewayInterest, GatewayIoObserver, ObserveGatewayIo};

pub(super) fn install(r: &mut Registry) {
    r.provide(ObserveGatewayIo(|| Box::new(Census::default())));
}

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Requested,
    AfterFlush,
}

#[derive(Default)]
struct Census {
    phase: Phase,
    batch: usize,
    garbage: GatewayGarbage,
}

impl GatewayIoObserver for Census {
    fn serial_line(&mut self, line: &[u8]) {
        if line == b"d57-census" {
            self.phase = Phase::Requested;
        }
    }

    fn after_io(
        &mut self,
        r: &Registry,
        gateway: &dyn GatewayObservation,
        models_idle: &dyn Fn() -> bool,
    ) -> Result<GatewayInterest, String> {
        match self.phase {
            Phase::Idle => return Ok(GatewayInterest::Wait(None)),
            Phase::AfterFlush => {
                sample(r, gateway, self.batch, &self.garbage)?;
                self.phase = Phase::Idle;
                return Ok(GatewayInterest::Wait(None));
            }
            Phase::Requested => {}
        }
        if models_idle() {
            let drain = r.require::<RunUntilIdle>().0;
            drain();
            if models_idle() {
                self.batch += 1;
                self.garbage.retire(r, self.batch).map_err(|e| format!("{e:?}"))?;
                drain();
                self.phase = Phase::AfterFlush;
                return Ok(GatewayInterest::Poll);
            }
        }
        // Background model notices can arrive without another browser packet.
        let now = r.require::<Arc<dyn Clock>>().now_ns();
        Ok(GatewayInterest::Wait(Some(now.saturating_add(10_000_000))))
    }
}

fn sample(r: &Registry, gateway: &dyn GatewayObservation, batch: usize, garbage: &GatewayGarbage) -> Result<(), String> {
    print(format_args!("d57 checkpoint gateway-batches {batch}\n"));
    for name in ["d57-gateway-reclaim", "d57-heap-usage", "d55-activity-usage", "d57-store-usage"] {
        r.run(name);
    }
    let peer = gateway.first_delivery_usage().ok_or("browser disconnected before census")?;
    print(format_args!("d57 delivery-usage {}\n", serde_json::to_string(&peer).unwrap()));
    let (turns, writers) = model_harness::journal_usage();
    print(format_args!("d57 harness-usage {{\"turns\":{turns},\"writers\":{writers}}}\n"));
    garbage.measure(r).map_err(|e| format!("{e:?}"))?;
    print(format_args!("d57 sampled {batch}\n"));
    Ok(())
}

// Numbers and hashes held by the observer do not pin any version or block.
#[derive(Default)]
struct GatewayGarbage {
    context: Option<ObjectId>,
    deleted_blocks: [Option<iface_object::ContentHash>; 3],
}

impl GatewayGarbage {
    fn retire(&mut self, r: &Registry, batch: usize) -> Result<(), iface_object::ObjectError> {
        let context = match &self.context {
            Some(id) => id,
            None => self
                .context
                .insert(r.require::<Arc<dyn Contexts>>().create_scratch(SegmentKind::User)?),
        };
        for i in 0..4 {
            r.require::<Arc<dyn Contexts>>()
                .append(context, Part::Text(format!("D57 version {batch}/{i}")))?;
        }
        let disposable = r.require::<Arc<dyn Contexts>>().create_scratch(SegmentKind::User)?;
        r.require::<Arc<dyn Contexts>>().append(
            &disposable,
            Part::Text(format!("D57 discarded block {batch}")),
        )?;
        let hash = r.require::<Arc<dyn Contexts>>().seal(&disposable, SegmentKind::User)?;
        r.require::<Arc<dyn ObjectStore>>().get_block(hash)?;
        r.require::<Arc<dyn Objects>>().delete(&disposable)?;
        self.deleted_blocks[batch - 1] = Some(hash);
        Ok(())
    }

    fn measure(&self, r: &Registry) -> Result<(), iface_object::ObjectError> {
        fn retained<T>(
            result: Result<T, iface_object::ObjectError>,
        ) -> Result<usize, iface_object::ObjectError> {
            match result {
                Ok(_) => Ok(1),
                Err(iface_object::ObjectError::NotFound) => Ok(0),
                Err(error) => Err(error),
            }
        }
        let context = self.context.as_ref().expect("D57 scratch context");
        let head = r.require::<Arc<dyn ObjectStore>>().latest_version(context)?;
        r.require::<Arc<dyn ObjectStore>>().read(context, Some(head))?;
        r.require::<Arc<dyn ObjectStore>>().read(context, Some(head - 1))?;
        let mut versions = 0;
        for revision in 1..head - 1 {
            versions += retained(r.require::<Arc<dyn ObjectStore>>().read(context, Some(revision)))?;
        }
        let mut blocks = 0;
        for hash in self.deleted_blocks.iter().flatten() {
            blocks += retained(r.require::<Arc<dyn ObjectStore>>().get_block(*hash))?;
        }
        agent_base::machine::print(format_args!(
            "d57 garbage-usage {{\"old_versions\":{versions},\"unreferenced_blocks\":{blocks}}}\n"
        ));
        Ok(())
    }
}
