use crate::{err, measurement::Window};
use agent_assembly::Registry;
use alloc::{boxed::Box, format, string::String, sync::Arc};
use iface_display::gateway::GatewayObservation;
use iface_platform::{BootConfig, Clock};
use iface_serial::SerialDevice;
use web_agent_assembly::GatewaySessionObserver;

struct Session {
    clock: Arc<dyn Clock>,
    serial: Arc<dyn SerialDevice>,
    window: Option<Window>,
    nonce: Option<String>,
    stop_line: Option<String>,
    snapshot_at: Option<u32>,
}

pub(super) fn run(r: &Registry) {
    web_agent_assembly::serve_gateway(r).expect("serve gateway");
}

pub(super) fn open(r: &Registry) -> Result<Box<dyn GatewaySessionObserver>, String> {
    let config = r.require::<Arc<dyn BootConfig>>();
    let clock = r.require::<Arc<dyn Clock>>().clone();
    let nonce = (r.require::<String>() == "m8-gateway128")
        .then(|| config.get("M8_NONCE").map(String::from).ok_or("missing gateway nonce"))
        .transpose()?;
    let window = Window::start(config.get("D52_MEASURE"), clock.as_ref())?;
    Ok(Box::new(Session {
        clock,
        serial: Arc::clone(r.require()),
        window,
        stop_line: nonce.as_ref().map(|nonce| format!("m8 peer-done {nonce}")),
        nonce,
        snapshot_at: (cfg!(feature = "scenarios") && config.get("GATEWAY_WAITER_SNAPSHOT") == Some("1"))
            .then_some(10_000),
    }))
}

impl GatewaySessionObserver for Session {
    fn ready(&mut self) -> Result<(), String> {
        if let Some(nonce) = &self.nonce {
            self.serial.write(format!("m8 peer-ready {nonce} m8-gateway128\n").as_bytes()).map_err(err)?;
        }
        Ok(())
    }

    fn poll(&mut self, timed: bool) {
        if let Some(window) = &mut self.window {
            window.poll(self.clock.as_ref(), timed);
        }
    }

    fn before_wait(&mut self, gateway: &dyn GatewayObservation) -> Result<(), String> {
        if let Some(rounds) = &mut self.snapshot_at {
            *rounds -= 1;
            if *rounds == 0 {
                let mut connections = alloc::vec::Vec::new();
                let mut waiters = alloc::vec::Vec::new();
                gateway.visit_read_waiters(&mut |connection, count| {
                    connections.push(connection);
                    waiters.push(serde_json::json!({"connection": connection, "count": count}));
                });
                let row = serde_json::json!({"round": 10000, "connections": connections, "waiters": waiters});
                self.serial.write(format!("d53 websocket {row}\n").as_bytes()).map_err(err)?;
                self.snapshot_at = None;
            }
        }
        Ok(())
    }

    fn exit_command(&self, line: &[u8]) -> Option<bool> {
        self.stop_line.as_ref().map(|stop| stop.as_bytes() == line)
    }

    fn stopped(&mut self) -> Result<(), String> {
        if let Some(window) = self.window.take() {
            window.finish(self.serial.as_ref())?;
        }
        Ok(())
    }

    fn finish(&mut self, _r: &Registry) -> Result<(), String> {
        #[cfg(all(target_os = "none", feature = "m8"))]
        if self.nonce.is_some() {
            crate::model_stages::export_gateway(_r)?;
        }
        #[cfg(all(target_os = "none", feature = "scenarios"))]
        crate::model_stages::dump(self.serial.as_ref())?;
        Ok(())
    }
}
