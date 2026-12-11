// This module lives under d52_flow to share the same guest environment and driver.
use super::*;
use crate::d53::value;

fn access(s: &Setup<'_>, mode: &str) {
    const OPS: usize = 48;
    let mut expected = s.bytes();
    let mut body = String::new();
    for i in 0..OPS {
        let src = (i % 6 + 1) * PAGE - 3;
        let dest = 64 + 8 * i;
        let word = 0x532f_0000 + i as u64;
        match mode {
            "stream-const-read" => {
                body.push_str(&format!("mov r8,[data+{src}]\nmov [data+{dest}],r8\n"));
                expected.copy_within(src..src + 8, dest);
            }
            "stream-const-write" => {
                body.push_str(&format!("mov r8,{word}\nmov [data+{src}],r8\n"));
                expected[src..src + 8].copy_from_slice(&word.to_le_bytes());
            }
            "stream-indexed" => {
                body.push_str(&format!("mov r9,{src}\nmov r8,{word}\nmov [data+r9],r8\nmov r8,[data+r9]\nmov [data+{dest}],r8\n"));
                expected[src..src + 8].copy_from_slice(&word.to_le_bytes());
                expected.copy_within(src..src + 8, dest);
            }
            _ => unreachable!(),
        }
    }
    let clock = s.r.require::<Arc<dyn Clock>>();
    let id = s.start(&s.program(&body));
    let start = clock.now_ns();
    s.finish(&id);
    value("drive_ns", clock.now_ns() - start);
    value("operations", OPS as u64);
    assert_eq!(s.bytes(), expected);
}

fn edge(s: &Setup<'_>, late: bool, clean: bool) -> Vec<u8> {
    let clock = s.r.require::<Arc<dyn Clock>>();
    let entry = s
        .streams
        .submit_scoped(
            &s.batch,
            if clean {
                ".entry e\n.exit next\ne:\nmov r8,[data+4093]\nexit next"
            } else {
                ".entry e\n.exit next\ne:\nmov r8,31\nmov [data+4093],r8\nexit next"
            },
            &s.env,
        )
        .unwrap();
    let second = s
        .streams
        .submit_scoped(
            &s.batch,
            ".entry f\nf:\nmov r8,[data+4093]\nmov r9,47\nadd r8,r9\nmov [data+8190],r8\nret",
            &s.env,
        )
        .unwrap();
    let flow = s.streams.create(entry.hash, &s.env).unwrap();
    let attach = || {
        s.streams
            .edit(
                &flow,
                Edit::Append {
                    edge: Exit {
                        fragment: entry.hash,
                        number: 0,
                    },
                    fragment: second.hash,
                },
            )
            .unwrap()
    };
    if !late {
        attach();
    }
    let id = s.start(&flow);
    let start = clock.now_ns();
    if late {
        // With the edge still missing the first transition must return to the runtime.
        let p = s.drive(&id);
        assert!(
            matches!(p, Progress::Waiting | Progress::Boundary(_)),
            "late edge: {p:?}"
        );
        attach();
    }
    s.finish(&id);
    value(
        if late {
            "late_edge_drive_ns"
        } else {
            "linked_edge_drive_ns"
        },
        clock.now_ns() - start,
    );
    s.bytes()
}

fn interface(s: &Setup<'_>) {
    let envs = s.r.require::<Arc<dyn Environments>>();
    let child = s
        .streams
        .submit_scoped(
            &s.batch,
            ".entry child\nchild:\nmov r8,98\nmov [data+4094],r8\nret",
            &s.env,
        )
        .unwrap()
        .hash;
    let flow = s.streams.create(child, &s.env).unwrap();
    let slot = envs
        .declare(&s.env, "child", TargetKind::Interface, None)
        .unwrap();
    envs.bind(
        &s.env,
        slot,
        Target::Interface(Interface {
            signature: Signature::new(vec![], vec![]),
            implementor: Implementor::Stream {
                flow,
                entry: child,
                environment: s.env.clone(),
            },
        }),
    )
    .unwrap();
    envs.save(&s.env).unwrap();
    let text = ".entry e\n.interface child () -> ()\ne:\nmov r8,42\nmov [data+8],r8\ncall child () -> ()\nmov r8,[data+4094]\nmov [data+16],r8\nret";
    let caller = s.streams.submit_scoped(&s.batch, text, &s.env).unwrap().hash;
    let caller = s.streams.create(caller, &s.env).unwrap();
    let mut expected = s.bytes();
    apply(&mut expected, &[(8, 42), (16, 98), (4094, 98)]);
    let id = s.start(&caller);
    let clock = s.r.require::<Arc<dyn Clock>>();
    let start = clock.now_ns();
    s.finish(&id);
    value("call_drive_ns", clock.now_ns() - start);
    assert_eq!(s.bytes(), expected);
}

