//! In the guest-probes workspace, run `cargo test --release -p stream-scenarios --test translation_timing -- --ignored --nocapture`.

use std::{hint::black_box, time::Instant};
use stream::{translate, verify};

fn measure(name: &str, source: &str) {
    let verified = verify(source, &[]).unwrap();
    let instructions = verified.instructions().len();
    let bytes = translate(&verified).unwrap().bytes().len();
    let repetitions = 1024;
    let mut batches = Vec::new();
    for _ in 0..7 {
        let start = Instant::now();
        for _ in 0..repetitions {
            black_box(translate(black_box(&verified)).unwrap());
        }
        batches.push(start.elapsed().as_nanos() as f64 / f64::from(repetitions));
    }
    batches.sort_by(f64::total_cmp);
    let median = batches[3];
    println!(
        "{name:18} {instructions:4} {bytes:6} {median:10.1} {:9.1}",
        median / instructions as f64
    );
}

#[test]
#[ignore = "release-mode timing on the measurement host"]
fn translation_timing() {
    println!("case                 ISA  bytes  ns/fragment    ns/ISA");
    let fragment = |body: &str| format!(".entry e\n.exit end\ne:\n{body}\nexit end");
    for (case, instruction) in [
        ("mov-imm", "mov r8,421"),
        ("mov-reg", "mov r9,r8"),
        ("load-const", "mov r9,[a+8]"),
        ("load-index", "mov r9,[a+r8]"),
        ("store-const", "mov [a+8],r9"),
        ("store-index", "mov [a+r8],r9"),
        ("add", "add r8,r9"),
        ("sub", "sub r8,r9"),
        ("imul", "imul r8,r9"),
        ("and", "and r8,r9"),
        ("or", "or r8,r9"),
        ("xor", "xor r8,r9"),
        ("div", "div r8,r9"),
        ("movsd-load", "movsd xmm1,[a+0]"),
        ("movsd-store", "movsd [a+0],xmm2"),
        ("addsd", "addsd xmm1,xmm2"),
        ("subsd", "subsd xmm1,xmm2"),
        ("mulsd", "mulsd xmm1,xmm2"),
        ("divsd", "divsd xmm1,xmm2"),
        ("movdqu-reg", "movdqu xmm1,xmm2"),
        ("movdqu-load", "movdqu xmm1,[a+0]"),
        ("movdqu-store", "movdqu [a+0],xmm2"),
        ("paddq", "paddq xmm1,xmm2"),
        ("pxor", "pxor xmm1,xmm2"),
        ("xadd", "xadd [a+r8],r9"),
        ("xchg", "xchg [a+0],r9"),
        ("cmp", "cmp r8,r9"),
        ("jmp-forward", "jmp dest\ndest:"),
        ("exit", ""),
    ] {
        measure(case, &fragment(instruction));
    }
    for branch in ["je", "jne", "jb", "jae", "jl", "jge"] {
        measure(branch, &fragment(&format!("cmp r8,r9\n{branch} e")));
    }
    measure(
        "call.edge",
        ".entry e\n.exit child\n.exit next\ne:\ncall.edge child,next",
    );
    measure("ret", ".entry e\ne:\nret");
    measure(
        "call-interface",
        ".entry e\n.interface f (u64)->(i64)\ne:\ncall f (r9)->(r10)\nret",
    );
    measure(
        "count-loop",
        &fragment(
            "mov r8,[a+0]\nmov r9,1\nmov r10,3\nloop:\nadd r8,r9\ncmp r8,r10\njb loop\nmov [a+0],r8",
        ),
    );
    measure("128-adds", &fragment(&"add r10,r11\n".repeat(128)));
}
