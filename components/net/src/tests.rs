use crate::{
    http::{self, BodyDecoder, BodyEncoder, Framing, Request, Response},
    websocket::*,
};
use alloc::{vec, vec::Vec};

#[test]
fn server_handoff_preserves_repeated_headers_and_decoded_body() {
    let wire = b"POST /render?q=2 HTTP/1.1\r\nHost: h\r\nX-View: one\r\nx-VIEW: two\xff\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n\0x\r\n0\r\n\r\n";
    let (head, used) = Request::decode(wire).unwrap().unwrap();
    let mut body = BodyDecoder::new(head.framing().unwrap());
    let mut decoded = Vec::new();
    body.feed(&wire[used..], |b| decoded.extend_from_slice(b))
        .unwrap();
    assert!(body.is_done());
    let request = head.into_iface_request(decoded);
    assert_eq!(request.method, "POST");
    assert_eq!(request.target, "/render?q=2");
    assert_eq!(
        request.headers,
        vec![
            ("Host".into(), b"h".to_vec()),
            ("X-View".into(), b"one".to_vec()),
            ("x-VIEW".into(), b"two\xff".to_vec()),
            ("Transfer-Encoding".into(), b"chunked".to_vec()),
        ]
    );
    assert_eq!(request.body, b"\0x");
}

#[test]
fn chunked_request_preserves_pipeline_and_trailers() {
    let mut request = Request::new("POST", "/chat", "example.test").unwrap();
    request
        .headers
        .append("Transfer-Encoding", b"chunked")
        .unwrap();
    let mut wire = request.encode().unwrap();
    let head_len = wire.len();
    wire.extend_from_slice(b"3;tag=\"example\"\r\nabc\r\n2\r\nde\r\n0\r\nChecksum: ok\r\n\r\n");
    let end = wire.len();
    wire.extend_from_slice(b"GET /next HTTP/1.1\r\nHost: example.test\r\n\r\n");
    for split in 0..head_len {
        assert_eq!(Request::decode(&wire[..split]), Ok(None));
    }
    let (decoded, consumed) = Request::decode(&wire).unwrap().unwrap();
    assert_eq!(decoded, request);
    assert!(decoded.keep_alive());
    for step in [1, 2, 7, wire.len()] {
        let mut body = BodyDecoder::new(decoded.framing().unwrap());
        let mut pos = consumed;
        let mut bytes = Vec::new();
        while !body.is_done() {
            pos += body
                .feed(&wire[pos..(pos + step).min(wire.len())], |b| {
                    bytes.extend_from_slice(b)
                })
                .unwrap();
        }
        assert_eq!(bytes, b"abcde");
        assert_eq!(body.trailers().single("checksum"), Ok(Some(&b"ok"[..])));
        assert_eq!(pos, end);
        assert_eq!(
            Request::decode(&wire[pos..]).unwrap().unwrap().0.target,
            "/next"
        );
    }
}

#[test]
fn response_writer_roundtrips_fixed_chunked_and_eof_delimited_bodies() {
    for (framing, field) in [
        (Framing::Length(5), Some(("Content-Length", "5"))),
        (Framing::Chunked, Some(("Transfer-Encoding", "chunked"))),
        (Framing::UntilClose, None),
    ] {
        let mut response = Response::new(200, "OK");
        if let Some((name, value)) = field {
            response.headers.append(name, value.as_bytes()).unwrap();
        }
        let mut wire = response.encode().unwrap();
        let mut writer = BodyEncoder::new(framing);
        writer.write(b"ab", &mut wire).unwrap();
        writer.write(b"", &mut wire).unwrap();
        writer.write(b"cde", &mut wire).unwrap();
        writer.finish(&mut wire).unwrap();
        let (head, used) = Response::decode(&wire).unwrap().unwrap();
        assert_eq!(head, response);
        assert_eq!(head.keep_alive("GET"), Ok(framing != Framing::UntilClose));
        let mut body = BodyDecoder::new(head.framing("GET").unwrap());
        let mut data = Vec::new();
        assert_eq!(
            body.feed(&wire[used..], |b| data.extend_from_slice(b)),
            Ok(wire.len() - used)
        );
        body.eof().unwrap();
        assert_eq!(data, b"abcde");
    }
}

