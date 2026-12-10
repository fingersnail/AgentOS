use alloc::collections::VecDeque;
use alloc::vec::Vec;

// Linux's x86-64 TCGETS/TCSETS layout has four flags, c_line and 19 c_cc bytes.
pub const TERMIOS_SIZE: usize = 36;
const CAPACITY: usize = 65536;
const MAX_CANON: usize = 4096;
const IGNCR: u32 = 0x80;
const ICRNL: u32 = 0x100;
const INLCR: u32 = 0x40;
const OPOST: u32 = 1;
const ONLCR: u32 = 4;
const ICANON: u32 = 2;
const ECHO: u32 = 8;
const ECHOE: u32 = 16;
const ECHOK: u32 = 32;
const ECHONL: u32 = 64;
const ECHOCTL: u32 = 512;
const ERASE: usize = 2;
const KILL: usize = 3;
const EOF: usize = 4;
const MIN: usize = 6;
const EOL: usize = 11;

#[derive(Clone)]
pub struct Termios {
    flags: [u32; 4],
    line: u8,
    chars: [u8; 19],
}

impl Default for Termios {
    fn default() -> Self {
        Self {
            flags: [0x500, 5, 0xbf, 0x8a3b],
            line: 0,
            chars: [
                3, 28, 127, 21, 4, 0, 1, 0, 17, 19, 26, 0, 18, 15, 23, 22, 0, 0, 0,
            ],
        }
    }
}

impl Termios {
    pub fn encode(&self) -> [u8; TERMIOS_SIZE] {
        let mut bytes = [0; TERMIOS_SIZE];
        for (dest, flag) in bytes[..16].chunks_exact_mut(4).zip(self.flags) {
            dest.copy_from_slice(&flag.to_le_bytes());
        }
        bytes[16] = self.line;
        bytes[17..].copy_from_slice(&self.chars);
        bytes
    }

    pub fn decode(bytes: &[u8; TERMIOS_SIZE]) -> Self {
        let mut flags = [0; 4];
        for (flag, src) in flags.iter_mut().zip(bytes[..16].chunks_exact(4)) {
            *flag = u32::from_le_bytes(src.try_into().unwrap());
        }
        Self {
            flags,
            line: bytes[16],
            chars: bytes[17..].try_into().unwrap(),
        }
    }

    fn canonical(&self) -> bool {
        self.flags[3] & ICANON != 0
    }

    fn control(&self, byte: u8, index: usize) -> bool {
        byte != 0 && byte == self.chars[index]
    }
}

#[derive(Default)]
pub struct Discipline {
    pub termios: Termios,
    output: VecDeque<u8>,
    input: VecDeque<u8>,
    // Each entry gives the unread bytes in a completed canonical record. A
    // zero-length entry represents VEOF typed at the start of a line.
    records: VecDeque<usize>,
    editing: Vec<u8>,
}

impl Discipline {
    pub fn configure(&mut self, settings: Termios, flush: bool) {
        if flush {
            self.clear_input();
        } else if self.termios.canonical() != settings.canonical() {
            self.records.clear();
            self.input.extend(self.editing.drain(..));
            if settings.canonical() && !self.input.is_empty() {
                self.records.push_back(self.input.len());
            }
        }
        self.termios = settings;
    }

    pub fn clear_input(&mut self) {
        self.editing.clear();
        self.input.clear();
        self.records.clear();
    }

    pub fn clear_output(&mut self) {
        self.output.clear();
    }

    pub fn input_ready(&self, count: usize) -> bool {
        if self.termios.canonical() {
            !self.records.is_empty()
        } else {
            self.input.len() >= count.min(usize::from(self.termios.chars[MIN]))
        }
    }

    pub fn input_len(&self) -> usize {
        self.input.len()
    }

    pub fn output_len(&self) -> usize {
        self.output.len()
    }

    pub fn output_space(&self) -> usize {
        CAPACITY - self.output.len()
    }

