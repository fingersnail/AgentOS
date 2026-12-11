use std::{env, fmt::Write, fs, path::PathBuf, process::Command};

fn build(program: &str, args: &[&str], out: &std::path::Path) -> Vec<u8> {
    let result = Command::new(program)
        .args(args)
        .current_dir(out)
        .output()
        .unwrap_or_else(|error| panic!("{program}: {error}"));
    assert!(
        result.status.success(),
        "{program}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    result.stdout
}

fn main() {
    println!("cargo:rerun-if-changed=src/domain/samples.S");
    if env::var("CARGO_CFG_TARGET_OS").unwrap() != "none" {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let src =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("src/domain/samples.S");
    // Resolve intra-image relocations before extracting the immutable ring-3 image.
    build(
        "as",
        &["--64", "-o", "domain.o", src.to_str().unwrap()],
        &out,
    );
    build(
        "ld",
        &[
            "-m",
            "elf_x86_64",
            "--section-start=.rodata=0",
            "-e",
            "domain_sample_start",
            "-o",
            "domain.elf",
            "domain.o",
        ],
        &out,
    );
    build(
        "objcopy",
        &["-O", "binary", "-j", ".rodata", "domain.elf", "domain.bin"],
        &out,
    );
    let symbols = build("nm", &["-g", "--defined-only", "domain.elf"], &out);
    let size = fs::metadata(out.join("domain.bin")).unwrap().len();
    let mut offsets = String::new();
    for line in std::str::from_utf8(&symbols).unwrap().lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        let [address, "R", name] = fields.as_slice() else {
            continue;
        };
        if !name.starts_with("domain_") {
            continue;
        }
        let offset = u64::from_str_radix(address, 16).unwrap();
        assert!(offset <= size);
        match *name {
            "domain_sample_end" => assert_eq!(offset, size),
            "domain_sample_start" => assert_eq!(offset, 0),
            _ => {}
        }
        if *name != "domain_sample_end" {
            writeln!(
                offsets,
                "pub(crate) const {}: usize = {offset};",
                name.to_uppercase()
            )
            .unwrap();
        }
    }
    fs::write(out.join("domain_offsets.rs"), offsets).unwrap();
}