#[test]
fn framing_errors_and_bodyless_responses() {
    for bad in [
        &b"Content-Length: 2\r\nTransfer-Encoding: chunked"[..],
        b"Content-Length: -1",
        b"Content-Length: 1\r\nContent-Length: 2",
        b"Transfer-Encoding: gzip, chunked",
        b"Bad Header: value",
        b"Host: duplicate",
    ] {
        let wire = [b"POST / HTTP/1.1\r\nHost: h\r\n", bad, b"\r\n\r\n"].concat();
        assert!(Request::decode(&wire).is_err());
    }
    assert!(Request::new("GET", "/\r\nbad", "h").is_err());
    assert!(Request::decode(b"GET / HTTP/1.1\r\n\r\n").is_err());
    assert!(Response::new(200, "OK\r\nbad").encode().is_err());
    let (head, used) =
        Response::decode(b"HTTP/1.1 304 Not Modified\r\nContent-Length: 27\r\n\r\nnext")
            .unwrap()
            .unwrap();
    assert_eq!(head.framing("GET"), Ok(Framing::Empty));
    assert_eq!(
        used,
        b"HTTP/1.1 304 Not Modified\r\nContent-Length: 27\r\n\r\n".len()
    );
    let mut head = Response::new(200, "OK");
    head.headers
        .append("Connection", b"keep-alive, Close")
        .unwrap();
    assert_eq!(head.framing("HEAD"), Ok(Framing::Empty));
    assert_eq!(head.keep_alive("HEAD"), Ok(false));
    for (framing, wire) in [
        (Framing::Chunked, &b"1\r\nx\r\n0\r\n"[..]),
        (Framing::Length(2), b"x"),
    ] {
        let mut body = BodyDecoder::new(framing);
        body.feed(wire, |_| {}).unwrap();
        assert_eq!(body.eof(), Err(http::Error::UnexpectedEof));
    }
    for wire in [
        &b"g\r\n"[..],
        b"1\r\nx!\n",
        b"0\r\nContent-Length: 9\r\n\r\n",
    ] {
        assert!(
            BodyDecoder::new(Framing::Chunked)
                .feed(wire, |_| {})
                .is_err()
        );
    }
}

#[test]
fn websocket_upgrade_matches_rfc_and_leaves_frame_bytes() {
    let wire = b"GET /ws HTTP/1.1\r\nHost: h\r\nUpgrade: WebSocket\r\nConnection: keep-alive, Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n\x89\x80\0\0\0\0";
    let (mut req, used) = Request::decode(wire).unwrap().unwrap();
    let response = accept(&req).unwrap();
    assert_eq!(response.status, 101);
    assert_eq!(
        response.headers.single("Sec-WebSocket-Accept"),
        Ok(Some(&b"s3pPLMBiTxaQ9kYGzzhZRbK+xOo="[..]))
    );
    assert_eq!(response.keep_alive("GET"), Ok(false));
    assert_eq!(
        Frame::decode(&wire[used..], Peer::Client, 125)
            .unwrap()
            .unwrap()
            .0
            .opcode,
        Opcode::Ping
    );
    req.headers.append("Sec-WebSocket-Key", b"other").unwrap();
    assert_eq!(accept(&req), Err(Error::BadHandshake));
}

#[test]
fn websocket_lengths_masking_fragmentation_and_interleaved_controls() {
    for len in [0, 125, 126, 65535, 65536] {
        let frame = Frame {
            fin: true,
            opcode: Opcode::Binary,
            payload: vec![0x5a; len],
        };
        for (peer, mask) in [(Peer::Client, Some([1, 2, 3, 4])), (Peer::Server, None)] {
            let wire = frame.encode(mask).unwrap();
            assert_eq!(Frame::decode(&wire[..wire.len() - 1], peer, len), Ok(None));
            let (decoded, used) = Frame::decode(&wire, peer, len).unwrap().unwrap();
            assert_eq!((decoded, used), (frame.clone(), wire.len()));
        }
    }
    let mut messages = Messages::new(3);
    let text = "海".as_bytes();
    assert_eq!(
        messages.push(Frame {
            fin: false,
            opcode: Opcode::Text,
            payload: text[..1].to_vec()
        }),
        Ok(None)
    );
    assert_eq!(
        messages.push(Frame {
            fin: true,
            opcode: Opcode::Ping,
            payload: vec![42]
        }),
        Ok(Some(Message::Ping(vec![42])))
    );
    assert_eq!(
        messages.push(Frame {
            fin: true,
            opcode: Opcode::Continuation,
            payload: text[1..].to_vec()
        }),
        Ok(Some(Message::Text("海".into())))
    );
    for wire in [
        &b"\x81\x00"[..],
        b"\xc1\x80",
        b"\x09\x80",
        b"\x82\xfe\x00\x02",
        b"\x82\xff\x80\0\0\0\0\0\0\0",
        b"\x88\x81\0\0\0\0x",
        b"\x81\x81\0\0\0\0\xff",
    ] {
        assert!(Frame::decode(wire, Peer::Client, 2048).is_err());
    }
}
