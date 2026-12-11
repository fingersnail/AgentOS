fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("none") {
        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        println!("cargo:rerun-if-changed=../../base/kernel.ld");
        println!("cargo:rustc-link-arg-bin=agent-probe-kernel=-T{dir}/../../base/kernel.ld");
        for flag in ["--no-pie", "--emit-relocs", "--no-relax"] {
            println!("cargo:rustc-link-arg-bin=agent-probe-kernel={flag}");
        }
    }
}
