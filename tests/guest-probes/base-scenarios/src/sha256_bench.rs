use agent_base::sha256::{Digest, Sha256};
use alloc::vec::Vec;

fn random(state: &mut u64) -> usize {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state as usize
}

fn check() {
    use alloc::format;
    for (message, expected) in [
        (
            &b""[..],
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        ),
        (
            &b"abc"[..],
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        ),
        (
            &b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"[..],
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
        ),
    ] {
        assert_eq!(format!("{:x}", Sha256::digest(message)), expected);
    }
    let mut seed = 0x78bf2a5d039ce641;
    let data: Vec<u8> = (0..=65_536).map(|_| random(&mut seed) as u8).collect();
    let boundaries = [
        0, 1, 55, 56, 63, 64, 65, 119, 120, 127, 128, 129, 4095, 4096, 4097, 65535, 65536,
    ];
    for i in 0..boundaries.len() + 256 {
        let n = boundaries
            .get(i)
            .copied()
            .unwrap_or_else(|| random(&mut seed) % 65_537);
        let msg = &data[1..1 + n]; // also exercise unaligned pointers
        let expected = sha2::Sha256::digest(msg);
        assert_eq!(Sha256::digest(msg), expected);
        let mut h = Sha256::new();
        let mut p = 0;
        while p < n {
            let next = n.min(p + 1 + random(&mut seed) % 417);
            h.update(&msg[p..next]);
            p = next;
        }
        h.update([]);
        assert_eq!(h.clone().finalize(), expected);
        assert_eq!(h.finalize(), expected);
    }
}

#[test]
fn vectors_and_segmented_inputs() {
    check();
}

#[cfg(target_os = "none")]
pub fn run(_: &agent_assembly::Registry) {
    use agent_base::{apic::LocalCpu, machine};
    use core::hint::black_box;
    use iface_platform::Clock;
    check();
    machine::print(format_args!(
        "sha256: vectors=3 differential=273 accelerated={}\n",
        agent_base::sha256::accelerated()
    ));
    let data: Vec<u8> = (0..65_536).map(|i| i as u8).collect();
    fn timed<D: Digest>(data: &[u8], iterations: usize) -> u64 {
        let begin = LocalCpu.now_ns();
        for _ in 0..iterations {
            black_box(D::digest(black_box(data)));
        }
        LocalCpu.now_ns() - begin
    }
    for size in [64, 4096, 65_536] {
        let slice = &data[..size];
        let n = 262_144 / size;
        for i in 0..17 {
            let (sw, hw) = if i % 2 == 0 {
                (timed::<sha2::Sha256>(slice, n), timed::<Sha256>(slice, n))
            } else {
                let hw = timed::<Sha256>(slice, n);
                (timed::<sha2::Sha256>(slice, n), hw)
            };
            machine::print(format_args!("sha256-time {size} {n} {i} {sw} {hw}\n"));
        }
    }
    machine::print(format_args!("bench-sha256: ok\n"));
}

#[cfg(target_os = "none")]
pub(crate) fn install(r: &mut agent_assembly::Registry) {
    r.scenario("bench-sha256", run);
}
