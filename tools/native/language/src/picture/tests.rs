use super::*;
use sha2::{Digest, Sha256};

fn image(width: usize, height: usize, mode: &'static str) -> Picture {
    let data = (0..width * height * mode.len())
        .map(|i| (89 * i + i / 9) as u8)
        .collect::<Vec<_>>();
    Picture {
        width,
        height,
        mode,
        data: data.into(),
        source: None,
    }
}

#[test]
fn png_to_jfif_matches_full_stream() {
    // Independent Pillow reference: Image.frombytes(mode, size, pixels)
    // .convert(mode.rstrip("A")).save(stream, "JPEG", quality=q).
    for (w, h, mode, q, digest) in [
        (
            1,
            1,
            "L",
            1,
            "fbe0a07bcb25ac69dabca931ac1a03964828ad4b28ce33c317f1ff9193f34b76",
        ),
        (
            17,
            18,
            "RGB",
            90,
            "61d362a5137eaa0fb1546f183762c2c1860efa15c585bf8c24cfd799260da812",
        ),
        (
            7,
            21,
            "RGB",
            75,
            "bfed5bf81bf8a1f6637ec671df4f5a5a24a081180c048fa8f72db5f241d20279",
        ),
        (
            22,
            21,
            "L",
            100,
            "3023be4605be054a1bf9e342cfe16c7f38a0d7d2788ccd23607bc346c3288701",
        ),
        (
            23,
            14,
            "RGBA",
            50,
            "1bf2bb9e57edd5f01d49316cc2158b4db7da35ff6c4da51b420a1e4617e5ae03",
        ),
        (
            32,
            25,
            "LA",
            17,
            "d144b65b523109d2fccd56fce401ba5b6f56c02e87049320ae9d3c0d54322a1e",
        ),
    ] {
        let original = image(w, h, mode);
        let decoded = Picture::load(&original.png().unwrap()).unwrap();
        assert_eq!(decoded.data, original.data);
        if mode.ends_with('A') {
            assert!(jpeg::encode(&decoded, q, || Ok(())).is_err());
        }
        let converted = decoded
            .convert(mode.trim_end_matches('A'), || Ok(()))
            .unwrap();
        let output = jpeg::encode(&converted, q, || Ok(())).unwrap();
        assert_eq!(
            format!("{:x}", Sha256::digest(&output)),
            digest,
            "{mode} {w}x{h} q={q}"
        );
        let roundtrip = Picture::load(&output).unwrap();
        assert_eq!((roundtrip.width, roundtrip.height), (w, h));
    }
}

#[test]
fn corrupt_or_truncated_input_is_rejected() {
    let im = image(19, 16, "RGB");
    let mut png = im.png().unwrap();
    assert!(Picture::load(&png[..png.len() - 1]).is_err());
    png[19] ^= 1;
    assert!(Picture::load(&png).is_err());
    let jpeg = jpeg::encode(&im, 75, || Ok(())).unwrap();
    assert!(Picture::load(&jpeg[..jpeg.len() - 2]).is_err());
    assert!(Picture::load(b"\xff\xd8\xff\x00\xff\xd9").is_err());
}

#[test]
fn cancellation_interrupts_processing_without_publishing() {
    let im = image(256, 256, "RGB");
    let mut calls = 0;
    let interrupted = jpeg::encode(&im, 90, || {
        calls += 1;
        if calls == 4 {
            Err("KeyboardInterrupt".into())
        } else {
            Ok(())
        }
    });
    assert!(interrupted.is_err());
    assert_eq!(calls, 4);
    assert!(im.convert("L", || Err("KeyboardInterrupt".into())).is_err());
    let request = NativeRequest {
        v: 1,
        cwd: "/app".into(),
        argv: vec![
            "python3".into(),
            "-c".into(),
            "from PIL import Image\nImage.open('src.png').save('out.jpg')".into(),
        ],
        files: [(
            "/app/src.png".into(),
            NativeFile {
                mode: 0o644,
                data: im.png().unwrap(),
            },
        )]
        .into(),
        ..Default::default()
    };
    let count = core::cell::Cell::new(0);
    let cancel = || {
        count.set(count.get() + 1);
        count.get() >= 100
    };
    let response = invoke_native(
        request,
        Context {
            cancelled: &cancel,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(count.get() >= 100);
    assert_ne!(response.status, 0);
    assert!(response.writes.is_empty());
}
