use crate::activity::start;
use iface_activity::{Activities, ActivityError, EndState, State, WaitCondition};
use iface_object::{BytePin, ObjectData, ObjectId, Objects};
use std::sync::{Arc, Barrier};
use std::thread;

// The seed varies submission order and yields. The barrier, not the seed,
// establishes that all workers have arrived before any operation begins.
fn workers<T: Send>(lanes: usize, seed: u32, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let gate = Barrier::new(lanes);
    thread::scope(|scope| {
        let jobs: Vec<_> = (0..lanes)
            .map(|i| {
                let (f, gate) = (&f, &gate);
                scope.spawn(move || {
                    gate.wait();
                    let lane = (i + seed as usize) % lanes;
                    let turns = seed.rotate_right(lane as u32) & 7;
                    for _ in 0..turns {
                        thread::yield_now();
                    }
                    f(lane)
                })
            })
            .collect();
        jobs.into_iter().map(|job| job.join().unwrap()).collect()
    })
}

fn running(d: &dyn Activities, n: usize) -> Vec<ObjectId> {
    let ids: Vec<_> = (0..n).map(|_| d.create(start(None)).unwrap()).collect();
    for id in &ids {
        assert_eq!(d.next(0).unwrap().id, *id);
    }
    ids
}

pub fn wait_edges(d: &dyn Activities, lanes: usize, seed: u32) {
    let _claims = crate::claims::ManualClaims::new(d);
    // Two directed edges even on the one-worker serial control.
    let count = lanes.max(2);
    let ids = running(d, count);
    let edges = workers(lanes, seed, |lane| {
        (lane..count)
            .step_by(lanes)
            .map(|index| {
                let next = index ^ 1;
                let result = d.wait(
                    &ids[index],
                    start(None).resume,
                    WaitCondition::Activity(ids[next].clone()),
                );
                (index, next, result)
            })
            .collect::<Vec<_>>()
    });
    let mut accepted = Vec::new();
    let mut rejected = 0;
    for (from, to, result) in edges.into_iter().flatten() {
        match result {
            Ok(()) => accepted.push((ids[from].clone(), ids[to].clone())),
            Err(ActivityError::DependencyCycle) => {
                rejected += 1;
                assert!(matches!(
                    d.get(&ids[from]).unwrap().state,
                    State::Running { .. }
                ));
            }
            other => panic!("unexpected wait result {other:?}"),
        }
    }
    assert_eq!(
        rejected,
        count / 2,
        "one rejected closing edge per opposing pair"
    );
    for pair in ids.chunks_exact(2) {
        assert_eq!(
            accepted
                .iter()
                .filter(|(from, _)| pair.contains(from))
                .count(),
            1
        );
    }
    accepted.sort();
    let mut actual = d.graph().dependencies;
    actual.sort();
    assert_eq!(actual, accepted);
}

pub fn targeted_interrupt(d: &dyn Activities, lanes: usize, seed: u32) {
    let _claims = crate::claims::ManualClaims::new(d);
    let ids = running(d, lanes + 2);
    let condition = WaitCondition::Activity(ids[0].clone());
    for id in &ids[1..] {
        d.wait(id, start(None).resume, condition.clone()).unwrap();
    }
    let target = &ids[1 + seed as usize % (lanes + 1)];
    assert!(!d.interrupt_wait(target, &WaitCondition::Activity(target.clone())));
    let results = workers(lanes, seed, |_| d.interrupt_wait(target, &condition));
    assert_eq!(results.iter().filter(|hit| **hit).count(), 1);
    assert_eq!(d.ready_queue(), [target.clone()]);
    for id in ids[1..].iter().filter(|id| *id != target) {
        assert_eq!(d.get(id).unwrap().state, State::Waiting(condition.clone()));
    }
}

pub fn lease_and_end(
    d: &dyn Activities,
    objects: Arc<dyn Objects>,
    kind: &str,
    lanes: usize,
    seed: u32,
) {
    let _claims = crate::claims::ManualClaims::new(d);
    let ids = running(d, 4);
    let region = objects
        .create(
            kind,
            ObjectData {
                bytes: vec![1],
                references: vec![],
            },
        )
        .unwrap();
    let pin = BytePin {
        target: region.clone(),
        source: region.clone(),
        write: true,
    };
    let lease = objects.clone().borrow_pages_for(&pin, &ids[0]).unwrap();
    assert_eq!(objects.borrow_holder(&region.id).as_ref(), Some(&ids[0]));
    let borrow = WaitCondition::BorrowReleased {
        object: region.id.clone(),
        holder: ids[0].clone(),
    };
    let end = WaitCondition::Activity(ids[0].clone());
    d.wait(&ids[1], start(None).resume, borrow.clone()).unwrap();
    d.wait(&ids[2], start(None).resume, end.clone()).unwrap();
    workers(lanes, seed, |lane| {
        if lane == 0 {
            d.finish(&ids[3], EndState::Completed(None)).unwrap();
        }
        assert!(
            d.signal(&WaitCondition::BorrowReleased {
                object: region.id.clone(),
                holder: ids[3].clone()
            })
            .is_empty()
        );
        assert!(
            d.signal(&WaitCondition::BorrowReleased {
                object: ids[3].clone(),
                holder: ids[0].clone()
            })
            .is_empty()
        );
    });
    assert_eq!(d.get(&ids[1]).unwrap().state, State::Waiting(borrow));
    drop(lease);
    assert_eq!(objects.borrow_holder(&region.id), None);
    assert_eq!(d.ready_queue(), [ids[1].clone()]);
    assert_eq!(d.get(&ids[2]).unwrap().state, State::Waiting(end));
    d.finish(&ids[0], EndState::Completed(None)).unwrap();
    assert_eq!(d.ready_queue(), ids[1..3]);
}

pub fn fifo(d: &dyn Activities, lanes: usize, seed: u32) {
    let _claims = crate::claims::ManualClaims::new(d);
    // Program order per producer is known even when different producers overlap.
    let produced = workers(lanes, seed, |_| {
        (0..4)
            .map(|_| d.create(start(None)).unwrap())
            .collect::<Vec<_>>()
    });
    let queue = d.ready_queue();
    assert_eq!(queue.len(), lanes * 4);
    for per_lane in produced {
        let order: Vec<_> = queue
            .iter()
            .filter(|id| per_lane.contains(id))
            .cloned()
            .collect();
        assert_eq!(order, per_lane);
    }
    for (seq, id) in queue.into_iter().enumerate() {
        assert_eq!(d.next((seq % lanes) as u32).unwrap().id, id);
    }
    assert!(d.next(0).is_none());
}
