use super::{chat::*, sse};
use alloc::{vec, vec::Vec};
use iface_http::ResponseHead;
use iface_model::{ModelError, Usage};

fn ok_head() -> ResponseHead {
    ResponseHead {
        status: 200,
        headers: vec![(
            "Content-Type".into(),
            b"text/event-stream; charset=utf-8".to_vec(),
        )],
    }
}

#[test]
fn distinguish_request_rejection_from_a_bad_answer_and_recoverable_statuses() {
    let mut head = ok_head();
    for status in [400, 401, 403, 409, 413, 422] {
        head.status = status;
        assert_eq!(
            ChatStream::from_head(&head, None, 1024).err(),
            Some(ModelError::RequestRejected { status })
        );
    }
    for status in [408, 425, 503] {
        head.status = status;
        assert_eq!(
            ChatStream::from_head(&head, None, 1024).err(),
            Some(ModelError::InvalidResponse)
        );
    }
    head.status = 413;
    head.headers.push(("Retry-After".into(), b"10".to_vec()));
    assert_eq!(
        ChatStream::from_head(&head, None, 1024).err(),
        Some(ModelError::InvalidResponse)
    );
}

#[test]
fn sse_lines_bom_utf8_ids_retries_and_eof() {
    let wire = "\u{feff}: heartbeat\rid: a\r\nretry: 1200\n\nevent: update\rdata: 海\r\ndata:\ndata:  x\r\rid: bad\0id\r\ndata: late";
    let mut decoder = sse::Decoder::new(64);
    let mut events = Vec::new();
    for b in wire.as_bytes() {
        events.extend(decoder.feed(core::slice::from_ref(b)).unwrap());
    }
    decoder.eof();
    assert_eq!(
        events,
        vec![sse::Event {
            kind: "update".into(),
            data: "海\n\n x".into(),
            last_event_id: "a".into()
        }]
    );
    assert_eq!(decoder.last_event_id(), "a");
    assert_eq!(decoder.retry_ms(), Some(1200));
    for split in 0..=wire.len() {
        let mut split_decoder = sse::Decoder::new(64);
        let mut actual = split_decoder.feed(&wire.as_bytes()[..split]).unwrap();
        actual.extend(split_decoder.feed(&wire.as_bytes()[split..]).unwrap());
        assert_eq!(actual, events, "split at byte {split}");
    }
    let next = decoder
        .feed(b"event: unused\n\ndata:\n\ndata: new\n\n")
        .unwrap();
    assert_eq!(next.len(), 2);
    assert_eq!((&*next[0].kind, &*next[0].data), ("message", ""));
    assert_eq!((&*next[1].data, &*next[1].last_event_id), ("new", "a"));
    assert!(sse::Decoder::new(8).feed(b"data: 123\n").is_err());
    assert!(
        sse::Decoder::new(10)
            .feed(b"data: 1234\ndata: 1234\ndata: 1\n")
            .is_err()
    );
}

#[test]
fn choice_and_tool_indices_survive_arbitrary_splits_and_usage_follows_finish() {
    let wire = concat!(
        "data: {\"choices\":[{\"index\":1,\"delta\":{\"content\":\"海\"}},",
        "{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":2,\"id\":\"c\",\"function\":{\"name\":\"f\",\"arguments\":\"{\"}}]}}]}\r\n\r\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":2,\"function\":{\"arguments\":\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":8,\"completion_tokens\":3,\"prompt_tokens_details\":{\"cached_tokens\":5}}}\n\n",
        "data: [DONE]\n\n"
    );
    for step in [1, 5, wire.len()] {
        let mut stream = ChatStream::from_head(&ok_head(), None, 4096).unwrap();
        let mut deltas = Vec::new();
        for part in wire.as_bytes().chunks(step) {
            deltas.extend(stream.feed(part).unwrap());
        }
        assert_eq!(
            deltas,
            vec![
                Delta::Text {
                    choice: 1,
                    text: "海".into()
                },
                Delta::Tool {
                    choice: 0,
                    index: 2,
                    id: Some("c".into()),
                    name: Some("f".into()),
                    arguments: Some("{".into())
                },
                Delta::Tool {
                    choice: 0,
                    index: 2,
                    id: None,
                    name: None,
                    arguments: Some("}".into())
                },
                Delta::FinishReason {
                    choice: 0,
                    reason: "tool_calls".into()
                },
                Delta::Usage(Usage {
                    input_tokens: 8,
                    output_tokens: 3,
                    cached_input_tokens: 5
                }),
                Delta::Done
            ]
        );
        stream.end().unwrap();
    }
}

#[test]
fn distinguishes_http_rate_limits_invalid_events_and_incomplete_streams() {
    for (field, delay) in [
        (b"3".as_slice(), Some(3_000_000_000)),
        (b"Sun, 06 Nov 1994 08:49:37 GMT", Some(2_000_000_000)),
        (b"bad", None),
    ] {
        let head = ResponseHead {
            status: 429,
            headers: vec![("rEtRy-AfTeR".into(), field.to_vec())],
        };
        assert_eq!(
            ChatStream::from_head(&head, Some(784111775), 1024).err(),
            Some(ModelError::RateLimited {
                retry_after_ns: delay
            })
        );
    }
    let mut stream = ChatStream::from_head(&ok_head(), None, 1024).unwrap();
    stream.feed(b"data: [DONE]\n").unwrap();
    assert_eq!(stream.end(), Err(ModelError::Transport));
    let mut stream = ChatStream::from_head(&ok_head(), None, 1024).unwrap();
    assert_eq!(
        stream.feed(b"data: {\"error\":\"bad\"}\n\n"),
        Err(ModelError::InvalidResponse)
    );
}
