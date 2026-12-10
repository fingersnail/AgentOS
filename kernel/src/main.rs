#![forbid(unsafe_code)]
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(target_os = "none")]
agent_base::kernel_entry!(agent_kernel::run);

#[cfg(target_os = "none")]
fn random(bytes: &mut [u8]) -> Result<(), getrandom::Error> {
    use agent_base::{entropy::HardwareEntropy, platform::Entropy};
    HardwareEntropy
        .fill(bytes)
        .map_err(|_| getrandom::Error::UNSUPPORTED)
}

#[cfg(target_os = "none")]
getrandom::register_custom_getrandom!(random);

#[cfg(not(target_os = "none"))]
fn main() {}
