use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=crypto-simd");
    if env::var("TARGET").as_deref() != Ok("x86_64-unknown-none") {
        return;
    }
    // Keep the kernel's soft-float ABI. The freestanding primitive has a SysV
    // SSE2 ABI and only exchanges integer lengths and pointers with the kernel.
    // Rebuild core too so no code in the archive uses a red zone below RSP.
    let target = "x86_64-unknown-linux-gnu";
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("crypto");
    let status = Command::new(env::var_os("CARGO").unwrap())
        .current_dir("crypto-simd")
        .args(["build", "--release", "--locked", "-j", "1", "-Zbuild-std=core,compiler_builtins", "--target", target, "--target-dir"])
        .arg(&out)
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("CARGO_MAKEFLAGS")
        .env("RUSTFLAGS", "-Cno-redzone=yes -Crelocation-model=static -Ctarget-cpu=x86-64 -Ctarget-feature=+aes,+pclmulqdq")
        .status().expect("build freestanding crypto primitives");
    assert!(status.success(), "freestanding crypto build failed");
    // A Rust staticlib contains its own core, compiler builtins and panic handler.
    // Retain each primitive's reachable code and export its C entry.
    let library = out.join(target).join("release/libkernel_aes_gcm.a");
    let object = out.join("aes-gcm.o");
    let archive = out.join("libkernel_crypto.a");
    let exports = [
        "kernel_gcm_size",
        "kernel_gcm_alignment",
        "kernel_gcm_init",
        "kernel_gcm_record",
        "kernel_gcm_drop",
        "kernel_sha256_compress",
    ];
    let mut ld = Command::new("ld");
    ld.args(["-r", "--gc-sections"]);
    let mut objcopy = Command::new("objcopy");
    for symbol in exports {
        ld.args(["-u", symbol]);
        objcopy.arg(format!("--keep-global-symbol={symbol}"));
    }
    run(ld.arg("-o").arg(&object).arg(library));
    run(objcopy.arg(&object));
    run(Command::new("ar").arg("crs").arg(&archive).arg(&object));
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=kernel_crypto");
}

fn run(command: &mut Command) {
    let status = command.status().expect("run native archive tool");
    assert!(status.success(), "{command:?} failed with {status}");
}
