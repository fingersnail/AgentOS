use super::discipline::*;

#[test]
fn canonical_records_preserve_eof_and_partial_reads() {
    let mut tty = Discipline::default();
    let mut data = [0; 8];
    assert_eq!(tty.write_master(b"one\x04\x04two\r"), 9);
    assert_eq!(tty.read_slave(&mut data[..2]), 2);
    assert_eq!(&data[..2], b"on");
    assert_eq!(tty.read_slave(&mut data), 1);
    assert_eq!(data[0], b'e');
    assert!(tty.input_ready(data.len()));
    assert_eq!(tty.read_slave(&mut data), 0);
    assert_eq!(tty.read_slave(&mut data), 4);
    assert_eq!(&data[..4], b"two\n");
    assert!(!tty.input_ready(1));
}

#[test]
fn changing_to_raw_releases_pending_input_and_preserves_settings() {
    let mut tty = Discipline::default();
    assert_eq!(tty.write_master(b"abc"), 3);
    assert!(!tty.input_ready(1));
    let mut raw = tty.termios.encode();
    raw[12..16].copy_from_slice(&0_u32.to_le_bytes());
    tty.configure(Termios::decode(&raw), false);
    assert_eq!(tty.termios.encode(), raw);
    let mut result = [0; 3];
    assert!(tty.input_ready(result.len()));
    assert_eq!(tty.read_slave(&mut result), 3);
    assert_eq!(&result, b"abc");
}
