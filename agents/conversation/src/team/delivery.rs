//! Assignment delivery and region snapshots can be used independently of a program stream.
use super::*;
use super::work::new_slot;
use iface_environment::{Region, Target, TargetKind};
use web_agent_services::program::{bind_input, input_region};

pub(super) const DECLARE: CallSpec = CallSpec {
    name: "work.declare_delivery",
    description: "When receiving a direct assignment, first declare the delivery method. Use compute for calculating input data to get results, and ordinary for the rest.",
    parameters: &[
        ("mode", ValueType::Text, "compute, mixed (compute and ordinary files delivered together) or ordinary"),
        (
            "outputs",
            ValueType::Text,
            "Result file or directory JSON absolute path array. Use [] for ordinary delegation when delivering the entire workspace changes; list the files and generated deliverables to be modified in place when selecting specific paths, and append using the same pattern before handover. Use [] for pure numerical calculations.",
        ),
    ],
    returns: &[],
};

pub(super) const BUFFER: CallSpec = CallSpec {
    name: "work.buffer",
    description: "Create a named writable memory region in this delegation environment, initialized with UTF-8 text and the rest filled with zeros, returning the capacity. It can be used for data within messages, computation results, and temporary space. The attachment already has available region names.",
    parameters: &[
        ("name", ValueType::Text, "New area name, such as logs or scratch"),
        ("text", ValueType::Text, "Initial text. Empty string represents all zeros"),
        (
            "capacity",
            ValueType::U64,
            "Byte capacity, 0 means take the UTF-8 length of the text",
        ),
    ],
    returns: &[ValueType::U64],
};

pub(super) const SAVE: CallSpec = CallSpec {
    name: "work.save",
    description: "Save the first length bytes of the work area as a delegate file. The file saves the original bytes at the time of the call, and the work area can be reused. length can take the calculated length.",
    parameters: &[
        ("region", ValueType::Text, "Bound result area name"),
        ("length", ValueType::U64, "The actual number of bytes in the result, calculated from the region start"),
        ("path", ValueType::Text, "Absolute file path in the delegate environment"),
    ],
    returns: &[ValueType::U64],
};

impl Desk {
    pub(super) fn save_region(
        &self,
        view: &ObjectId,
        name: &str,
        length: u64,
        path: &str,
    ) -> Result<CallOutcome, String> {
        if !path.strip_prefix('/').is_some_and(valid_file_path) {
            return Err("Please enter a valid absolute file path".into());
        }
        self.publish_snapshot(view, path, self.region_bytes(view, name, length)?, bind_input)?;
        Ok(CallOutcome::Returned(vec![Value::U64(length)]))
    }

    pub(super) fn region_bytes(&self, view: &ObjectId, name: &str, length: u64) -> Result<Vec<u8>, String> {
        let slot = self.env.find(view, name).map_err(err)?;
        let Target::Region(region) = self.env.resolve(view, slot).map_err(err)?.target else {
            return Err("Source binding is not a memory area".into());
        };
        if length > region.length {
            return Err("Output length exceeds area capacity".into());
        }
        // Publish a snapshot so later writes to scratch space cannot change an
        // earlier result, even when the same worker exports several files.
        let size = usize::try_from(length).map_err(err)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).map_err(err)?;
        bytes.resize(size, 0);
        self.env
            .read_region(view, slot, 0, &mut bytes)
            .map_err(err)?;
        Ok(bytes)
    }

    pub(super) fn publish_snapshot(
        &self,
        destination: &ObjectId,
        path: &str,
        bytes: Vec<u8>,
        bind: fn(&dyn Environments, &ObjectId, &str, Region) -> Result<(), String>,
    ) -> Result<ObjectVersion, String> {
        let output = input_region(self.objects.as_ref(), bytes)?;
        if let Err(error) = bind(self.env.as_ref(), destination, path, output.clone()) {
            self.objects.delete(&output.object).map_err(err)?;
            return Err(error);
        }
        self.env.boundary(destination).map_err(err)?;
        Ok(self.env.mapping_pin(&output.object).map_err(err)?.source)
    }

    pub(super) fn create_buffer(
        &self,
        view: &ObjectId,
        name: &str,
        text: &str,
        capacity: u64,
    ) -> Result<CallOutcome, String> {
        let size = if capacity == 0 {
            text.len()
        } else {
            usize::try_from(capacity).map_err(err)?
        };
        if text.len() > size {
            return Err("Capacity is less than the initial text's UTF-8 length".into());
        }
        let slot = new_slot(&*self.env, view, name, TargetKind::Region)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).map_err(err)?;
        bytes.extend_from_slice(text.as_bytes());
        bytes.resize(size, 0);
        let region = input_region(self.objects.as_ref(), bytes)?;
        if let Err(error) = self.env.bind(view, slot, Target::Region(region.clone())) {
            self.objects.delete(&region.object).map_err(err)?;
            return Err(err(error));
        }
        Ok(CallOutcome::Returned(vec![Value::U64(size as u64)]))
    }
}
