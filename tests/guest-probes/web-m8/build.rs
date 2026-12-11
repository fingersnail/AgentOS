use std::{env, path::PathBuf, process::Command};

fn main() {
    for name in ["getpid", "file-read", "fork"] {
        println!("cargo:rerun-if-changed={name}.c");
        if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("none") {
            let elf = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join(name);
            assert!(
                Command::new("cc")
                    .args(["-O2", "-static", "-s"])
                    .arg(format!("{name}.c"))
                    .arg("-o")
                    .arg(elf)
                    .status()
                    .expect("compile Linux benchmark fixture")
                    .success()
            );
        }
    }
}
