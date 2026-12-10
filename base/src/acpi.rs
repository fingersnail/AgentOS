//! Read-only ACPI discovery. The caller supplies bounded physical-memory
//! views. No table pointer is dereferenced until its length has been checked.
mod aml;
#[cfg(target_os = "none")]
mod hardware;
#[cfg(target_os = "none")]
pub(crate) use hardware::{discover, platform, shutdown};

#[cfg(target_os = "none")]
pub use hardware::reboot;

const SDT: usize = 36;
const MAX_TABLE: usize = 4 << 20;
fn u16le(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(off..off + 2)?.try_into().ok()?))
}
fn u32le(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}
fn u64le(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(off..off + 8)?.try_into().ok()?))
}
fn checksum(b: &[u8]) -> bool {
    b.iter().copied().fold(0u8, u8::wrapping_add) == 0
}

fn table<'a>(read: impl Fn(u64, usize) -> Option<&'a [u8]>, addr: u64) -> Option<&'a [u8]> {
    let n = u32le(read(addr, SDT)?, 4)? as usize;
    if !(SDT..=MAX_TABLE).contains(&n) {
        return None;
    }
    let bytes = read(addr, n)?;
    checksum(bytes).then_some(bytes)
}

#[derive(Clone, Copy, Default)]
pub(crate) struct IoApic {
    pub base: u64,
    pub first: u32,
}
#[derive(Clone, Copy, Default)]
pub(crate) struct Override {
    pub gsi: u32,
    pub flags: u16,
}
#[derive(Clone, Copy, Default)]
pub(crate) struct Gas {
    pub space: u8,
    pub bits: u8,
    pub address: u64,
}
impl Gas {
    fn parse(b: &[u8], off: usize) -> Option<Self> {
        let b = b.get(off..off + 12)?;
        let g = Self {
            space: b[0],
            bits: b[1],
            address: u64le(b, 4)?,
        };
        (g.space <= 1 && g.address != 0 && b[2] == 0 && (g.space == 0 || g.address <= 0xffff))
            .then_some(g)
    }
}
#[derive(Default)]
pub(crate) struct Platform {
    pub cpus: [u32; 32],
    pub count: usize,
    pub controllers: [IoApic; 8],
    pub io_count: usize,
    pub overrides: [Option<Override>; 16],
    pub hpet: Option<u64>,
    pub pm: [Option<Gas>; 2],
    pub sleep: Option<[u16; 2]>,
    pub reset: Option<(Gas, u8)>,
    pub ecam: Option<(u64, u8, u8)>,
}
impl Platform {
    fn madt(&mut self, b: &[u8]) -> Option<()> {
        // Publish the complete topology only after all entries validate.
        let mut cpus = [0; 32];
        let mut count = 0;
        let mut controllers = [IoApic::default(); 8];
        let mut io_count = 0;
        let mut overrides = [None; 16];
        let mut entries = b.get(44..)?;
        while !entries.is_empty() {
            let n = usize::from(*entries.get(1)?);
            if n < 2 {
                return None;
            }
            let row = entries.get(..n)?;
            let id = match row[0] {
                0 if u32le(row, 4)? & 1 != 0 => Some(u32::from(*row.get(3)?)),
                9 if u32le(row, 8)? & 1 != 0 => Some(u32le(row, 4)?),
                1 => {
                    let port = IoApic {
                        base: u64::from(u32le(row, 4)?),
                        first: u32le(row, 8)?,
                    };
                    if port.base == 0 || port.base % 4096 != 0 {
                        return None;
                    }
                    *controllers.get_mut(io_count)? = port;
                    io_count += 1;
                    None
                }
                2 if *row.get(2)? == 0 => {
                    let source = usize::from(*row.get(3)?);
                    let iso = Override {
                        gsi: u32le(row, 4)?,
                        flags: u16le(row, 8)?,
                    };
                    if iso.flags & 3 == 2 || (iso.flags >> 2) & 3 == 2 {
                        return None;
                    }
                    if overrides.get_mut(source)?.replace(iso).is_some() {
                        return None;
                    }
                    None
                }
                _ => None,
            };
            if let Some(id) = id {
                if cpus[..count].contains(&id) {
                    return None;
                }
                *cpus.get_mut(count)? = id;
                count += 1;
            }
            entries = &entries[n..];
        }
        if count == 0 {
            return None;
        }
        self.cpus = cpus;
        self.count = count;
        self.controllers = controllers;
        self.io_count = io_count;
        self.overrides = overrides;
        Some(())
    }
}

