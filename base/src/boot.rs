use crate::{machine, memory, traps};
use core::arch::global_asm;

global_asm!(include_str!("boot.S"), options(att_syntax));

unsafe extern "Rust" {
    fn agent_kernel_entry(scenario: &str) -> !;
}

/// Export a type-checked assembly entry. Linkage and privileged bootstrap live
/// in layer zero. The kernel supplies an ordinary safe function.
#[macro_export]
macro_rules! kernel_entry {
    ($run:path) => {
        #[unsafe(export_name = "agent_kernel_entry")]
        pub fn __kernel_entry(scenario: &str) -> ! {
            $run(scenario)
        }
    };
}

#[derive(Clone, Copy)]
pub(crate) enum Source {
    Multiboot(usize),
    Efi(&'static crate::handoff::BootHandoff),
}

static EFI: crate::sync::InstallSlot<&'static crate::handoff::BootHandoff> =
    crate::sync::InstallSlot::new();

pub(crate) fn efi() -> Option<&'static crate::handoff::BootHandoff> {
    EFI.get_ref().copied()
}

#[unsafe(no_mangle)]
extern "C" fn base_multiboot(magic: u32, mbi: usize) -> ! {
    assert_eq!(magic, 0x2badb002, "Multiboot handoff");
    base_boot(Source::Multiboot(mbi))
}

#[unsafe(no_mangle)]
unsafe extern "sysv64" fn base_efi(address: *const crate::handoff::BootHandoff) -> ! {
    let handoff = unsafe { &*address };
    assert_eq!(handoff.magic, crate::handoff::MAGIC);
    assert!(handoff.file_count <= handoff.files.len());
    assert!(EFI.install(handoff));
    base_boot(Source::Efi(handoff))
}

fn base_boot(source: Source) -> ! {
    machine::init_console();
    let mut cmdline = [0u8; 1024];
    unsafe {
        traps::install();
    }
    unsafe {
        crate::acpi::discover(source);
    }
    let len = unsafe { memory::init(source, &mut cmdline) };
    let line = core::str::from_utf8(&cmdline[..len]).expect("boot command line UTF-8");
    if line.split_ascii_whitespace().any(|arg| arg == "qemu-test") {
        machine::enable_debug_exit();
        crate::fw_cfg::probe();
    }
    crate::smp::topology();
    unsafe {
        crate::domain::init_cpu();
        crate::apic::init();
        crate::entropy::init();
        crate::ioapic::init();
        machine::enable_buffered_console();
        crate::smp::start();
    }
    crate::apic::start_observers();
    use iface_platform::BootConfig;
    let settings = efi().map(|h| h.settings());
    let scenario = settings
        .as_ref()
        .and_then(|config| config.get("SCENARIO"))
        .or_else(|| {
            line.split_ascii_whitespace()
                .find_map(|arg| arg.strip_prefix("scenario="))
        })
        .unwrap_or("boot");
    machine::print(format_args!("agent-os: x86_64 scenario={scenario}\n"));
    unsafe { agent_kernel_entry(scenario) }
}
