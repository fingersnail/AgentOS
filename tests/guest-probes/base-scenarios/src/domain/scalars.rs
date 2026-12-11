use crate::domain_fixture::{DATA, new_space, symbols, task};
use agent_assembly::Registry;
use agent_base::{apic::LocalCpu, machine, smp};
use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use iface_domain::{
    Execution, Exit, PAGE_SIZE, Protection, RegionMode, RegionPageAllocator, Registers, ScalarGuard,
};
use iface_measure::Measurements;
use iface_platform::Carriers;

fn next(user: &mut dyn Execution, calls: &[(u64, u64)], guards: &[ScalarGuard<'_>]) -> Exit {
    loop {
        let exit = user.run_with_scalar_returns(calls, guards).unwrap();
        if exit != Exit::Preempted {
            return exit;
        }
    }
}

fn slow(exit: Exit, wanted: u64, first_arg: u64) {
    let Exit::Syscall { number, args } = exit else {
        panic!("unexpected exit {exit:?}")
    };
    assert_eq!((number, args[0]), (wanted, first_arg));
}

pub(super) fn run(registry: &Registry) {
    let space = new_space(registry);
    let regs = Registers {
        r12: 39,
        r13: 186,
        r15: 0x1234_5678,
        ..Registers::default()
    };
    let mut user = task(&space, symbols::DOMAIN_SAMPLE_SCALARS, regs);
    let start = user.registers();
    let pending = Arc::new(AtomicU64::new(0));
    let group = AtomicI32::new(i32::MIN);
    let guards = [
        ScalarGuard::U64(&pending, 0),
        ScalarGuard::I32(&group, i32::MIN),
    ];
    let calls = [(39, 17), (186, 23)];
    slow(next(&mut *user, &calls[..1], &guards), 186, 17);
    user.set_registers(start).unwrap();
    slow(super::event(&mut *user), 39, 0);
    user.set_registers(start).unwrap();
    slow(next(&mut *user, &[(39, 99)], &guards), 186, 99);

    let measure = registry.require::<Arc<dyn Measurements>>();
    measure.enable(true);
    user.set_registers(start).unwrap();
    slow(next(&mut *user, &calls, &guards), 39, 0);
    measure.enable(false);
    group.store(0, Ordering::Release);
    user.set_registers(start).unwrap();
    slow(next(&mut *user, &calls, &guards), 39, 0);
    group.store(i32::MIN, Ordering::Release);

    // A second CPU publishes a signal after observing the first scalar reply
    // in ring 3. The same grant is still installed when the second call traps.
    let page = registry.require::<Arc<dyn RegionPageAllocator>>().zeroed();
    space
        .map_region(
            DATA,
            PAGE_SIZE,
            Protection::ReadWrite,
            RegionMode::Shared,
            core::slice::from_ref(&page),
        )
        .unwrap();
    let other = (smp::current() + 1) % smp::count();
    assert_ne!(other, smp::current());
    let signal = pending.clone();
    LocalCpu
        .dispatch(
            other,
            Box::new(move || {
                while page.0[0].load(Ordering::Acquire) == 0 {
                    core::hint::spin_loop();
                }
                signal.store(1 << 50, Ordering::Release);
                page.0[1].store(1, Ordering::Release);
            }),
        )
        .unwrap();
    user.set_registers(Registers { r14: DATA, ..start })
        .unwrap();
    slow(next(&mut *user, &calls, &guards), 186, 17);
    pending.store(0, Ordering::Release);
    user.set_registers(start).unwrap();
    assert_eq!(
        next(&mut *user, &calls, &guards),
        Exit::Finished { status: 23 }
    );
    machine::print(format_args!(
        "domain-scalar-returns: hit miss replace revoke measurement remote-signal group-exit simd ok\n"
    ));
}
