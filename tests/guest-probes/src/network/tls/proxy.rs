//! Check the expected transcript as its HTTP chunks and SSE events arrive.
use super::*;
use serde_json::{Value, json};

struct Reader<'a> {
    session: &'a mut dyn Session,
    clock: &'a dyn Clock,
    pending: Vec<u8>,
    total: usize,
}
impl Reader<'_> {
    fn more(&mut self) -> usize {
        let mut buf = [0; 512];
        let n = retry(self.clock, || self.session.read(&mut buf)).expect("proxy TLS response");
        self.total += n;
        assert!(self.total <= 32 * 1024, "proxy response limit");
        self.pending.extend_from_slice(&buf[..n]);
        n
    }
    fn line(&mut self) -> Vec<u8> {
        loop {
            if let Some(end) = self.pending.windows(2).position(|pair| pair == b"\r\n") {
                let mut line: Vec<_> = self.pending.drain(..end + 2).collect();
                line.truncate(end);
                return line;
            }
            assert!(self.more() > 0, "incomplete HTTP line");
        }
    }
    fn chunk(&mut self, size: usize) -> Vec<u8> {
        assert!(size <= 16 * 1024, "proxy chunk limit");
        while self.pending.len() < size + 2 {
            assert!(self.more() > 0, "incomplete HTTP chunk");
        }
        let bytes = self.pending.drain(..size).collect();
        assert!(self.line().is_empty(), "HTTP chunk terminator");
        bytes
    }
}
fn check_event(index: usize, event: &[u8]) {
    let data = event.strip_prefix(b"data: ").expect("SSE data");
    if index == 5 {
        assert!(data == b"[DONE]", "missing SSE completion");
        return;
    }
    let value: Value = serde_json::from_slice(data).expect("SSE JSON");
    let choice = &value["choices"][0];
    let ok = match index {
        0 => choice["delta"]["role"] == "assistant",
        1 => choice["delta"]["content"] == "hello ",
        2 => choice["delta"]["content"] == "tls",
        3 => choice["finish_reason"] == "stop",
        4 => {
            value["usage"]["total_tokens"] == 6
                && value["choices"].as_array().is_some_and(Vec::is_empty)
        }
        _ => false,
    };
    assert!(ok, "unexpected mock SSE event");
}

pub fn run(r: &Registry) {
    let config = r.require::<Arc<dyn BootConfig>>().as_ref();
    let clock = r.require::<Arc<dyn Clock>>().as_ref();
    let measure = r.require::<Arc<dyn Measurements>>();
    measure.enable(true);
    let endpoint = local_port(config, "TLS_PROXY_PORT");
    let mut session = open(r, HOST, endpoint).expect("proxy TLS handshake");
    let body = json!({"model": config.get("MODEL_NAME").expect("model name"), "stream": true,
        "messages": [{"role":"user","content":"hello"}], "stream_options": {"include_usage":true}});
    let body = serde_json::to_vec(&body).expect("mock request");
    let head = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nHost: {HOST}:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        endpoint.port,
        body.len()
    );
    send(clock, session.as_mut(), head.as_bytes());
    send(clock, session.as_mut(), &body);
    let mut response = Reader {
        session: session.as_mut(),
        clock,
        pending: Vec::new(),
        total: 0,
    };
    assert!(
        response.line().starts_with(b"HTTP/1.1 200 "),
        "proxy HTTP status"
    );
    let mut chunked = false;
    let mut stream = false;
    loop {
        let line = response.line();
        if line.is_empty() {
            break;
        }
        chunked |= line.eq_ignore_ascii_case(b"transfer-encoding: chunked");
        stream |= line.eq_ignore_ascii_case(b"content-type: text/event-stream");
    }
    assert!(chunked && stream, "expected chunked SSE");
    let mut event = Vec::new();
    let mut count = 0;
    loop {
        let size = response.line();
        let size = usize::from_str_radix(core::str::from_utf8(&size).expect("chunk size"), 16)
            .expect("hex chunk size");
        if size == 0 {
            break;
        }
        event.extend(response.chunk(size));
        while let Some(end) = event.windows(2).position(|w| w == b"\n\n") {
            check_event(count, &event[..end]);
            event.drain(..end + 2);
            count += 1;
        }
    }
    assert!(
        count == 6 && event.is_empty() && response.line().is_empty(),
        "incomplete SSE response"
    );
    assert!(
        response.pending.is_empty() && response.more() == 0,
        "expected orderly TLS EOF"
    );
    let read = response.total;
    retry(clock, || session.close()).expect("proxy TLS close");
    machine::print(format_args!(
        "tls-proxy: status=200 deltas=2 total_tokens=6 done=true\n"
    ));
    report(
        "tls-proxy",
        measure.as_ref(),
        (head.len() + body.len(), read),
    );
}
