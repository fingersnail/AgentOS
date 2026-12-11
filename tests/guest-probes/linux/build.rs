use std::{env, path::PathBuf, process::Command};

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    for program in ["pty", "null-device", "closed-paths", "csv", "wait-any", "mapped"] {
        let source = format!("fixtures/{program}.c");
        println!("cargo:rerun-if-changed={source}");
        assert!(Command::new("cc").args(["-static", "-Os", "-s", &source, "-o"])
            .arg(out.join(program)).status().unwrap().success());
    }
    for name in ["memory-admission", "redirect-stdin"] {
        let source = format!("fixtures/{name}.S");
        println!("cargo:rerun-if-changed={source}");
        assert!(Command::new("cc").args(["-nostdlib", "-static", "-Wl,--build-id=none", &source, "-o"])
            .arg(out.join(name)).status().unwrap().success());
    }
    let source = "../../../components/linux/fixtures/hello.S";
    println!("cargo:rerun-if-changed={source}");
    let object = out.join("hello.o");
    assert!(Command::new("as").args(["--64", source, "-o"]).arg(&object).status().unwrap().success());
    for (name, flags) in [("hello", &["-static"][..]), ("hello-pie", &["-pie", "--no-dynamic-linker"][..])] {
        assert!(Command::new("ld").args(flags).arg("-o").arg(out.join(name)).arg(&object).status().unwrap().success());
    }
    println!("cargo:rerun-if-changed=/usr/bin/busybox");
}
