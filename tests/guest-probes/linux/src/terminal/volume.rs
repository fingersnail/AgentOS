//! Sample the memory-accounting service while the import workers are parked.
use super::*;

pub(super) fn sample(s: &Scene<'_>, job: &Job, memory: &dyn MemoryAccounting) -> bool {
    let linux = &s.svc;
    if job.read(linux, "/app/ready", 1) != "1" {
        return false;
    }
    let usage = memory.snapshot();
    s.line(&format!("tool-volume-sample {}", json!({
        "used_bytes": usage.used_bytes, "frame_bytes": usage.frame_bytes,
        "heap_bytes": usage.heap_allocated_bytes, "address_spaces": null,
        "volume_rx_spaces": null, "rx_mappings": null, "file_pages": null,
        "distinct_backings": null, "mismatched_pages": null,
        "projected_mappings": null, "max_spaces_per_page": null,
        "unavailable_reason": "The public memory snapshot does not enumerate process mappings or identify backing pages."
    })));
    let iface_environment::FileEntry::File(binding) =
        linux.env.lookup_file(&job.env, "/app/release").unwrap()
    else {
        panic!("missing release file")
    };
    linux
        .env
        .write_region(&job.env, binding.slot, 0, b"1")
        .unwrap();
    true
}
