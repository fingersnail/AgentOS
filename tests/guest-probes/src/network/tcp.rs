use agent_assembly::Registry;
use agent_base::{carriers, machine};
use alloc::{format, sync::Arc};
use iface_platform::{BootConfig, Clock};
use iface_tcp::{Connection, Endpoint, Tcp, TcpError};

fn retry<T>(clock: &dyn Clock, mut op: impl FnMut() -> Result<T, TcpError>) -> T {
    let deadline = clock.now_ns() + 8_000_000_000;
    loop {
        match op() {
            Ok(value) => return value,
            Err(TcpError::Busy) => {}
            Err(e) => panic!("TCP: {e:?}"),
        }
        assert!(clock.now_ns() < deadline, "TCP timeout");
        carriers::yield_now();
    }
}
fn write_all(stream: &mut dyn Connection, clock: &dyn Clock, mut data: &[u8]) {
    while !data.is_empty() {
        let n = retry(clock, || stream.write(data));
        data = &data[n..];
    }
}
fn read_exact(stream: &mut dyn Connection, clock: &dyn Clock, mut data: &mut [u8]) {
    while !data.is_empty() {
        let n = retry(clock, || stream.read(data));
        assert_ne!(n, 0, "early EOF");
        data = &mut data[n..];
    }
}
pub fn client(r: &Registry) {
    let tcp = r.require::<Arc<dyn Tcp>>();
    let clock = r.require::<Arc<dyn Clock>>().as_ref();
    let mut conn = tcp
        .connect(Endpoint {
            address: [10, 0, 2, 2],
            port: 18081,
        })
        .unwrap();
    let body = r#"{"model":"mock","messages":[{"role":"user","content":"tcp"}],"stream":true}"#;
    let request = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nHost: 10.0.2.2\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    write_all(conn.as_mut(), clock, request.as_bytes());
    let mut status = [0; 15];
    read_exact(conn.as_mut(), clock, &mut status);
    assert_eq!(&status, b"HTTP/1.1 200 OK");
    machine::print(format_args!(
        "tcp-client: 10.0.2.2:18081 HTTP/1.1 200 OK\ntcp-client: ok\n"
    ));
}
pub fn server(r: &Registry) {
    let tcp = r.require::<Arc<dyn Tcp>>();
    let clock = r.require::<Arc<dyn Clock>>().as_ref();
    let mut listener = tcp
        .listen(
            Endpoint {
                address: [0; 4],
                port: 8080,
            },
            2,
        )
        .unwrap();
    machine::print(format_args!("tcp-server: listening\n"));
    let mut conn = retry(clock, || listener.accept()?.ok_or(TcpError::Busy));
    let mut msg = [0; 9];
    read_exact(conn.as_mut(), clock, &mut msg);
    assert_eq!(&msg, b"host ping");
    write_all(conn.as_mut(), clock, b"guest pong");
    let mut ack = [0; 1];
    read_exact(conn.as_mut(), clock, &mut ack);
    assert_eq!(&ack, b"!");
    conn.close().unwrap();
    machine::print(format_args!(
        "tcp-server: host ping / guest pong\ntcp-server: ok\n"
    ));
}

pub fn idle_reply(r: &Registry) {
    let clock = r.require::<Arc<dyn Clock>>().as_ref();
    let port = r
        .require::<Arc<dyn BootConfig>>()
        .get("TCP_IDLE_TEST_PORT")
        .unwrap()
        .parse()
        .unwrap();
    let mut stream = r
        .require::<Arc<dyn Tcp>>()
        .connect(Endpoint {
            address: [10, 0, 2, 2],
            port,
        })
        .unwrap();
    write_all(stream.as_mut(), clock, b"wait for reply\n");
    let start = clock.now_ns();
    let mut reply = [0; 24];
    let mut received = 0;
    while received < reply.len() {
        match stream.read(&mut reply[received..]) {
            Ok(0) => panic!("early EOF after {received} bytes"),
            Ok(count) => received += count,
            Err(TcpError::Busy) => {
                assert!(
                    clock.now_ns() - start < 155_000_000_000,
                    "missing idle reply"
                );
                // The network pump and local deadline interrupts continue to run.
                let next = clock.now_ns() + 20_000_000;
                carriers::idle_until(|| clock.now_ns() >= next);
            }
            Err(error) => panic!("idle TCP read: {error:?}"),
        }
    }
    assert_eq!(&reply, b"complete delayed reply!\n");
    machine::print(format_args!(
        "tcp-idle-reply: elapsed_ns={} bytes={received}\ntcp-idle-reply: ok\n",
        clock.now_ns() - start
    ));
}
