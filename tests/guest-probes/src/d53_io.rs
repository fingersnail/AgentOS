use agent_assembly::Registry;
use agent_base::{carriers, smp};
use alloc::{boxed::Box, sync::Arc, vec};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use iface_block::ScratchDisk;
use iface_platform::{BootFiles, Carriers, Clock};
use iface_tcp::{Endpoint, Interest, Tcp, TcpError};

pub(super) fn run(r: &Registry) {
    let port = core::str::from_utf8(r.require::<Arc<dyn BootFiles>>().get("echo-port").unwrap())
        .unwrap()
        .parse()
        .unwrap();
    let tcp = r.require::<Arc<dyn Tcp>>();
    let mut socket = tcp
        .connect(Endpoint {
            address: [10, 0, 2, 2],
            port,
        })
        .unwrap();
    let disk = r.require::<ScratchDisk>().0.clone();
    let go = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicUsize::new(0));
    let disk_begin = Arc::new(AtomicU64::new(0));
    let disk_end = Arc::new(AtomicU64::new(0));
    let clock = r.require::<Arc<dyn Clock>>();
    let (start, total, first, last, timer) = (
        go.clone(),
        done.clone(),
        disk_begin.clone(),
        disk_end.clone(),
        clock.clone(),
    );
    r.require::<Arc<dyn Carriers>>()
        .dispatch(
            (smp::current() + 1) % smp::count(),
            Box::new(move || {
                let mut page = vec![0; 4096];
                let mut actual = vec![0; 4096];
                while !start.load(Ordering::Acquire) {
                    carriers::yield_now();
                }
                first.store(timer.now_ns(), Ordering::Release);
                for i in 0..128usize {
                    for (j, b) in page.iter_mut().enumerate() {
                        *b = (i ^ j) as u8;
                    }
                    let sector = 12288 + (i * 8) as u64;
                    disk.write_blocks(sector, &page).unwrap();
                    disk.read_blocks(sector, &mut actual).unwrap();
                    assert_eq!(actual, page);
                }
                last.store(timer.now_ns(), Ordering::Release);
                total.store(128, Ordering::Release);
            }),
        )
        .unwrap();
    let wakes = Arc::new(AtomicUsize::new(0));
    let mut sent = vec![0; 65536];
    let mut received = vec![0; sent.len()];
    let net_start = clock.now_ns();
    go.store(true, Ordering::Release);
    for turn in 0..16usize {
        for (j, b) in sent.iter_mut().enumerate() {
            *b = ((j >> 8) ^ j ^ turn) as u8;
        }
        let counter = wakes.clone();
        assert!(socket.notify_ready(
            Interest::Read,
            Box::new(move || {
                counter.fetch_add(1, Ordering::AcqRel);
            })
        ));
        let start = clock.now_ns();
        let mut offset = 0;
        while offset < sent.len() {
            match socket.write(&sent[offset..]) {
                Ok(n) if n > 0 => offset += n,
                Err(TcpError::Busy) => carriers::yield_now(),
                other => panic!("TCP write {other:?}"),
            }
        }
        while wakes.load(Ordering::Acquire) == turn {
            carriers::yield_now();
        }
        assert_eq!(wakes.load(Ordering::Acquire), turn + 1);
        offset = 0;
        while offset < received.len() {
            match socket.read(&mut received[offset..]) {
                Ok(n) if n > 0 => offset += n,
                Err(TcpError::Busy) => carriers::yield_now(),
                other => panic!("TCP read {other:?}"),
            }
        }
        let elapsed = clock.now_ns() - start;
        assert_eq!(sent, received);
        super::d53::value("rtt_ns", elapsed);
    }
    let net_end = clock.now_ns();
    while done.load(Ordering::Acquire) == 0 {
        carriers::yield_now();
    }
    assert!(
        disk_begin.load(Ordering::Acquire) < net_end
            && net_start < disk_end.load(Ordering::Acquire)
    );
    super::d53::value("block_pairs", done.load(Ordering::Acquire) as u64);
    super::d53::value("read_ready_calls", wakes.load(Ordering::Acquire) as u64);
    super::d53::value("echo_bytes", (16 * sent.len()) as u64);
    socket.close().unwrap();
}
