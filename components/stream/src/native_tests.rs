//! Host execution builds a separate RX ELF with named, direct entry calls.
//! This exercises the real stencils without executable mappings in the test process.

use crate::*;
use alloc::{format, string::String, sync::Arc, vec, vec::Vec};
use iface_environment::{Binding, Target};
use iface_kernel::Value;
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "agent-os-stream-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create test directory: {e}"),
            }
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn command(path: &Path, program: &str, args: &[&str]) -> Output {
    let output = Command::new(program)
        .args(args)
        .current_dir(path)
        .output()
        .unwrap_or_else(|e| panic!("{program}: {e}"));
    assert!(
        output.status.success(),
        "{program}: {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

pub(crate) fn enter(
    image: &NativeImage,
    pc: u32,
    frame: NativeFrame,
    views: &[MemoryView],
    arena: &[u8],
    poll: bool,
) -> (NativeStop, NativeFrame, Vec<u8>) {
    run_image(image, pc, frame, views, arena, poll, None)
}

fn run_image(
    image: &NativeImage,
    pc: u32,
    frame: NativeFrame,
    views: &[MemoryView],
    arena: &[u8],
    poll: bool,
    pages: Option<&[(usize, bool)]>,
) -> (NativeStop, NativeFrame, Vec<u8>) {
    let entry = image.entry_offset(pc).expect("verified resume point");
    assert_eq!(views.len(), image.view_count());
    let scratch = Scratch::new();
    let dir = &scratch.0;
    fs::write(dir.join("fragment.bin"), image.bytes()).unwrap();
    let mut payload = vec![0; 8]; // return word immediately before frame and arena
    for word in frame.words {
        payload.extend_from_slice(&word.to_le_bytes());
    }
    for xmm in frame.vectors {
        payload.extend_from_slice(&xmm);
    }
    payload.extend_from_slice(arena);
    fs::write(dir.join("payload.bin"), &payload).unwrap();
    let mut descriptors = String::new();
    let mut origins = String::new();
    let mut fast = std::collections::BTreeMap::new();
    if let Some(table) = pages {
        // Use the same admission checks as the kernel. The assembler relocates
        // the admitted addresses into the fixture's noncontiguous page arena.
        use iface_stream::View;
        use iface_stream::pages::{PagedInvocation, PrivatePages, SHARED_CONSTANT};
        let bytes = iface_object::RegionPages::from_bytes(arena);
        let published = [iface_object::RegionPages::from_pages(
            table.len() * 4096,
            table
                .iter()
                .map(|&(i, _)| bytes.pages()[i].clone())
                .collect(),
        )
        .unwrap()];
        let mut private = [PrivatePages::new()];
        for (i, &(_, writable)) in table.iter().enumerate() {
            if writable {
                private[0].insert(i, published[0].copy_for_write(i).unwrap());
            }
        }
        let bound: Vec<_> = views
            .iter()
            .map(|v| match v {
                MemoryView::Open => View::Open,
                MemoryView::OutOfBounds => View::Bounds,
                MemoryView::Bound { region, .. } => View::Region {
                    buffer: 0,
                    offset: region.offset as usize,
                    length: region.length as usize,
                },
            })
            .collect();
        let mut invocation = PagedInvocation::new(&published, &mut private, &bound).unwrap();
        invocation.bind_constants(image.constant_pages());
        let desc = invocation.descriptors();
        for group in image.constant_pages().iter() {
            let anchor = group.0[0];
            if desc[anchor.index].length >= SHARED_CONSTANT {
                fast.insert(
                    anchor.index,
                    (anchor.displacement, desc[anchor.index].length),
                );
            }
        }
    }
    for (i, view) in views.iter().enumerate() {
        if pages.is_some() {
            let origin = match view {
                MemoryView::Bound { region, .. } => region.offset,
                _ => 0,
            };
            origins.push_str(&format!(".quad {origin},0\n"));
        }
        match view {
            MemoryView::Open => descriptors.push_str(".quad 0,0\n"),
            MemoryView::OutOfBounds => descriptors.push_str(".quad 0,1\n"),
            MemoryView::Bound { region, .. } => {
                if let Some(table) = pages {
                    assert!(region.offset + region.length <= (table.len() * 4096) as u64);
                    let length = region.length | (1 << 63);
                    if let Some(&(displacement, tag)) = fast.get(&i) {
                        let origin = region.offset as usize;
                        let start = table[origin / 4096].0 * 4096 + origin % 4096;
                        descriptors
                            .push_str(&format!(".quad arena+{start}-{displacement},{tag}\n"));
                    } else {
                        descriptors.push_str(&format!(".quad page_table,{length}\n"));
                    }
                    continue;
                }
                assert!(region.offset + region.length <= arena.len() as u64);
                descriptors.push_str(&format!(
                    ".quad arena+{},{}\n",
                    region.offset, region.length
                ));
            }
        }
    }
    if image.is_linked() {
        let length = core::mem::size_of::<iface_stream::LinkTrace>();
        assert_eq!(arena.len(), length + 16);
        descriptors.push_str(&format!(
            ".quad arena,1\n.quad arena+8,1\n.quad arena+16,{length}\n"
        ));
    }
    descriptors.push_str(&origins);
    if let Some(table) = pages {
        descriptors.push_str("page_table:\n");
        for &(index, private) in table {
            assert!((index + 1) * 4096 <= arena.len());
            let entry = index * 4096 + usize::from(private);
            descriptors.push_str(&format!(".quad arena+{entry}\n"));
        }
    }
    // Linux supplies the process address space and SSE2 state. The linker
    // separates writable data from text; only the validated numeric stub offset
    // and checked fixture lengths enter this assembly.
    let wrapper = format!(
        r#"
.text
.global _start
_start:
    lea boundary(%rip),%rdi
    lea descriptors(%rip),%rsi
    lea poll(%rip),%rdx
    call fragment+{entry}
    mov %rax,result(%rip)
    mov $1,%edi
    lea result(%rip),%rsi
    mov ${length},%edx
1:
    mov $1,%eax
    syscall
    cmp $-4,%rax
    je 1b
    test %rax,%rax
    jle 2f
    add %rax,%rsi
    sub %rax,%rdx
    jnz 1b
2:
    mov $60,%eax
    xor %edi,%edi
    syscall
fragment:
    .incbin "fragment.bin"
.data
    .balign 16
result:
    .incbin "payload.bin"
.set boundary,result+8
.set arena,boundary+{frame_size}
poll:
    .byte {poll_byte}
    .balign 8
descriptors:
{descriptors}
.section .note.GNU-stack,"",@progbits
"#,
        frame_size = core::mem::size_of::<NativeFrame>(),
        length = payload.len(),
        poll_byte = u8::from(poll)
    );
    fs::write(dir.join("runner.s"), wrapper).unwrap();
    command(dir, "as", &["--64", "-o", "runner.o", "runner.s"]);
    command(
        dir,
        "ld",
        &["-z", "separate-code", "-o", "runner", "runner.o"],
    );
    let bytes = command(dir, "timeout", &["5s", "./runner"]).stdout;
    assert_eq!(bytes.len(), payload.len());
    let stop = NativeStop::decode(u64::from_le_bytes(bytes[..8].try_into().unwrap())).unwrap();
    let mut result = NativeFrame::default();
    for (i, register) in result.words.iter_mut().enumerate() {
        *register = u64::from_le_bytes(bytes[8 + i * 8..16 + i * 8].try_into().unwrap());
    }
    for (i, xmm) in result.vectors.iter_mut().enumerate() {
        xmm.copy_from_slice(&bytes[72 + i * 16..88 + i * 16]);
    }
    (stop, result, bytes[8 + core::mem::size_of::<NativeFrame>()..].into())
}

fn compiled(body: &str, bindings: &[Binding]) -> (VerifiedFragment, NativeImage, Vec<MemoryView>) {
    let f = verify(
        &format!(".entry e\n.exit done\ne:\n{body}\nexit done"),
        bindings,
    )
    .unwrap();
    let image = translate(&f).unwrap();
    let views = f.execution_bindings(bindings).unwrap().views;
    (f, image, views)
}

fn word(bytes: &[u8], start: usize) -> u64 {
    u64::from_le_bytes(bytes[start..start + 8].try_into().unwrap())
}

#[test]
fn linked_edges_keep_registers_and_stop_at_a_timer_or_changed_revision() {
    use crate::x86::{link_images, translate_tracked};
    use alloc::collections::BTreeMap;

    let (first, _, _) = compiled("mov r9,3\npaddq xmm1,xmm0", &[]);
    let (second, _, _) = compiled("add r8,r9\npaddq xmm1,xmm0", &[]);
    let a = translate_tracked(&first).unwrap();
    let b = translate_tracked(&second).unwrap();
    let routes = BTreeMap::from([((0, 0), 1)]);
    let linked = link_images(&[&a, &b], &routes).unwrap();
    let mut frame = NativeFrame::default();
    frame.words[0] = 17;
    frame.vectors[0][0] = 2;
    for (flow, env, timer, crosses) in [
        (1u64, 1u64, false, true),
        (2, 1, false, false),
        (1, 2, false, false),
        (1, 1, true, false),
    ] {
        let mut trace = vec![0; 16 + core::mem::size_of::<iface_stream::LinkTrace>()];
        trace[..8].copy_from_slice(&flow.to_le_bytes());
        trace[8..16].copy_from_slice(&env.to_le_bytes());
        let (stop, result, trace) = enter(&linked, 0, frame, &[], &trace, timer);
        assert_eq!(stop, NativeStop::ExitAt(2));
        assert_eq!(word(&trace, 16), u64::from(crosses));
        assert_eq!(result.words[..2], [if crosses { 20 } else { 17 }, 3]);
        assert_eq!(result.vectors[1][0], if crosses { 4 } else { 2 });
        if crosses {
            assert_eq!(word(&trace, 24), 1u64 << 32);
        }
    }
}

#[test]
fn interpreter_fused_branches_keep_isa_targets_and_exact_yield_budget() {
    use crate::interpret::Interpreter;
    use iface_stream::NativeExecutor;

    let (proof, _, _) = compiled(
        "mov r10,1\nloop:\nadd r8,r10\nmov r9,0\ncmp r10,r9\njne loop",
        &[],
    );
    let interpreter = Interpreter::new(Arc::new(proof));
    let mut frame = NativeFrame::default();
    assert_eq!(
        interpreter.enter(0, &mut frame, &mut [], &[]).unwrap(),
        NativeStop::Yield(1)
    );
    assert_eq!(frame.words[0], 2048);

    // An incoming edge may skip the immediate and begin at its comparison.
    frame.words[1] = frame.words[2];
    assert_eq!(
        interpreter.enter(3, &mut frame, &mut [], &[]).unwrap(),
        NativeStop::ExitAt(5)
    );
    assert_eq!(frame.words[0], 2048);
}

#[test]
fn interpreter_and_native_agree_after_a_write_and_an_open_region_retry() {
    use crate::interpret::Interpreter;
    use iface_stream::{NativeExecutor, View};

    let (proof, image, native_views) = compiled(
        "mov r8,5\nmov [data+0],r8\nmovsd xmm0,[data+8]\naddsd xmm0,xmm0\n\
         movsd [data+8],xmm0\nmov r9,8\nmov r10,[data+r9]\nxor r10,r8",
        &[crate::tests::region("data", 1, 16)],
    );
    let range = |offset, length| View::Region {
        buffer: 0,
        offset,
        length,
    };
    let mut views = [range(0, 8), View::Open, range(8, 8), range(0, 16)];
    let mut bytes = [0; 16];
    bytes[8..].copy_from_slice(&1.5f64.to_le_bytes());
    let (expected, registers, output) = enter(
        &image,
        0,
        NativeFrame::default(),
        &native_views,
        &bytes,
        false,
    );
    let interpreter_exit = Arc::new(proof);
    let interpreter = Interpreter::new(interpreter_exit.clone());
    let mut frame = NativeFrame::default();
    let mut run = |pc, views: &[View]| {
        interpreter
            .enter(pc, &mut frame, &mut [&mut bytes], views)
            .unwrap()
    };
    assert_eq!(run(0, &views), NativeStop::Written(1));
    assert_eq!(run(2, &views), NativeStop::OpenRegion(2));
    views[1] = range(8, 8);
    assert_eq!(run(2, &views), NativeStop::Written(4));
    let exit = run(5, &views);
    assert_eq!(exit, NativeStop::ExitAt(8));
    assert_eq!(
        interpreter_exit.transfer(exit, &mut Vec::new()),
        interpreter_exit.transfer(expected, &mut Vec::new())
    );
    assert_eq!(frame, registers);
    assert_eq!(bytes.as_slice(), output);
}

#[test]
fn flat_stores_resume_at_the_following_instruction_across_a_yield() {
    let (proof, _, mut views) = compiled(
        "mov r9,1\nmov r10,3\nloop:\nmov [data+0],r8\nadd r8,r9\ncmp r8,r10\njb loop\nmov [other+0],r8",
        &[
            crate::tests::region("data", 1, 8),
            crate::tests::region("other", 2, 8),
        ],
    );
    let image = crate::x86::translate_tracked(&proof).unwrap();
    let (first, frame, bytes) = enter(&image, 0, NativeFrame::default(), &views, &[0; 16], false);
    assert_eq!(first, NativeStop::Written(2)); // same-value store
    let (yielded, resumed, prefix) = enter(&image, 3, frame, &views, &bytes, true);
    assert_eq!(yielded, NativeStop::Yield(2));
    assert_eq!(resumed.words[0], 1);
    let (written, frame, bytes) = enter(&image, 2, resumed, &views, &prefix, false);
    assert_eq!((written, frame.words[0]), (NativeStop::Written(2), 1));
    views[1] = MemoryView::Open;
    let (written, frame, bytes) = enter(&image, 3, frame, &views, &bytes, false);
    assert_eq!((written, frame.words[0]), (NativeStop::Written(2), 2));
    let (fault, last, prior) = enter(&image, 3, frame, &views, &bytes, false);
    assert_eq!(fault, NativeStop::OpenRegion(6));
    assert_eq!(last.words[0], 3);
    assert_eq!(word(&prior, 0), 2);
}

#[test]
fn flat_stores_report_same_value_writes_on_both_sides_of_a_page_boundary() {
    // The second eight-byte store stays on page zero. The third crosses
    // into page one and must report its write even with identical bytes.
    let (proof, _, views) = compiled(
        "mov r8,4076\nmov r9,8\nmov r10,4100\nloop:\nmov [data+r8],r11\nadd r8,r9\ncmp r8,r10\njb loop",
        &[crate::tests::region("data", 1, 4100)],
    );
    let image = crate::x86::translate_tracked(&proof).unwrap();
    let mut frame = NativeFrame::default();
    let mut bytes = vec![0; 4100];
    let mut pc = 0;
    for offset in [4076, 4084, 4092] {
        let stop;
        (stop, frame, bytes) = enter(&image, pc, frame, &views, &bytes, false);
        assert_eq!((stop, frame.words[0]), (NativeStop::Written(3), offset));
        pc = 4;
    }
}

#[test]
fn indexed_loads_preserve_distinct_subregions_and_the_base_across_division() {
    let (proof, _, mut views) = compiled(
        "mov r8,0\nmov r9,[data+r8]\nmov r10,22\ndiv r10,2\nmov r11,[data+r8]",
        &[crate::tests::region("data", 1, 24)],
    );
    let image = crate::x86::translate_tracked(&proof).unwrap();
    let bytes: Vec<_> = [5_u64, 13, 19].into_iter().flat_map(u64::to_le_bytes).collect();
    for second_offset in [0, 8] {
        let MemoryView::Bound { region, .. } = &mut views[1] else { panic!() };
        region.offset = second_offset;
        region.length = 16;
        let MemoryView::Bound { region, .. } = &mut views[0] else { panic!() };
        region.length = 16;
        let (_, frame, _) = enter(&image, 0, NativeFrame::default(), &views, &bytes, false);
        assert_eq!(frame.words[1], 5);
        assert_eq!(frame.words[2], 11);
        assert_eq!(frame.words[3], if second_offset == 0 { 5 } else { 13 });
    }
}

#[test]
fn tracked_atomic_exchange_reports_the_address_before_replacing_the_register() {
    let (proof, _, views) = compiled(
        "mov r8,16\nxchg [data+r8],r8",
        &[crate::tests::region("data", 1, 32)],
    );
    let image = crate::x86::translate_tracked(&proof).unwrap();
    let (before, frame, body) = enter(&image, 0, NativeFrame::default(), &views, &[0; 32], false);
    assert_eq!(before, NativeStop::WriteAddress(1));
    assert_eq!(frame.words[0], 16);
    let (after, frame, body) = enter(
        &image,
        crate::native::ADDRESS_ENTRY | 1,
        frame,
        &views,
        &body,
        false,
    );
    assert_eq!(after, NativeStop::Written(1));
    assert_eq!(frame.words[0], 0);
    assert_eq!(&body[16..24], &16u64.to_le_bytes());
}

#[test]
fn paged_stores_share_one_admission_and_exchange_uses_the_original_offset() {
    let (proof, _, views) = compiled(
        "mov r8,16\nxchg [data+r8],r8\nmov [data+24],r8\nmov [data+32],r8",
        &[crate::tests::region("data", 1, 64)],
    );
    let image = crate::x86::translate_tracked(&proof).unwrap();
    let mut original = vec![0; 4096];
    original[16..24].copy_from_slice(&123u64.to_le_bytes());
    let (stop, frame, bytes) = run_image(
        &image,
        0,
        NativeFrame::default(),
        &views,
        &original,
        false,
        Some(&[(0, false)]),
    );
    assert_eq!(stop, NativeStop::PrivatePage(1));
    assert_eq!(frame.words[0], 16);
    assert_eq!(bytes, original);
    let (stop, frame, bytes) =
        run_image(&image, 1, frame, &views, &bytes, false, Some(&[(0, true)]));
    assert_eq!(stop, NativeStop::ExitAt(4));
    assert_eq!(
        (
            frame.words[0],
            word(&bytes, 16),
            word(&bytes, 24),
            word(&bytes, 32)
        ),
        (123, 16, 123, 123)
    );
}

#[test]
fn paged_vector_crosses_noncontiguous_pages_only_after_both_are_private() {
    let (proof, _, mut views) = compiled(
        "mov r8,4078\nmov r9,4086\nmovdqu xmm0,[data+r8]\nmovdqu [data+r9],xmm0",
        &[crate::tests::region("data", 1, 8192)],
    );
    for view in &mut views {
        let MemoryView::Bound { region, .. } = view else {
            panic!()
        };
        region.offset = 7;
        region.length -= 7;
    }
    let image = crate::x86::translate_tracked(&proof).unwrap();
    let pattern = core::array::from_fn::<_, 16, _>(|i| (i + 1) as u8);
    let mut original = vec![0; 3 * 4096];
    original[3 * 4096 - 11..].copy_from_slice(&pattern[..11]);
    original[..5].copy_from_slice(&pattern[11..]);
    let (stop, frame, bytes) = run_image(
        &image,
        0,
        NativeFrame::default(),
        &views,
        &original,
        false,
        Some(&[(2, true), (0, false)]),
    );
    assert_eq!(stop, NativeStop::PrivatePage(3));
    assert_eq!(frame.vectors[0], pattern);
    assert_eq!(bytes, original);
    let (stop, _, bytes) = run_image(
        &image,
        3,
        frame,
        &views,
        &bytes,
        false,
        Some(&[(2, true), (0, true)]),
    );
    assert_eq!(stop, NativeStop::ExitAt(4));
    original[3 * 4096 - 3..].copy_from_slice(&pattern[..3]);
    original[..13].copy_from_slice(&pattern[3..]);
    assert_eq!(bytes, original);
}

#[test]
fn real_integer_templates_and_frame_spills() {
    let (_, image, views) = compiled(
        "mov r11,0xfffffffffffffffb\nmov r10,3\nmov r9,r11\nimul r11,r10\n\
        add r11,r10\nsub r11,r10\ndiv r11,r10\nxor r10,r10\nor r10,r9\nmov r8,0xff\nand r10,r8\n\
        mov [data+0],r11\nmov r8,8\nmov [data+r8],r10\nmov r8,[data+r8]\ndiv r9,r9",
        &[crate::tests::region("data", 7, 16)],
    );
    let initial = NativeFrame {
        vectors: [[0x13; 16], [0xa5; 16], [0xab; 16], [0x5c; 16], [7; 16], [8; 16], [9; 16], [10; 16]],
        ..Default::default()
    };
    let (stop, frame, arena) = enter(&image, 0, initial, &views, &[0xcc; 16], false);
    let quotient = (u64::MAX - 14) / 3;
    assert_eq!(stop, NativeStop::Exit(0));
    assert_eq!(frame.words, [0xfb, 1, 0xfb, quotient, 0, 0, 0, 0]);
    assert_eq!(frame.vectors, initial.vectors);
    assert_eq!((word(&arena, 0), word(&arena, 8)), (quotient, 0xfb));
    assert_eq!(NativeFrame::from_boundary(&frame.boundary()), Some(frame));
}

#[test]
fn immediate_shifts_scaled_offsets_and_compare_exchange_execute_natively() {
    let binding = crate::tests::region("data", 0, 16);
    let proof = verify(include_str!("../test_support/isa-arithmetic.stream"), core::slice::from_ref(&binding)).unwrap();
    let image = translate(&proof).unwrap();
    let views = proof.execution_bindings(&[binding]).unwrap().views;
    let (stop, frame, data) = enter(&image, 0, NativeFrame::default(), &views, &[0; 16], false);
    assert!(matches!(stop, NativeStop::Return(_)));
    assert_eq!(frame.words[3], 268);
    assert_eq!(&frame.words[4..], &[1, 12, 48, 2]);
    assert_eq!(word(&frame.vectors[4], 0), 536);
    assert_eq!(word(&frame.vectors[4], 8), 382);
    assert_eq!((word(&data, 0), word(&data, 8)), (268, 191));
}

#[test]
fn signed_unsigned_and_equality_branches_use_cmp_flags() {
    let mut body = String::from("mov r10,0\nmov r11,1\n");
    for (bit, mnemonic) in ["je", "jne", "jb", "jae", "jl", "jge"].iter().enumerate() {
        body.push_str(&format!("cmp r8,r9\n{mnemonic} yes{bit}\njmp end{bit}\nyes{bit}:\nor r10,r11\nend{bit}:\nadd r11,r11\n"));
    }
    let (_, image, views) = compiled(&body, &[]);
    for (a, b) in [(3, 3), (u64::MAX, 1), (1, u64::MAX), (0, 1)] {
        let input = NativeFrame {
            words: [a, b, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        let conditions = [
            a == b,
            a != b,
            a < b,
            a >= b,
            (a as i64) < b as i64,
            (a as i64) >= b as i64,
        ];
        let expected = conditions
            .iter()
            .enumerate()
            .fold(0, |mask, (i, v)| mask | (u64::from(*v) << i));
        let (stop, frame, _) = enter(&image, 0, input, &views, &[], true);
        assert_eq!(stop, NativeStop::Exit(0));
        assert_eq!(frame.words[2], expected);
    }
}

#[test]
fn unaligned_vectors_scalar_floats_and_atomic_templates() {
    let body = "movdqu xmm0,[data+1]\nmovdqu xmm1,xmm0\npaddq xmm1,xmm0\npxor xmm1,xmm0\n\
        mov r8,17\nmovdqu [data+r8],xmm1\nmovsd xmm2,[data+33]\nmovsd xmm3,[data+41]\n\
        addsd xmm2,xmm3\nmulsd xmm2,xmm3\nsubsd xmm2,xmm3\ndivsd xmm2,xmm3\nmovsd [data+49],xmm2\n\
        mov r8,64\nmov r9,1\nxadd [data+r8],r9\nxchg [data+72],r9\naddsd xmm0,xmm3";
    let (_, image, views) = compiled(body, &[crate::tests::region("data", 5, 80)]);
    let mut arena = [0xa5; 80];
    for (offset, n) in [
        (1, u64::MAX),
        (9, 3),
        (33, 1.5f64.to_bits()),
        (41, 2f64.to_bits()),
        (64, 41),
        (72, 88),
    ] {
        arena[offset..offset + 8].copy_from_slice(&n.to_le_bytes());
    }
    let input = NativeFrame {
        vectors: [[0xff; 16]; 8],
        ..Default::default()
    };
    let (stop, frame, arena) = enter(&image, 0, input, &views, &arena, false);
    assert_eq!(stop, NativeStop::Exit(0));
    assert_eq!((word(&arena, 17), word(&arena, 25)), (1, 5));
    assert_eq!(word(&arena, 49), 2.5f64.to_bits());
    assert_eq!(
        (word(&arena, 64), word(&arena, 72), frame.words[1]),
        (42, 41, 88)
    );
    assert_eq!(word(&frame.vectors[0], 8), 3);
    assert_eq!(word(&frame.vectors[2], 8), 0);
    assert_eq!(&frame.vectors[1], &arena[17..33]);
    let scratch = Scratch::new();
    fs::write(scratch.0.join("fragment.bin"), image.bytes()).unwrap();
    let listing = String::from_utf8(
        command(
            &scratch.0,
            "objdump",
            &[
                "-D",
                "-b",
                "binary",
                "-m",
                "i386:x86-64",
                "-M",
                "intel",
                "fragment.bin",
            ],
        )
        .stdout,
    )
    .unwrap();
    for op in [
        "lock xadd",
        "xchg",
        "movdqu",
        "movsd",
        "paddq",
        "pxor",
        "addsd",
        "subsd",
        "mulsd",
        "divsd",
        "ret",
    ] {
        assert!(listing.contains(op), "missing {op}");
    }
    assert!(!listing.contains("(bad)") && !listing.contains(".byte"));
}

#[test]
fn dynamic_bounds_and_alignment_stop_before_any_write() {
    let (f, image, _) = compiled("mov r9,77\nmov [data+r8],r9", &[]);
    let untouched = [0xa5; 24];
    for (offset, length) in [(9, 16), (0, 7), (u64::MAX, 16)] {
        let views = f
            .execution_bindings(&[crate::tests::region("data", 7, length)])
            .unwrap()
            .views;
        let input = NativeFrame {
            words: [offset, 12, 13, 14, 0, 0, 0, 0],
            ..Default::default()
        };
        let (stop, frame, arena) = enter(&image, 0, input, &views, &untouched, false);
        assert_eq!(stop, NativeStop::Bounds(1));
        assert_eq!(frame.words, [offset, 77, 13, 14, 0, 0, 0, 0]);
        assert_eq!(arena, untouched);
    }
    let (missing, mut frame, arena) = enter(
        &image,
        0,
        NativeFrame::default(),
        &[MemoryView::Open],
        &untouched,
        false,
    );
    assert_eq!(missing, NativeStop::OpenRegion(1));
    frame.words[0] = 8;
    frame.words[1] = 78; // resuming the store must not replay the preceding mov
    let views = f
        .execution_bindings(&[crate::tests::region("data", 19, 16)])
        .unwrap()
        .views;
    let (stop, _, arena) = enter(&image, 1, frame, &views, &arena, false);
    assert_eq!(stop, NativeStop::Exit(0));
    assert_eq!(word(&arena, 8), 78);
    assert_eq!(&arena[16..], &untouched[16..]);

    let mut binding = crate::tests::region("data", 7, 8);
    if let Target::Region(region) = &mut binding.target {
        region.offset = 1;
    }
    let (_, image, views) = compiled("xchg [data+0],r11", &[binding]);
    let (stop, result, arena) = enter(&image, 0, frame, &views, &untouched, false);
    assert_eq!(stop, NativeStop::Unaligned(0));
    assert_eq!((result, arena.as_slice()), (frame, untouched.as_slice()));
}

#[test]
fn cached_code_survives_rebinding_and_checks_constants_only_on_use() {
    let source = ".entry e\n.exit done\ne:\ncmp r8,r9\nje end\nmov r10,[data+8]\nend:\nexit done";
    crate::runtime_tests::assert_submit_reuses_code_after_binding(source);
    let open = verify(source, &[]).unwrap();
    let binding = crate::tests::region("data", 7, 16);
    let bound = verify(source, core::slice::from_ref(&binding)).unwrap();
    let image = translate(&bound).unwrap();
    assert_eq!(image.hash(), open.hash());
    let short = open
        .execution_bindings(&[crate::tests::region("data", 133, 8)])
        .unwrap()
        .views;
    assert_eq!(short, [MemoryView::OutOfBounds]);
    let empty = NativeFrame::default();
    assert_eq!(
        enter(&image, 0, empty, &short, &[0; 16], false).0,
        NativeStop::Exit(0)
    );
    let different = NativeFrame {
        words: [1, 2, 3, 4, 0, 0, 0, 0],
        ..empty
    };
    assert_eq!(
        enter(&image, 0, different, &short, &[0; 16], false).0,
        NativeStop::Bounds(2)
    );
    assert_eq!(
        enter(&image, 2, different, &[MemoryView::Open], &[0; 16], false).0,
        NativeStop::OpenRegion(2)
    );
    let views = open.execution_bindings(&[binding]).unwrap().views;
    let (stop, frame, _) = enter(&image, 2, different, &views, &[0x5a; 16], false);
    assert_eq!(stop, NativeStop::Exit(0));
    assert_eq!(frame.words[2], 0x5a5a5a5a5a5a5a5a);
}

#[test]
fn checkpoints_use_only_taken_edges_and_resume_at_the_decided_target() {
    let (_, image, views) = compiled(
        "mov r9,1\nmov r10,3\nloop:\nadd r8,r9\ncmp r8,r10\njb loop",
        &[],
    );
    let mut pc = 0;
    let mut frame = NativeFrame::default();
    for n in 1..=3 {
        let (stop, next, _) = enter(&image, pc, frame, &views, &[], true);
        assert_eq!(next.words[0], n);
        if n < 3 {
            assert_eq!(stop, NativeStop::Yield(2));
            pc = 2;
            frame = next;
        } else {
            assert_eq!(stop, NativeStop::Exit(0));
        }
    }
    assert!(image.entry_offset(4).is_none()); // no resume into a flag-consuming jcc
    let (_, image, views) = compiled("loop:\ncmp r8,r9\nje end\njmp loop\nend:", &[]);
    let input = NativeFrame {
        words: [1, 2, 0, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    assert_eq!(
        enter(&image, 0, input, &views, &[], true).0,
        NativeStop::Yield(0)
    );
}

#[test]
fn division_fault_retries_only_the_faulting_instruction() {
    let (_, image, views) = compiled("mov r10,r8\ndiv r8,r9", &[]);
    let input = NativeFrame {
        words: [u64::MAX, 0, 12, 13, 0, 0, 0, 0],
        ..Default::default()
    };
    let (stop, mut frame, _) = enter(&image, 0, input, &views, &[], false);
    assert_eq!(stop, NativeStop::DivideByZero(1));
    assert_eq!(frame.words, [u64::MAX, 0, u64::MAX, 13, 0, 0, 0, 0]);
    frame.words[1] = 3;
    frame.words[2] = 15;
    let (stop, result, _) = enter(&image, 1, frame, &views, &[], false);
    assert_eq!(stop, NativeStop::Exit(0));
    assert_eq!(result.words, [u64::MAX / 3, 3, 15, 13, 0, 0, 0, 0]);
}

#[test]
fn interface_replies_and_flow_calls_resume_without_machine_return_addresses() {
    let caller = verify(
        ".entry e\n.exit child\n.exit next\n.interface f (i64,u64)->(u64,i64)\n\
        e:\ncall f (r8,r9)->(r9,r11)\ncall.edge child,next",
        &[],
    )
    .unwrap();
    let image = translate(&caller).unwrap();
    let input = NativeFrame {
        words: [u64::MAX, 42, 33, 44, 0, 0, 0, 0],
        ..Default::default()
    };
    let (stop, mut frame, _) = enter(&image, 0, input, &[], &[], false);
    assert_eq!(stop, NativeStop::Interface(0));
    let call = caller.interface_call(0).unwrap();
    assert_eq!(call.arguments(&frame), [Value::I64(-1), Value::U64(42)]);
    assert!(
        call.complete(&mut frame, &[Value::U64(5), Value::U64(8)])
            .is_err()
    );
    assert_eq!(frame, input);
    let pc = call
        .complete(&mut frame, &[Value::U64(5), Value::I64(-8)])
        .unwrap();
    let (stop, frame, _) = enter(&image, pc, frame, &[], &[], false);
    assert_eq!(stop, NativeStop::CallEdge(1));
    assert_eq!(frame.words, [u64::MAX, 5, 33, (-8i64) as u64, 0, 0, 0, 0]);
    let mut stack = Vec::new();
    let target = caller.transfer(stop, &mut stack).unwrap();
    assert_eq!((target.fragment, target.number), (caller.hash(), 0));
    let child = verify(".entry e\ne:\nadd r10,r9\nret", &[]).unwrap();
    let (returned, result, _) = enter(&translate(&child).unwrap(), 0, frame, &[], &[], false);
    assert_eq!(returned, NativeStop::Return(1));
    assert_eq!(result.words[2], 38);
    let onward = child.transfer(returned, &mut stack).unwrap();
    assert_eq!((onward.fragment, onward.number), (caller.hash(), 1));
    assert!(stack.is_empty());
    assert_eq!(child.transfer(returned, &mut stack).unwrap_err().line, 4);
}

#[test]
fn native_region_call_restores_caller_views_and_restarts_before_the_first_store() {
    use crate::direct::Trace;
    let caller = verify(".entry e\n.interface child () -> (u64)\ne:\nmov r9,[data+0]\ncall child () -> (r12)\nmov r8,r12\nadd r8,r9\nmov [data+0],r8\nret", &[]).unwrap();
    let child = verify(".entry e\ne:\nmov r8,[data+8]\nret", &[]).unwrap();
    let caller = crate::x86::translate_direct(&caller).unwrap();
    let child = crate::x86::translate_direct(&child).unwrap();
    let scratch = Scratch::new();
    let dir = &scratch.0;
    fs::write(dir.join("caller.bin"), caller.bytes()).unwrap();
    fs::write(dir.join("child.bin"), child.bytes()).unwrap();
    // Run the kernel dispatcher itself. Each entry selects its own descriptor
    // array. The child returns 7, and the caller's private-page stop must leave
    // its published word at 5 and preserve the frame from the call continuation.
    let source = format!(
        r#"
.text
.global _start
_start:
    lea frame(%rip),%rdi
    lea dispatch(%rip),%rsi
    lea timer(%rip),%rcx
    call caller+{first}
    mov %rax,result(%rip)
    mov $1,%eax
    mov $1,%edi
    lea result(%rip),%rsi
    mov $24,%edx
    syscall
    mov $1,%eax
    mov $1,%edi
    lea trace(%rip),%rsi
    mov $24,%edx
    syscall
    mov $1,%eax
    mov $1,%edi
    lea restart(%rip),%rsi
    mov $40,%edx
    syscall
    mov $1,%eax
    mov $1,%edi
    lea page(%rip),%rsi
    mov $16,%edx
    syscall

    # A stale destination must spill the original interface call without
    # committing a transfer, even though the source remains approved.
    movq $0,child_approval(%rip)
    movq $0,trace(%rip)
    movq $0,trace+8(%rip)
    movq $0,trace+16(%rip)
    lea frame(%rip),%rdi
    lea dispatch(%rip),%rsi
    lea timer(%rip),%rcx
    call caller+{first}
    mov %rax,result(%rip)
    mov $1,%eax
    mov $1,%edi
    lea result(%rip),%rsi
    mov $8,%edx
    syscall
    mov $1,%eax
    mov $1,%edi
    lea trace(%rip),%rsi
    mov $8,%edx
    syscall
    mov $60,%eax
    xor %edi,%edi
    syscall
caller: .incbin "caller.bin"
child: .incbin "child.bin"
{dispatcher}
.data
.balign 16
result: .quad 0
frame: .zero 192
restart: .zero 192
trace: .zero {trace_size}
dispatch: .quad stream_direct_transfer,nodes,slots,trace,0,all_views,restart
nodes:
    .quad caller+{first},0,2,0,epoch,caller_approval,epoch,1
    .quad child+{second},2,0,1,epoch,child_approval,epoch,1
slots:
    .zero 32
    .long 1,3
    .quad caller+{resume}
    .fill 8,1,192
    .byte 32
    .fill 7,1,192
all_views: .quad caller_views,child_views
caller_views: .quad page,-2,table,0x8000000000000008,0,0,0,0
child_views: .quad page,-2,8,0
table: .quad page
epoch: .quad 1
caller_approval: .quad 1
child_approval: .quad 1
timer: .byte 0
.balign 4096
page: .quad 5,7
    .zero 4080
"#,
        first = caller.direct_body(0).unwrap(),
        second = child.direct_body(0).unwrap(),
        resume = caller.direct_body(2).unwrap(),
        dispatcher = include_str!("../../../base/stream-entry/src/direct.S"),
        trace_size = core::mem::size_of::<Trace>()
    );
    fs::write(dir.join("runner.s"), source).unwrap();
    command(dir, "as", &["--64", "-o", "runner.o", "runner.s"]);
    command(
        dir,
        "ld",
        &["-z", "separate-code", "-o", "runner", "runner.o"],
    );
    let bytes = command(dir, "timeout", &["5s", "./runner"]).stdout;
    assert_eq!(bytes.len(), 120);
    assert_eq!(word(&bytes, 104) >> 32, 3);
    assert_eq!(word(&bytes, 112), 0);
    assert_eq!(
        NativeStop::decode(word(&bytes, 0)),
        Some(NativeStop::PrivatePage(4))
    );
    let words: Vec<_> = (1..13).map(|i| word(&bytes, i * 8)).collect();
    assert_eq!(words, [12, 5, 2, 0, 0, 0, 5, 0, 0, 7, 5, 7]);
}
