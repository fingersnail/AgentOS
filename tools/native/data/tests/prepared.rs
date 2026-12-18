//! Exercise only the public interface used by a workspace dispatcher.
use std::cell::Cell;
use wagent_native_data::{
    LIMIT, NativeFile, NativeRequest, NativeResponse, Result, Stream, codec, prepare, sql::Pages,
};

const BLOCK: usize = 32 * 1024;

#[derive(Default)]
struct Input {
    data: Vec<u8>,
    read: Cell<usize>,
    fault_at: Option<usize>,
}

impl Pages for Input {
    fn size(&self) -> u64 {
        self.data.len() as u64
    }
    fn read_exact_at(&self, offset: u64, into: &mut [u8]) -> Result<()> {
        let pos = self.read.get();
        assert_eq!(offset, pos as u64);
        assert!(!into.is_empty() && into.len() <= BLOCK);
        if self.fault_at == Some(pos) {
            return Err("stale revision".into());
        }
        into.copy_from_slice(&self.data[pos..pos + into.len()]);
        self.read.set(pos + into.len());
        Ok(())
    }
}

fn argv(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

fn paged(args: &[&str], input: &Input, cancel: &dyn Fn() -> bool) -> Result<NativeResponse> {
    let args = argv(args);
    let p = prepare(&args).unwrap();
    let Some(Stream::Pages(filter)) = p.stream() else {
        panic!("{args:?}")
    };
    assert_eq!(filter.path(), "rows");
    filter.run(input, cancel)
}

#[test]
fn borrowed_route_and_ordinary_command_agree() {
    let mut data = vec![b'.'; BLOCK - 4];
    data.extend_from_slice(b"\nfoo#LONG\t42\0\nword\rmore\nlast");
    for a in [
        &["/bin/grep", "-nefoo", "rows"][..],
        &["fgrep", "-e", "-H", "rows"],
        &["rg", "-o", "word|last", "--", "rows"],
        &["egrep", "-im1", "F.O", "rows"],
        &["grep", "-n", "last", "rows"],
        &["grep", "-cm0", "hit", "rows"],
        &["grep", "[", "rows"],
        &["wc", "-l", "rows"],
        &["wc", "-L", "rows"],
        &["wc", "-w", "rows"],
        &["wc", "-c", "rows"],
    ] {
        let args = argv(a);
        let plan = prepare(&args).unwrap();
        let inputs = plan.inputs(b"").unwrap();
        let Some(Stream::Pages(f)) = plan.stream() else {
            panic!("{args:?}")
        };
        assert_eq!(inputs.files, [f.path()]);
        assert!(!inputs.reads_stdin);
        let pages = Input {
            data: data.clone(),
            ..Default::default()
        };
        let result = f.run(&pages, &|| false).unwrap();
        let r = NativeRequest {
            v: 1,
            cwd: "/".into(),
            files: [(
                "/rows".into(),
                NativeFile {
                    mode: 0o400,
                    data: data.clone(),
                },
            )]
            .into(),
            ..Default::default()
        };
        assert_eq!(plan.invoke(r, Default::default()), result, "{a:?}");
    }
}

#[test]
fn staging_is_still_required_for_non_streaming_modes() {
    for a in [
        &["grep", "x"][..],
        &["grep", "x", "-"],
        &["grep", "x", "a", "b"],
        &["grep", "-f-", "rows"],
        &["grep", "-ffile", "rows"],
        &["grep", "--with-filename", "x", "rows"],
        &["grep", "-l", "x", "rows"],
        &["grep", "-m"],
        &["grep", "-efoo", ""],
        &["wc", "-l", "-"],
        &["wc", "-m", "rows"],
        &["wc", "-cl", "rows"],
        &["wc", "-?", "rows"],
        &["gzip", "-c", "a"],
        &["gzip", "-d", "a.gz"],
        &["gunzip", "a.gz"],
        &["gzip", "-ct"],
        &["gzip", "--test"],
        &["zcat", "a", "b"],
        &["zcat", "--keep", "a"],
        &["zcat", "-n", "a"],
        &["gzip", "-dc6", "a"],
        &["zcat", "-?"],
    ] {
        assert!(prepare(&argv(a)).unwrap().stream().is_none(), "{a:?}");
    }
    let mut args = argv(&["grep", "x", "rows"]);
    args[1] = "x".repeat(65537);
    assert!(prepare(&args).unwrap().stream().is_none());
}

#[test]
fn demand_drives_reads_and_preserves_line_boundaries() {
    let mut input = Input::default();
    input.data = b"hit\tbar\n".repeat(LIMIT);
    for (args, bytes, stdout) in [
        (&["wc", "-c", "rows"][..], 0, "8388608 rows\n"),
        (&["wc", "-w", "rows"], 8 * LIMIT, "2097152 rows\n"),
        (&["grep", "-q", "hit", "rows"], BLOCK, ""),
        (&["grep", "-m1", "hit", "rows"], BLOCK, "hit\tbar\n"),
        (&["grep", "-c", "hit", "rows"], 8 * LIMIT, "1048576\n"),
    ] {
        input.read.set(0);
        let result = paged(args, &input, &|| false).unwrap();
        assert_eq!(
            (result.status, result.stdout.as_slice()),
            (0, stdout.as_bytes())
        );
        assert_eq!(input.read.get(), bytes);
    }
    input.read.set(0);
    let result = paged(&["grep", "-cm0", "hit", "rows"], &input, &|| false).unwrap();
    assert_eq!(result.status, 1);
    assert!(result.stdout.is_empty());
    assert_eq!(input.read.get(), 0);
}

#[test]
fn failed_page_is_never_eof_and_a_single_interrupt_aborts() {
    for args in [&["grep", "^a+$", "rows"][..], &["wc", "-L", "rows"]] {
        let mut input = Input {
            data: vec![b'a'; 3 * BLOCK],
            fault_at: Some(BLOCK),
            ..Default::default()
        };
        assert_eq!(
            paged(args, &input, &|| false).unwrap_err(),
            "stale revision"
        );
        input.read.set(0);
        input.fault_at = None;
        let once = Cell::new(false);
        let r = paged(args, &input, &|| {
            input.read.get() >= BLOCK && !once.replace(true)
        })
        .unwrap();
        assert_eq!(input.read.get(), BLOCK);
        assert_eq!(r.status, 130);
        assert!(r.stdout.is_empty());
        assert_eq!(r.stderr, b"cancelled\n");
        input.read.set(0);
        assert_eq!(paged(args, &input, &|| true).unwrap().status, 130);
        assert_eq!(input.read.get(), 0);
    }
}

#[test]
fn grep_limits_discard_partial_output() {
    for data in [vec![b'x'; LIMIT + 1], b"x\n".repeat(LIMIT / 2 + 1)] {
        let input = Input {
            data,
            ..Default::default()
        };
        let r = paged(&["grep", "x", "rows"], &input, &|| false).unwrap();
        assert!(r.stdout.is_empty());
        assert_eq!(r.status, 2);
        assert_eq!(r.stderr, b"grep: output limit\n");
    }
    let input = Input {
        data: b"x\n".repeat(LIMIT / 2),
        ..Default::default()
    };
    let r = paged(&["grep", "x", "rows"], &input, &|| false).unwrap();
    assert_eq!(r.status, 0);
    assert_eq!(r.stdout, input.data);
}

#[test]
fn direct_inflate_is_a_single_stdout_source() {
    for (a, path) in [
        (&["gzip", "-d"][..], "-"),
        (&["gzip", "--stdout", "--decompress", "x"], "x"),
        (&["/bin/gunzip", "-"], "-"),
        (&["gunzip", "-c", "x"], "x"),
        (&["zcat", "x"], "x"),
        (&["gzip", "-cd", "-"], "-"),
    ] {
        let args = argv(a);
        let plan = prepare(&args).unwrap();
        let Some(Stream::Gunzip { input }) = plan.stream() else {
            panic!("{args:?}")
        };
        assert_eq!(input, path);
        assert_eq!(plan.inputs(b"").unwrap().reads_stdin, path == "-");
        let compressed = codec::gzip(b"abc\0", 6).unwrap();
        let mut r = NativeRequest {
            v: 1,
            cwd: "/".into(),
            ..Default::default()
        };
        let mut bytes = Vec::new();
        codec::gunzip_into(&compressed, 4, &|| false, |b| {
            bytes.extend_from_slice(b);
            Ok(())
        })
        .unwrap();
        if input == "-" {
            r.stdin = compressed;
        } else {
            r.files.insert(
                format!("/{input}"),
                NativeFile {
                    mode: 0o400,
                    data: compressed,
                },
            );
        }
        let ordinary = plan.invoke(r, Default::default());
        assert_eq!(ordinary.status, 0);
        assert_eq!(ordinary.stdout, bytes);
        assert!(ordinary.writes.is_empty() && ordinary.removes.is_empty());
    }
}
