use alloc::sync::Arc;
use iface_stream::{ExecuteError, View};
use stream::{NativeFrame, NativeStop, translate, verify};

pub(super) fn run(registry: &agent_assembly::Registry) {
    let backend = registry.require::<stream::direct::Backend>();
    let proof = verify(".entry start\n.exit next\nstart:\nmov r8, [data + 0]\nadd r8, r9\nmov [data + 0], r8\nexit next\n", &[]).unwrap();
    let image = Arc::new(translate(&proof).unwrap());
    let other = verify(".entry start\n.exit next\nstart:\nexit next\n", &[]).unwrap();
    assert!(matches!(
        (backend.publish)(image.clone(), &other),
        Err(ExecuteError::MismatchedImage)
    ));
    let peer = Arc::new(translate(&other).unwrap());
    assert!(matches!(
        (backend.publish_batch)(&[(image.clone(), &proof), (peer.clone(), &proof)], None),
        Err(ExecuteError::MismatchedImage)
    ));
    agent_base::timing::start(64);
    let mut batch = (backend.publish_batch)(&[(image, &proof), (peer, &other)], None).unwrap();
    let (rows, lost) = agent_base::timing::finish();
    assert_eq!(lost, 0);
    let mut seals = rows.iter().filter(|s| s.name == agent_base::timing::tracepoint::mm::CODE_PUBLISH_NMIS);
    let rounds = seals.next().unwrap().a;
    assert!(seals.next().is_none());
    assert_eq!(
        rows.iter()
            .find(|s| s.name == agent_base::timing::tracepoint::stream::CODE_BATCH_FRAGMENTS)
            .unwrap()
            .a,
        2
    );
    agent_base::machine::print(format_args!(
        "stream batch: fragments=2 nmi_rounds={rounds}\n"
    ));
    let (peer, _) = batch.pop().unwrap();
    let (program, _) = batch.pop().unwrap();
    assert_eq!(
        peer.enter(0, &mut NativeFrame::default(), &mut [], &[]),
        Ok(NativeStop::Exit(0))
    );
    drop(peer);
    let mut frame = NativeFrame::default();
    frame.words[1] = 6;
    let mut data = 9u64.to_le_bytes();
    let mut views = [View::Region {
        buffer: 0,
        offset: 0,
        length: 8,
    }; 2];
    assert_eq!(
        program.enter(u32::MAX, &mut frame, &mut [&mut data], &views),
        Err(ExecuteError::InvalidEntry)
    );
    views[0] = View::Region {
        buffer: 0,
        offset: 0,
        length: 1,
    };
    assert_eq!(
        program.enter(0, &mut frame, &mut [&mut data], &views),
        Err(ExecuteError::InvalidView)
    );
    views[0] = View::Open;
    assert_eq!(
        program.enter(0, &mut frame, &mut [&mut data], &views),
        Ok(NativeStop::OpenRegion(0))
    );
    views[0] = views[1];
    assert_eq!(
        program.enter(0, &mut frame, &mut [&mut data], &views),
        Ok(NativeStop::Exit(0))
    );
    assert_eq!((frame.words[0], u64::from_le_bytes(data)), (15, 15));

    let loop_proof = verify(".entry start\n.exit done\nstart:\nmov r8, 0\nmov r9, 1\nagain:\nadd r8, r9\ncmp r8, r10\njb again\nexit done\n", &[]).unwrap();
    let (looping, _) = (backend.publish)(Arc::new(translate(&loop_proof).unwrap()), &loop_proof)
        .unwrap();
    frame.words[2] = u64::MAX;
    let Ok(NativeStop::Yield(pc)) = looping.enter(0, &mut frame, &mut [], &[]) else {
        panic!("translated loop missed timer checkpoint");
    };
    assert_eq!(pc, 2);
    let expected = frame.words[0] + 1;
    frame.words[2] = expected;
    assert_eq!(
        looping.enter(pc, &mut frame, &mut [], &[]),
        Ok(NativeStop::Exit(0))
    );
    assert_eq!(frame.words[0], expected);
    agent_base::machine::print(format_args!("translated: exit=0 value=15 resume_pc={pc}\n"));
    crate::native::run();
}
