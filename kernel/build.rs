#![forbid(unsafe_code)]

fn main() {
    println!("cargo:rerun-if-changed=../base/kernel.ld");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("none") {
        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        println!("cargo:rustc-link-arg-bin=agent-kernel=-T{dir}/../base/kernel.ld");
        println!("cargo:rustc-link-arg-bin=agent-kernel=--no-pie");
        // Keep link-time relocation records for EFI placement. Multiboot
        // still enters the fully linked fixed-address image directly.
        println!("cargo:rustc-link-arg-bin=agent-kernel=--emit-relocs");
        println!("cargo:rustc-link-arg-bin=agent-kernel=--no-relax");
    }
}
