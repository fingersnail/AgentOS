use super::{err, log};
use agent_assembly::Registry;
use alloc::{
    collections::BTreeSet,
    format,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use iface_environment::Environments;
use iface_measure::{Measurements, Record};
use iface_object::ObjectId;
use serde_json::json;

pub(super) struct Capture {
    meter: Arc<dyn Measurements>,
    samples: Vec<Record>,
    lost: u64,
}

impl Capture {
    pub(super) fn start(r: &Registry, transport: bool) -> Self {
        let meter = r.require::<Arc<dyn Measurements>>().clone();
        meter.enable(true);
        if transport {
            agent_base::timing::start(262144);
        }
        Self {
            meter,
            samples: Vec::new(),
            lost: 0,
        }
    }
    pub(super) fn poll(&mut self) {
        let batch = self.meter.drain(0, 4096);
        self.lost += batch.lost;
        self.samples.extend(batch.records.into_iter().filter(|v| {
            matches!(
                v.kind,
                "environment.missing"
                    | "environment.binding_filled"
                    | "event.produced"
                    | "activity.state.running"
                    | "activity.state.ready"
                    | "activity.state.completed"
                    | "activity.state.failed"
                    | "activity.state.cancelled"
            )
        }));
    }

    pub(super) fn report(
        self,
        r: &Registry,
        env: &dyn Environments,
        environment: &ObjectId,
    ) -> Result<(), String> {
        let samples = self.samples;
        let lost = self.lost;
        self.meter.enable(false);
        let (stamps, dropped) = agent_base::timing::finish();
        if dropped != 0 {
            return Err(format!("lost {dropped} transport timing records"));
        }
        for s in stamps.into_iter().filter(|s| {
            matches!(
                s.name,
                "http.sent"
                    | "model.completed"
                    | "model.woken"
                    | "model.taken"
                    | "model.selected"
                    | "model.submit"
                    | "model.admitted"
                    | "model.encode_begin"
                    | "model.encoded"
                    | "model.output_begin"
                    | "model.output_ready"
            ) || s.name.starts_with("turn.")
                || s.name.starts_with("cli.")
        }) {
            log(r, json!({"kind":s.name,"ns":s.ns,"a":s.a,"b":s.b}))?;
        }
        if lost != 0 {
            return Err(format!("lost {lost} timing records"));
        }
        let missing_events: BTreeSet<_> = samples
            .iter()
            .filter(|s| s.kind == "environment.missing")
            .filter_map(|s| s.cause.clone())
            .collect();
        for s in samples {
            if s.kind == "event.produced"
                && !s
                    .object
                    .as_ref()
                    .is_some_and(|id| missing_events.contains(id))
            {
                continue;
            }
            let path = if s.kind.starts_with("environment.") {
                env.resolve(environment, s.value as u32).map_err(err)?.path
            } else {
                None
            };
            log(
                r,
                json!({"kind":s.kind,"ns":s.time_ns,"activity":s.activity.as_ref().map(ToString::to_string),"value":s.value,"path":path,"object":s.object.as_ref().map(ToString::to_string),"cause":s.cause.as_ref().map(ToString::to_string)}),
            )?;
        }
        Ok(())
    }
}