#[derive(Clone, Copy, PartialEq)]
enum BuiltinAbi {
    Owned,
    Word,
}

fn builtin(s: &Setup<'_>, abi: BuiltinAbi) {
    use core::sync::atomic::AtomicUsize;
    use iface_environment::{Builtins, Parameter, ValueType};
    use iface_kernel::{
        Call, CallContext, CallError, CallOutcome, KernelInterface, Value,
    };

    const CALLS: usize = 16;
    const NAME: &str = "test.d53.count";

    struct Counter {
        abi: BuiltinAbi,
        calls: AtomicUsize,
    }
    impl Counter {
        fn increment(&self, input: u64) -> u64 {
            let index = self.calls.fetch_add(1, Ordering::Relaxed);
            assert_eq!(
                input, index as u64,
                "unexpected argument at builtin call {index}"
            );
            input + 1
        }
    }
    impl KernelInterface for Counter {
        fn invoke(&self, _: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
            assert!(
                self.abi == BuiltinAbi::Owned,
                "numeric builtin used the owned Call ABI"
            );
            assert_eq!(call.name, NAME);
            let [Value::U64(input)] = call.arguments.as_slice() else {
                panic!("expected one u64 argument");
            };
            Ok(CallOutcome::Returned(vec![Value::U64(
                self.increment(*input),
            )]))
        }
    }
    impl iface_environment::WordBuiltin for Counter {
        fn invoke_words(
            &self,
            _: &ObjectId,
            _: &ObjectId,
            args: &[u64],
            results: &mut [u64],
        ) -> Result<(), CallError> {
            assert!(self.abi == BuiltinAbi::Word);
            let ([input], [output]) = (args, results) else {
                panic!("expected one borrowed argument and one result slot");
            };
            *output = self.increment(*input);
            Ok(())
        }
    }

    let counter = Arc::new(Counter {
        abi,
        calls: AtomicUsize::new(0),
    });
    let builtins = s.r.require::<Arc<dyn Builtins>>();
    let sig = Signature::new(
        vec![Parameter::new("input", ValueType::U64)],
        vec![ValueType::U64],
    );
    match abi {
        BuiltinAbi::Owned => builtins.register_call(NAME, sig.clone(), counter.clone()),
        BuiltinAbi::Word => builtins.register_word_call(NAME, sig.clone(), counter.clone()),
    }
    .unwrap();
    let envs = s.r.require::<Arc<dyn Environments>>();
    let slot = envs
        .declare(&s.env, "count", TargetKind::Interface, None)
        .unwrap();
    envs.bind(
        &s.env,
        slot,
        Target::Interface(Interface {
            signature: sig,
            implementor: Implementor::Kernel { name: NAME.into() },
        }),
    )
    .unwrap();
    envs.boundary(&s.env).unwrap();
    envs.save(&s.env).unwrap();
    let text = format!(
        ".entry e\n.exit mismatch\n.interface count (u64) -> (u64)\ne:\nmov r8,0\n{}mov r9,{CALLS}\ncmp r8,r9\njne bad\nret\nbad:\nexit mismatch",
        "call count (r8) -> (r8)\n".repeat(CALLS)
    );
    let code = s.streams.submit_scoped(&s.batch, &text, &s.env).unwrap();
    let flow = s.streams.create(code.hash, &s.env).unwrap();
    let id = s.start(&flow);
    let clock = s.r.require::<Arc<dyn Clock>>();
    let measurements = s.r.require::<Arc<dyn Measurements>>();
    let was_enabled = measurements.enabled();
    measurements.enable(false);
    let start = clock.now_ns();
    s.finish(&id);
    let elapsed = clock.now_ns() - start;
    measurements.enable(was_enabled);
    let calls = counter.calls.load(Ordering::Relaxed);
    assert_eq!(calls, CALLS);
    value("builtin_calls", calls as u64);
    value("builtin_drive_ns", elapsed);
}

pub(super) fn run(r: &Registry, mode: &str) {
    let _manual = crate::manual_fixture(r);
    let s = Setup::new(r, 17);
    match mode {
        "stream-region-edge" | "stream-clean-edge" => {
            let clean = mode == "stream-clean-edge";
            let fast = edge(&s, false, clean);
            let fallback = edge(&Setup::with_owner(r, 17, "d53-fallback"), true, clean);
            let mut expected = original(17);
            if !clean {
                apply(&mut expected, &[(4093, 31)]);
            }
            let before = u64::from_le_bytes(expected[4093..4101].try_into().unwrap());
            apply(&mut expected, &[(8190, before.wrapping_add(47))]);
            assert_eq!(fast, expected);
            assert_eq!(fallback, expected);
        }
        "stream-region-call" => interface(&s),
        "stream-builtin" => builtin(&s, BuiltinAbi::Owned),
        "stream-builtin-word" => builtin(&s, BuiltinAbi::Word),
        _ => access(&s, mode),
    }
}
