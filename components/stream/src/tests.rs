use crate::*;
use alloc::{format, string::String, vec};
use iface_environment::{
    Binding, Implementor, Interface, Parameter, Region, Signature, Target, TargetKind, ValueType,
};
use iface_object::ObjectId;

pub(crate) fn region(name: &str, slot: u32, length: u64) -> Binding {
    Binding {
        slot,
        name: name.into(),
        path: None,
        target: Target::Region(Region {
            object: ObjectId {
                kind: "region".into(),
                random: 1,
            },
            offset: 0,
            length,
        }),
    }
}

fn fragment(body: &str) -> String {
    format!(".entry e\n.exit end\ne:\n{body}\nexit end\n")
}

#[test]
fn examples_are_read_from_the_specification() {
    let mut valid = 0;
    let mut invalid = 0;
    let mut lines = include_str!("../../../docs/isa.md").lines();
    while let Some(fence) = lines.next() {
        if !matches!(fence, "```stream" | "```stream-error") {
            continue;
        }
        let mut source = String::new();
        for line in lines.by_ref().take_while(|line| *line != "```") {
            source.push_str(line);
            source.push('\n');
        }
        let result = verify(&source, &[]);
        if fence == "```stream" {
            result.unwrap();
            valid += 1;
        } else {
            let error = result.unwrap_err();
            let instruction = source.lines().nth(error.line - 1).unwrap().trim();
            assert!(
                instruction.starts_with("mov")
                    || instruction.starts_with("jmp")
                    || instruction.starts_with("call"),
                "{error}"
            );
            invalid += 1;
        }
    }
    assert_eq!((valid, invalid), (9, 3));
}

#[test]
fn identity_covers_exact_input_bytes() {
    let source = ".entry e\ne:\nret\n";
    let result = verify(source, &[]).unwrap();
    let hex = format!("{}", result.hash());
    assert_eq!(
        hex,
        "02c4d6d51572a5ce1e8dde944658028ca965a9135e2d7927edf208dde9b8f8c6"
    );
    assert_eq!(result.fragment().text, source);
    for other in [
        source.replace('\n', "\r\n"),
        format!("{source}# same code"),
        source.trim_end().into(),
    ] {
        assert_ne!(verify(&other, &[]).unwrap().hash(), result.hash());
    }
}

#[test]
fn source_order_numbers_and_proof_obligations() {
    let source = ".exit later\n.entry 开始\n.exit first\n开始:\nmov r11,[buf+0x8]\n\
                  mov [buf+r10],r11\nmovdqu xmm3,[open+0]\nxchg [open+r8],r9\n\
                  cmp r8,r9\nje 开始\ncall.edge first,later";
    let f = verify(source, &[region("buf", 92, 16)]).unwrap();
    assert_eq!(f.entry(), "开始");
    assert_eq!(f.exits(), ["later", "first"]);
    assert_eq!(f.fragment().exits, [0, 1]);
    assert_eq!(f.names().len(), 2);
    assert_eq!(
        f.names()[0].state,
        BindingState::Region {
            slot: 92,
            length: 16
        }
    );
    assert_eq!(f.names()[1].state, BindingState::Open(None));
    let m = f.memory();
    assert_eq!(
        (m[0].pc, m[0].bounds, m[0].width, m[0].write),
        (0, BoundsCheck::Proven, 8, false)
    );
    assert!(matches!(
        m[1],
        MemorySite {
            bounds: BoundsCheck::AtAccess,
            write: true,
            ..
        }
    ));
    assert!(matches!(
        m[2],
        MemorySite {
            bounds: BoundsCheck::AtBinding,
            width: 16,
            ..
        }
    ));
    assert!(matches!(
        m[3],
        MemorySite {
            bounds: BoundsCheck::AtAccess,
            atomic: true,
            write: true,
            ..
        }
    ));
    assert_eq!(f.checkpoints(), [5]);
    assert_eq!(
        f.instructions()[6].op,
        Op::CallEdge {
            target: 1,
            continuation: 0
        }
    );
}

#[test]
fn memory_ranges_include_the_final_byte_and_cannot_wrap() {
    for (op, offset, length, valid) in [
        ("mov r8", "0", 7, false),
        ("mov r8", "1", 9, true),
        ("movdqu xmm0", "1", 16, false),
        ("movdqu xmm0", "0", 16, true),
        ("mov r8", "0xfffffffffffffff7", u64::MAX, true),
        ("mov r8", "0xfffffffffffffff8", u64::MAX, false),
    ] {
        let f = verify(
            &fragment(&format!("{op},[a+{offset}]")),
            &[region("a", 4, length)],
        );
        assert_eq!(f.is_ok(), valid);
        if !valid {
            assert_eq!(f.unwrap_err().line, 4);
        }
    }
    assert!(verify(&fragment("movsd [a+0xffffffffffffffff],xmm3"), &[]).is_err());
    assert_eq!(
        verify(&fragment("xadd [a+r8],r8"), &[region("a", 0, 0)])
            .unwrap()
            .memory()[0]
            .bounds,
        BoundsCheck::AtAccess
    );
}

