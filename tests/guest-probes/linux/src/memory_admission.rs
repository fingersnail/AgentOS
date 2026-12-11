//! Exercise a real Linux syscall at the waterline with other address spaces live.
use super::*;
use agent_base::memory::{Pages, frame_availability, kernel_reserve_pages};
use iface_platform::{Carriers, user_memory};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use alloc::boxed::Box;

const PROGRAM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/memory-admission"));

fn hold_frames() -> Vec<Pages> {
    let reserve = kernel_reserve_pages();
    let mut held = Vec::new();
    while user_memory::admit().is_ok() {
        let free = frame_availability().free_pages;
        let mut count = free.saturating_sub(reserve).clamp(1, 4096);
        loop {
            if let Some(extent) = Pages::allocate(count) {
                held.push(extent);
                break;
            }
            assert!(count > 1, "unable to reach the user waterline");
            count /= 2;
        }
    }
    held
}

pub(super) fn run(registry: &Registry) {
    let scene = Scene::stepped(registry, "linux-memory-admission");
    scene.file("probe", "/probe", PROGRAM);
    let control = scene.run("/probe".into(), &["probe"]);
    assert_eq!(control.bytes, b"checked\n");
    let cpu = (scene.svc.cpu)();
    let activities = &scene.svc.activities;
    let started = |arg| {
        let id = scene.launch("/probe".into(), &["probe", arg]);
        for _ in 0..131_072 {
            let claim = activities.next(cpu).expect("runnable Linux activity");
            assert_eq!(claim.id, id);
            // The fixture puts the return PC of sched_yield in rdi. The
            // dispatcher saves rax and rdi first, including on preemption.
            if let ResumeState::Linux { pc, registers } = &claim.resume
                && *pc != 0
                && registers.first() == Some(&0)
                && registers.get(1) == Some(pc)
            {
                return claim;
            }
            activities.execute(&claim).unwrap();
        }
        panic!("{arg} did not reach its memory-pressure checkpoint");
    };
    let selected = started("memory");
    let writer = started("writer");
    let peers: Vec<_> = (0..30).map(|_| scene.launch("/probe".into(), &["probe"])).collect();
    let held = hold_frames();
    let before = frame_availability();
    assert!(user_memory::zeroed_bytes(32 << 20).is_err());
    assert!(user_memory::zeroed_bytes(418_176).is_err());
    let mut emergency = Pages::allocate(2).expect("kernel recovery frames");
    emergency.as_mut_slice()[0] = 71;
    activities.execute(&writer).unwrap();
    assert!(matches!(activities.get(&writer.id).unwrap().state, State::Ready));
    activities.execute(&selected).unwrap();
    assert_eq!(scene.result(&selected.id).0, 12);
    assert_eq!(emergency.as_mut_slice()[0], 71);
    // Admission reclaims idle heap extents that held the retired Linux pages.
    assert!(user_memory::admit().is_ok());
    let after_exit = frame_availability();
    assert!(
        after_exit.free_pages > before.free_pages,
        "free pages before={} after={}", before.free_pages, after_exit.free_pages
    );
    drop(emergency);

    // Release the peer carriers together, keeping ballast pinned until all
    // outputs have committed. Every carrier uses the public activity executor.
    let cpus = agent_base::smp::count();
    let stop = Arc::new(AtomicBool::new(false));
    let running = Arc::new(AtomicU32::new(cpus.saturating_sub(1)));
    for lane in 1..cpus {
        let (stop, running, activities) = (stop.clone(), running.clone(), activities.clone());
        registry.require::<Arc<dyn Carriers>>().dispatch(lane, Box::new(move || {
            while !stop.load(Ordering::Acquire) {
                if let Some(task) = activities.next(lane) {
                    activities.execute(&task).unwrap();
                } else {
                    core::hint::spin_loop();
                }
            }
            running.fetch_sub(1, Ordering::Release);
        })).expect("dispatch peer carrier");
    }
    let begin = scene.svc.clock.now_ns();
    while peers.iter().chain([&writer.id]).any(|id| !matches!(activities.get_shared(id).unwrap().state, State::Ended(_))) {
        if let Some(task) = activities.next(cpu) {
            activities.execute(&task).unwrap();
        }
        assert!(scene.svc.clock.now_ns() - begin < 60_000_000_000, "peers did not finish");
    }
    stop.store(true, Ordering::Release);
    while running.load(Ordering::Acquire) != 0 {
        core::hint::spin_loop();
    }
    for id in peers.iter().chain([&writer.id]) {
        let (code, output) = scene.result(id);
        assert_eq!(code, 0);
        let expected = if id == &writer.id { b"pendingchecked\n".as_slice() } else { &control.bytes };
        assert_eq!(scene.svc.objects.read(&output, None).unwrap().data.bytes, expected);
    }
    drop(held);
    assert_eq!(scene.run("/probe".into(), &["probe"]).bytes, control.bytes);
    scene.line(&format!("sessions=32 ENOMEM=1 peers_checked=31 recovered=1 cpus={cpus} free_pages={} reserve_pages={} page_bytes={} free_after_exit={} stdout_retry=ok",
        before.free_pages, kernel_reserve_pages(), before.page_bytes, after_exit.free_pages));
    scene.done();
}