fn parse<'a>(read: impl Copy + Fn(u64, usize) -> Option<&'a [u8]>, rsdp: u64) -> Option<Platform> {
    let v1 = read(rsdp, 20)?;
    if v1.get(..8)? != b"RSD PTR " || !checksum(v1) {
        return None;
    }
    let rsdt = u64::from(u32le(v1, 16)?);
    let mut root_address = rsdt;
    let mut stride = 4;
    if v1[15] >= 2 {
        let ext = read(rsdp, 36)?;
        let n = u32le(ext, 20)? as usize;
        if !(36..=4096).contains(&n) || !checksum(read(rsdp, n)?) {
            return None;
        }
        let xsdt = u64le(ext, 24)?;
        if xsdt != 0 {
            root_address = xsdt;
            stride = 8;
        }
    }
    let root = table(read, root_address)?;
    if &root[..4] != if stride == 8 { b"XSDT" } else { b"RSDT" } || (root.len() - SDT) % stride != 0
    {
        return None;
    }
    let mut platform = Platform::default();
    for slot in root[SDT..].chunks_exact(stride) {
        let address = if stride == 8 {
            u64le(slot, 0)?
        } else {
            u64::from(u32le(slot, 0)?)
        };
        let Some(b) = table(read, address) else {
            continue;
        };
        match &b[..4] {
            b"APIC" => {
                platform.madt(b)?;
            }
            b"HPET" => {
                platform.hpet = Gas::parse(b, 40)
                    .filter(|g| g.space == 0 && g.address & 7 == 0)
                    .map(|g| g.address)
            }
            b"MCFG" => {
                if b.len() >= 60 && u16le(b, 52) == Some(0) && b[54] <= b[55] {
                    platform.ecam = Some((u64le(b, 44)?, b[54], b[55]));
                }
            }
            b"FACP" => {
                if b.get(89).copied().unwrap_or(0) >= 2 {
                    for (i, (legacy, extended)) in [(64, 172), (68, 184)].into_iter().enumerate() {
                        platform.pm[i] = Gas::parse(b, extended).or_else(|| {
                            let address = u32le(b, legacy)?;
                            (address != 0 && address < 65535).then_some(Gas {
                                space: 1,
                                bits: 16,
                                address: address.into(),
                            })
                        });
                    }
                }
                if u32le(b, 112).unwrap_or(0) & (1 << 10) != 0 {
                    platform.reset = Gas::parse(b, 116).zip(b.get(128).copied());
                }
                let dsdt = u64le(b, 140)
                    .filter(|&v| v != 0)
                    .or_else(|| u32le(b, 40).map(u64::from));
                platform.sleep = dsdt
                    .and_then(|a| table(read, a))
                    .filter(|s| &s[..4] == b"DSDT")
                    .and_then(|s| aml::sleep(&s[SDT..]));
            }
            _ => {}
        }
    }
    Some(platform)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sparse_enabled_madt_ids_and_iso() {
        let mut t = alloc::vec![0;44];
        t.extend([
            0, 8, 0, 13, 1, 0, 0, 0, 0, 8, 1, 1, 0, 0, 0, 0, 9, 16, 0, 0, 44, 1, 0, 0, 1, 0, 0, 0,
            3, 0, 0, 0, 2, 10, 0, 4, 20, 0, 0, 0, 15, 0,
        ]);
        let mut p = Platform::default();
        p.madt(&t).unwrap();
        assert_eq!(&p.cpus[..p.count], &[13, 300]);
        assert_eq!(p.overrides[4].unwrap().gsi, 20);
        t.extend([1, 0]);
        assert!(p.madt(&t).is_none());
    }
    #[test]
    fn both_rsdp_checksums_and_root_are_required() {
        let mut mem = [0u8; 128];
        mem[..8].copy_from_slice(b"RSD PTR ");
        mem[15] = 2;
        mem[20] = 36;
        mem[24] = 64;
        mem[8] = 0u8.wrapping_sub(mem[..20].iter().copied().fold(0u8, u8::wrapping_add));
        mem[32] = 0u8.wrapping_sub(mem[..36].iter().copied().fold(0u8, u8::wrapping_add));
        mem[64..68].copy_from_slice(b"XSDT");
        mem[68] = 36;
        mem[73] = 0u8.wrapping_sub(mem[64..100].iter().copied().fold(0u8, u8::wrapping_add));
        fn decode(mem: &[u8]) -> bool {
            parse(|a, n| mem.get(a as usize..(a as usize).checked_add(n)?), 0).is_some()
        }
        assert!(decode(&mem));
        mem[90] ^= 1;
        assert!(!decode(&mem));
        mem[90] ^= 1;
        mem[33] ^= 1;
        assert!(!decode(&mem));
    }
}