    pub fn input_space(&self) -> bool {
        self.input.len() + self.editing.len() + self.records.len() < CAPACITY - 1
    }

    fn output_byte(&mut self, byte: u8) {
        if byte == b'\n' && self.termios.flags[1] & (OPOST | ONLCR) == OPOST | ONLCR {
            self.output.push_back(b'\r');
        }
        self.output.push_back(byte);
    }

    pub fn write_slave(&mut self, bytes: &[u8]) -> usize {
        let mut n = 0;
        for &byte in bytes {
            let needed =
                if byte == b'\n' && self.termios.flags[1] & (OPOST | ONLCR) == OPOST | ONLCR {
                    2
                } else {
                    1
                };
            if self.output_space() < needed {
                break;
            }
            self.output_byte(byte);
            n += 1;
        }
        n
    }

    fn echo(&mut self, byte: u8) {
        let flags = self.termios.flags[3];
        if flags & ECHO == 0 {
            if byte == b'\n' && self.termios.canonical() && flags & ECHONL != 0 {
                self.output_byte(byte);
            }
        } else if flags & ECHOCTL != 0
            && (byte < 32 || byte == 127)
            && !matches!(byte, b'\n' | b'\t')
        {
            self.output.extend([b'^', byte ^ 0x40]);
        } else {
            self.output_byte(byte);
        }
    }

    fn input_byte(&mut self, mut byte: u8) {
        let flags = self.termios.flags[0];
        if byte == b'\r' {
            if flags & IGNCR != 0 {
                return;
            }
            if flags & ICRNL != 0 {
                byte = b'\n';
            }
        } else if byte == b'\n' && flags & INLCR != 0 {
            byte = b'\r';
        }
        if !self.termios.canonical() {
            self.echo(byte);
            self.input.push_back(byte);
        } else if self.termios.control(byte, ERASE) {
            if self.editing.pop().is_some() && self.termios.flags[3] & ECHO != 0 {
                if self.termios.flags[3] & ECHOE != 0 {
                    self.output.extend([8, b' ', 8]);
                } else {
                    self.echo(byte);
                }
            }
        } else if self.termios.control(byte, KILL) {
            self.editing.clear();
            self.echo(byte);
            if self.termios.flags[3] & (ECHO | ECHOK) == ECHO | ECHOK {
                self.output_byte(b'\n');
            }
        } else if self.termios.control(byte, EOF)
            || byte == b'\n'
            || self.termios.control(byte, EOL)
        {
            if !self.termios.control(byte, EOF) {
                self.echo(byte);
                self.editing.push(byte);
            }
            self.records.push_back(self.editing.len());
            self.input.extend(self.editing.drain(..));
        } else if self.editing.len() < MAX_CANON - 1 {
            self.echo(byte);
            self.editing.push(byte);
        }
    }

    pub fn write_master(&mut self, bytes: &[u8]) -> usize {
        let mut n = 0;
        for &byte in bytes {
            // A canonical edit can echo up to four bytes, including ONLCR.
            if !self.input_space()
                || (self.termios.flags[3] & (ECHO | ECHONL) != 0 && self.output_space() < 4)
            {
                break;
            }
            self.input_byte(byte);
            n += 1;
        }
        n
    }

    pub fn read_slave(&mut self, out: &mut [u8]) -> usize {
        let n = out
            .len()
            .min(self.records.front().copied().unwrap_or(self.input.len()));
        for (dest, byte) in out.iter_mut().zip(self.input.drain(..n)) {
            *dest = byte;
        }
        if let Some(record) = self.records.front_mut() {
            *record -= n;
            if *record == 0 {
                self.records.pop_front();
            }
        }
        n
    }

    pub fn read_master(&mut self, out: &mut [u8]) -> usize {
        let n = out.len().min(self.output.len());
        for (dest, byte) in out.iter_mut().zip(self.output.drain(..n)) {
            *dest = byte;
        }
        n
    }
}
