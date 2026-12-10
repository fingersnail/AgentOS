//! Serial console capability for installed agent programs.
use alloc::{format, sync::Arc, vec::Vec};
use iface_kernel::{Call, CallContext, CallError, CallOutcome, KernelInterface, Value};
use iface_serial::SerialDevice;

pub const CONSOLE_WRITE: &str = "console.write";

/// Byte-console entry point for Services::interfaces.
pub struct Console(pub Arc<dyn SerialDevice>);
impl KernelInterface for Console {
    fn invoke(&self, _: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
        if call.name != CONSOLE_WRITE {
            return Err(CallError::UnknownInterface);
        }
        let [Value::Text(line)] = &call.arguments[..] else {
            return Err(CallError::InvalidArguments);
        };
        self.0
            .write(line.as_bytes())
            .map_err(|e| CallError::Failed(format!("serial: {e:?}")))?;
        Ok(CallOutcome::Returned(Vec::new()))
    }
}