fn s5_control(old: u16, kind: u16) -> u16 {
    (old & !(7 << 10)) | ((kind & 7) << 10) | (1 << 13)
}
#[cfg(test)]
mod power_tests {
    use super::*;
    #[test]
    fn rsdt_fadt_hpet_and_s5_control() {
        let mut ram = [0u8; 1024];
        ram[..8].copy_from_slice(b"RSD PTR ");
        ram[16] = 64;
        fn seal(b: &mut [u8], index: usize) {
            b[index] = 0;
            b[index] = 0u8.wrapping_sub(b.iter().copied().fold(0u8, u8::wrapping_add));
        }
        fn header(b: &mut [u8], name: &[u8; 4]) {
            b[..4].copy_from_slice(name);
            let n = b.len() as u32;
            b[4..8].copy_from_slice(&n.to_le_bytes());
        }
        seal(&mut ram[..20], 8);
        let root = &mut ram[64..108];
        header(root, b"RSDT");
        root[36..40].copy_from_slice(&128u32.to_le_bytes());
        root[40..44].copy_from_slice(&480u32.to_le_bytes());
        seal(root, 9);
        let f = &mut ram[128..328];
        header(f, b"FACP");
        f[89] = 2;
        f[172] = 1;
        f[173] = 16;
        f[176..178].copy_from_slice(&0x604u16.to_le_bytes());
        f[140..148].copy_from_slice(&640u64.to_le_bytes());
        f[113] = 4;
        f[116] = 1;
        f[117] = 8;
        f[120] = 0xcf;
        f[128] = 6;
        seal(f, 9);
        let h = &mut ram[480..536];
        header(h, b"HPET");
        h[41] = 64;
        h[44..52].copy_from_slice(&0xfed00000u64.to_le_bytes());
        seal(h, 9);
        let name = b"\x08\\_S5_\x12\x06\x02\x0a\x05\x0a\x04";
        let d = &mut ram[640..676 + name.len()];
        header(d, b"DSDT");
        d[36..].copy_from_slice(name);
        seal(d, 9);
        let p = parse(
            |addr, n| ram.get(addr as usize..(addr as usize).checked_add(n)?),
            0,
        )
        .unwrap();
        assert_eq!(p.hpet, Some(0xfed00000));
        assert_eq!(p.pm[0].unwrap().address, 0x604);
        assert_eq!(p.reset.unwrap().1, 6);
        assert_eq!(p.sleep, Some([5, 4]));
        assert_eq!(s5_control(0x1c01, 5), 0x3401);
    }
}
