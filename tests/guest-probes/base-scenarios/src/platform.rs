use agent_assembly::Registry;
use agent_base::carriers;
use agent_base::machine;
use agent_base::memory::Pages;
use alloc::sync::Arc;
use iface_platform::{BootFiles, Carriers};
use iface_serial::SerialDevice;

/// Exercise the checked admission path, including a caller that already has IF clear.
pub(crate) fn no_switch_wait(_: &Registry) {
    use agent_base::sync::ThreadLock;
    use iface_platform::Locked;
    let event = carriers::Event::new();
    let previous = event.generation();
    let current = event.signal();
    assert!(event.wait(previous));
    ThreadLock::new(()).with(|_| {
        ThreadLock::new(()).with(|_| {
            assert!(!event.wait(previous));
            assert!(!event.wait_for_ms(current, 0));
            agent_base::diagnostics::without_interrupts(|| {
                let error = event
                    .try_wait(current)
                    .expect_err("unready wait held two locks");
                assert_eq!(error.held_locks, 2);
            });
        });
    });
    machine::print(format_args!("no-switch-wait: returned\n"));
}

pub(crate) fn serial_ready(r: &Registry) {
    let serial = &r.require::<Arc<dyn SerialDevice>>();
    let event = Arc::new(carriers::Event::new());
    assert_eq!(serial.try_read().unwrap(), None);
    for &byte in b"xy" {
        let seen = event.generation();
        let notice = event.clone();
        assert!(serial.notify_readable(alloc::boxed::Box::new(move || {
            notice.signal();
        })));
        // The permanent UART worker can stay parked across both drains.
        carriers::run_until_idle();
        let complete = Arc::new(core::sync::atomic::AtomicBool::new(false));
        let received = complete.clone();
        let wait = event.clone();
        iface_platform::Carriers::dispatch(
            &agent_base::apic::LocalCpu,
            0,
            alloc::boxed::Box::new(move || {
                if byte == b'x' {
                    machine::print(format_args!("serial-ready armed\n"));
                }
                while wait.generation() == seen {
                    assert!(wait.wait(seen));
                }
                received.store(true, core::sync::atomic::Ordering::Release);
            }),
        )
        .unwrap();
        carriers::run_until_idle();
        assert!(complete.load(core::sync::atomic::Ordering::Acquire));
        assert_eq!(serial.try_read().unwrap(), Some(byte));
        assert_eq!(event.generation(), seen + 1);
    }
    machine::print(format_args!("serial-ready: ok\n"));
}

pub(crate) fn memory_usage(r: &Registry) {
    let mut small = alloc::vec![0xacu8; 33];
    let original = small.as_ptr();
    small.reserve_exact(22);
    assert_eq!(small.as_ptr(), original);
    small.reserve_exact(120);
    assert!(small.iter().all(|&b| b == 0xac));
    drop(small);
    let meter = r.require::<Arc<dyn iface_platform::MemoryAccounting>>();
    let before = meter.snapshot();
    let size = (meter.capacity_bytes().unwrap() as usize / 4).min(30_000 * 4096);
    let heap = alloc::vec![0xa5u8; size];
    let pages = Pages::allocate(7).expect("memory probe frames");
    core::hint::black_box((&heap, &pages));
    let live = meter.snapshot();
    let heap_delta = live.heap_allocated_bytes - before.heap_allocated_bytes;
    assert!((size as u64..size as u64 + 16).contains(&heap_delta));
    assert_eq!(live.frame_bytes - before.frame_bytes, 7 * 4096);
    assert_eq!(live.used_bytes - before.used_bytes, heap_delta + 7 * 4096);
    drop(pages);
    drop(heap);
    let after = meter.snapshot();
    assert_eq!(after.used_bytes, before.used_bytes);
    machine::print(format_args!(
        "memory-usage: before={} heap_delta={} frame_delta={} after={}\nmemory-usage: ok\n",
        before.used_bytes,
        heap_delta,
        live.frame_bytes - before.frame_bytes,
        after.used_bytes
    ));
}

fn serial_transmit(r: &Registry) {
    let serial = r.require::<Arc<dyn SerialDevice>>();
    let files = r.require::<Arc<dyn BootFiles>>();
    let data = files.get("tx").expect("serial fixture");
    let (first, second) = data.split_at(data.len() / 2);
    serial.write(b"serial-tx begin\n").unwrap();
    serial.write(first).unwrap();
    serial.write(second).unwrap();
    serial.write(b"serial-tx end\n").unwrap();
}

pub(crate) fn boot_files(r: &Registry) {
    use agent_base::sha256::{Digest, Sha256};

    let files = r.require::<Arc<dyn BootFiles>>();
    let names = files.names();
    machine::print(format_args!("boot-files: count={}\n", names.len()));
    for name in names {
        let bytes = files.get(name).expect("enumerated boot file");
        let digest = Sha256::digest(bytes);
        machine::print(format_args!(
            "boot-files: name={name} len={} sha256={digest:x}\n",
            bytes.len()
        ));
    }
    machine::print(format_args!("boot-files: ok\n"));
}

pub(crate) fn smp(r: &Registry) {
    use alloc::boxed::Box;
    use core::sync::atomic::{AtomicU32, Ordering};
    let cpus = agent_base::smp::count();
    assert!(cpus > 1);
    let ran = Arc::new(AtomicU32::new(0));
    for cpu in 0..cpus {
        let ran = ran.clone();
        r.require::<Arc<dyn Carriers>>()
            .dispatch(
                cpu,
                Box::new(move || {
                    assert_eq!(agent_base::smp::current(), cpu);
                    machine::print(format_args!("smp: wake from=0 run={cpu}\n"));
                    crate::native::run();
                    ran.fetch_or(1 << cpu, Ordering::Release);
                }),
            )
            .unwrap();
    }
    carriers::run_until_idle();
    assert_eq!(ran.load(Ordering::Acquire).count_ones(), cpus);
    crate::carrier_scenario::movable_with_full_preferred_cpu();
    machine::print(format_args!("smp: ok\n"));
}

pub(crate) fn exception(_: &Registry) {
    agent_base::traps::exercise_invalid_opcode()
}

pub(crate) fn install(r: &mut agent_assembly::Registry) {
    if r.get::<alloc::string::String>()
        .is_some_and(|name| name == "boot")
    {
        r.before_run(|_| {
            let mut pages = Pages::allocate(2).expect("two physical frames");
            let bytes = &mut pages.as_mut_slice()[4095..4097];
            bytes.copy_from_slice(&[0xaa, 0x55]);
            let copy = alloc::vec::Vec::from(&*bytes);
            drop(pages);
            assert_eq!(copy, [0xaa, 0x55]);
        });
    }
    r.scenario("smp", smp);
    r.scenario("serial-ready", serial_ready);
    r.scenario("serial-tx", serial_transmit);
    r.scenario("memory-usage", memory_usage);
    r.scenario("boot-files", boot_files);
    r.scenario("exception", exception);
    r.scenario("no-switch-wait", no_switch_wait);
}