#[test]
fn calls_check_binding_kind_and_type_sequences() {
    let source = ".entry e\n.interface f (u64,i64) -> (i64)\ne:\ncall f (r8,r8)->(r8)\nret";
    let binding = |second| Binding {
        slot: 41,
        name: "f".into(),
        path: None,
        target: Target::Interface(Interface {
            implementor: Implementor::Kernel { name: "worker".into() },
            signature: Signature {
                parameters: vec![
                    Parameter {
                        name: "x".into(),
                        kind: ValueType::U64,
                    },
                    Parameter {
                        name: "y".into(),
                        kind: second,
                    },
                ],
                returns: vec![ValueType::I64],
            },
        }),
    };
    assert_eq!(
        verify(source, &[binding(ValueType::I64)]).unwrap().names()[0].state,
        BindingState::Interface(41)
    );
    assert_eq!(
        verify(source, &[binding(ValueType::U64)]).unwrap_err().line,
        4
    );
    let open = |kind| Binding {
        slot: 2,
        name: "f".into(),
        path: None,
        target: Target::Open(kind),
    };
    assert!(verify(source, &[open(TargetKind::Region)]).is_err());
    assert!(verify(source, &[region("f", 7, 128)]).is_err());
    assert_eq!(
        verify(source, &[open(TargetKind::Interface)])
            .unwrap()
            .names()[0]
            .state,
        BindingState::Open(Some(2))
    );
    assert!(verify(&source.replace("call f (r8,r8)->(r8)", "mov r8,[f+0]"), &[]).is_err());
    assert!(
        verify(
            &source
                .replace("-> (i64)", "-> (i64,i64)")
                .replace("->(r8)", "->(r8,r8)"),
            &[]
        )
        .is_err()
    );
}

#[test]
fn malformed_operands_report_the_source_line() {
    for body in [
        "mov r8,18446744073709551616",
        "mov r8,0x",
        "mov r8,+8",
        "mov r8,-9223372036854775809",
        "mov rsp,0",
        "mov r8,xmm0",
        "movsd xmm0,xmm1",
        "mov [a+0],[b+0]",
        "mov [r8+0],r8",
        "mov [a+rip],r8",
        "mov [a+r8+1],r9",
        "mov [a-1],r8",
        "paddq xmm1,r8",
        "add r8,r9,r10",
        "call f ()->()",
        "exit other",
        "xadd xmm0,r8",
        "cmpxchg [a],xmm0,r8",
        "lea r8,[r9+r10*3]",
        "lea r8,[r9+2147483648]",
        "jmp 0",
        "syscall",
        ".exit late",
        "ret trailing",
    ] {
        let error = verify(&fragment(body), &[]).unwrap_err();
        assert_eq!(error.line, 4, "{body} => {error}");
        let message = error.submission(&fragment(body));
        assert!(message.contains("Fragment ") && message.contains("line 4") && message.contains(body));
        assert!(message.contains(&error.reason) && message.contains("Fix:"));
    }
    let f = verify(&fragment("mov r8 , 0xffffffffffffffff # max"), &[]).unwrap();
    assert_eq!(f.instructions()[0].op, Op::Immediate(Gpr(0), u64::MAX));
}

#[test]
fn control_flow_checks_apply_to_the_whole_fragment() {
    for (source, line) in [
        (".entry e\ne:\nret\nmov r8,r9", 4),
        (".entry e\ne:\nret\nend:", 4),
        (".entry e\ne:\njmp e\nret", 3),
        (".entry e\ne:\nje e\nret", 3),
        (".entry e\ne:\ncmp r8,r9\nl:\nje e\nret", 5),
        (".entry e\ne:\nret\njmp unknown", 4),
        (".entry e\ne:\nret\nunknown", 4),
        (".entry e\nmov r8,0\ne:\nret", 1),
        (".entry e\ne:\ne:\nret", 3),
        (".entry e\n.entry e\ne:\nret", 2),
        (".entry e\n.exit x\n.exit x\ne:\nret", 3),
        (".entry e\n.exit x\ne:\nret", 2),
        (".entry e", 1),
        ("# empty", 1),
    ] {
        let error = verify(source, &[]).unwrap_err();
        assert_eq!(error.line, line, "{source} => {error}");
    }
    let body = fragment("cmp r8,r9\nje done\njmp e\ndone:");
    assert_eq!(verify(&body, &[]).unwrap().checkpoints(), [2]);
}
