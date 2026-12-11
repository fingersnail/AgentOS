use agent_base::native::{ExecuteError, FaultKind, RegisterFrame};
use base_native_fixtures::Fixture;

/// Exercise hardware faults and rerun the original sealed fragment afterwards.
pub(crate) fn run() {
    let mut frame = RegisterFrame {
        words: [4, 8, 10, 12, 14, 16, 18, 20],
        vectors: [[0xab; 16]; 8],
    };
    let mut data = 9u64.to_le_bytes();
    let good = Fixture::Sum.load();
    assert_eq!(good.enter(&mut frame, &mut data), Ok(7));
    assert_eq!(frame.words[0], 13);
    for (fixture, kind) in [
        (Fixture::Divide, FaultKind::Divide),
        (Fixture::Invalid, FaultKind::InvalidInstruction),
        (Fixture::WriteProtected, FaultKind::Page),
    ] {
        let code = fixture.load();
        let Err(ExecuteError::Fault(fault)) = code.enter(&mut frame, &mut data) else {
            panic!("missing native fault: {kind:?}");
        };
        assert_eq!(fault.kind, kind);
        if kind == FaultKind::Page {
            assert_eq!(fault.error_code & 3, 3);
        }
        agent_base::machine::print(format_args!(
            "fragment: recovered {kind:?} offset={}\n",
            fault.offset
        ));
    }
    assert_eq!(frame.words, [14, 8, 10, 12, 14, 16, 18, 21]);
    assert_eq!(frame.vectors[2], [0; 16]);
    assert_eq!(frame.vectors[6], [0xab; 16]);
    assert_eq!(frame.vectors[7], [0; 16]);
    assert_eq!(frame.vectors[3], [0xab; 16]);
    let loop_code = Fixture::Checkpoint.load();
    assert_eq!(loop_code.enter(&mut frame, &mut data), Ok((4 << 32) | 1));
    assert_eq!(good.enter(&mut frame, &mut data), Ok(7));
    assert_eq!(frame.words[0], 23);
    agent_base::machine::print(format_args!("fragment: ok\n"));
}
