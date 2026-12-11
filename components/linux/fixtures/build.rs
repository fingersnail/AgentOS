use super::run;
use std::path::Path;

pub(super) fn build(root: &Path) {
    let dir = root.join("fixtures");
    println!("cargo:rerun-if-changed=fixtures");
    run(
        "as",
        &[
            "--64",
            dir.join("hello.S").to_str().unwrap(),
            "-o",
            "hello.o",
        ],
    );
    run("ld", &["-static", "-o", "hello", "hello.o"]);
    run(
        "ld",
        &["-pie", "--no-dynamic-linker", "-o", "hello-pie", "hello.o"],
    );
}
