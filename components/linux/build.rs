#[cfg(feature = "elf-fixtures")]
#[path = "fixtures/build.rs"]
mod fixtures;

use std::{env, path::PathBuf, process::Command};

fn run(tool: &str, args: &[&str]) {
    let dir = env::var("OUT_DIR").unwrap();
    assert!(
        Command::new(tool)
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap()
            .success(),
        "{tool} {args:?}"
    );
}
fn main() {
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let vdso = root.join("src/vdso");
    println!("cargo:rerun-if-changed=src/vdso");
    run(
        "as",
        &[
            "--64",
            "-o",
            "vdso.o",
            vdso.join("time.S").to_str().unwrap(),
        ],
    );
    run(
        "ld",
        &[
            "-shared",
            "-s",
            "--soname=linux-vdso.so.1",
            "--hash-style=both",
            "-T",
            vdso.join("linux.lds").to_str().unwrap(),
            "--version-script",
            vdso.join("version.map").to_str().unwrap(),
            "-o",
            "linux-vdso.so.1",
            "vdso.o",
        ],
    );
    #[cfg(feature = "elf-fixtures")]
    fixtures::build(&root);
}
