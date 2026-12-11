#![forbid(unsafe_code)]

//! Host assembly: use the real net codecs on loopback and a memory-only echo Agent.

mod echo;
#[path = "../../dev/host.rs"]
mod host;

use agent_net::{
    http,
    websocket::{self, Frame, Message, Messages, Opcode, Peer},
};
use echo::{Echo, SharedEcho};
use iface_http::SocketMessage;
use std::{
    env,
    fmt::Debug,
    io::{self, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    sync::{Arc, Mutex},
    thread,
};
use webgw::records::{WebRecords, WebType};
use webgw::{
    http::{HttpAction, route},
    protocol::MAX_COMMAND_BYTES,
};

fn invalid(error: impl Debug) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("{error:?}"))
}

fn read_more(socket: &mut TcpStream, buffer: &mut Vec<u8>) -> io::Result<bool> {
    let mut chunk = [0u8; 8192];
    let size = socket.read(&mut chunk)?;
    buffer.extend_from_slice(&chunk[..size]);
    Ok(size != 0)
}

fn send_frame(socket: &Mutex<TcpStream>, opcode: Opcode, payload: Vec<u8>) -> io::Result<()> {
    let wire = Frame {
        fin: true,
        opcode,
        payload,
    }
    .encode(None)
    .map_err(invalid)?;
    socket.lock().expect("socket lock").write_all(&wire)
}

fn incoming(
    socket: &mut TcpStream,
    buffer: &mut Vec<u8>,
    writer: &Mutex<TcpStream>,
    shared: &SharedEcho,
    peer: u64,
) -> io::Result<()> {
    let mut messages = Messages::new(MAX_COMMAND_BYTES);
    loop {
        let Some((frame, used)) =
            Frame::decode(buffer, Peer::Client, MAX_COMMAND_BYTES).map_err(invalid)?
        else {
            if !read_more(socket, buffer)? {
                return Ok(());
            }
            continue;
        };
        buffer.drain(..used);
        match messages.push(frame).map_err(invalid)? {
            Some(Message::Text(text)) => echo::submit(shared, peer, SocketMessage::Text(text)),
            Some(Message::Binary(bytes)) => {
                echo::submit(shared, peer, SocketMessage::Binary(bytes))
            }
            Some(Message::Ping(bytes)) => send_frame(writer, Opcode::Pong, bytes)?,
            Some(Message::Close(bytes)) => return send_frame(writer, Opcode::Close, bytes),
            Some(Message::Pong(_)) | None => {}
        }
    }
}

fn conversation(mut socket: TcpStream, mut buffer: Vec<u8>, shared: &SharedEcho) -> io::Result<()> {
    let writer = Mutex::new(socket.try_clone()?);
    let (peer, updates) = shared
        .lock()
        .expect("echo lock")
        .subscribe()
        .map_err(invalid)?;
    thread::scope(|scope| {
        // Independent writes let progress reach idle browsers. The mutex also
        // serializes control frames with application frames on this connection.
        let output = scope.spawn(|| -> io::Result<()> {
            for event in updates {
                let SocketMessage::Text(text) = event.socket_message().map_err(invalid)? else {
                    unreachable!()
                };
                if let Err(error) = send_frame(&writer, Opcode::Text, text.into_bytes()) {
                    let _ = writer.lock().expect("socket lock").shutdown(Shutdown::Both);
                    return Err(error);
                }
            }
            Ok(())
        });
        let input = incoming(&mut socket, &mut buffer, &writer, shared, peer);
        shared.lock().expect("echo lock").unsubscribe(peer);
        let _ = socket.shutdown(Shutdown::Both);
        input.and(output.join().expect("socket writer"))
    })
}

fn serve(mut socket: TcpStream, shared: &SharedEcho) -> io::Result<()> {
    socket.set_nodelay(true)?;
    let mut buffer = Vec::new();
    let head = loop {
        if let Some((head, used)) = http::Request::decode(&buffer).map_err(invalid)? {
            buffer.drain(..used);
            break head;
        }
        if !read_more(&mut socket, &mut buffer)? {
            return Ok(());
        }
    };
    let mut decoder = http::BodyDecoder::new(head.framing().map_err(invalid)?);
    let mut body = Vec::new();
    while !decoder.is_done() {
        let used = decoder
            .feed(&buffer, |bytes| body.extend_from_slice(bytes))
            .map_err(invalid)?;
        if body.len() > MAX_COMMAND_BYTES {
            return Err(invalid("HTTP body too large"));
        }
        buffer.drain(..used);
        if !decoder.is_done() && !read_more(&mut socket, &mut buffer)? {
            decoder.eof().map_err(invalid)?;
        }
    }
    let request = head.clone().into_iface_request(body);
    let action = route(&request, shared.lock().expect("echo lock").records());
    match action {
        HttpAction::Respond(head, body) => {
            let mut response = http::Response::new(head.status, "");
            for (key, value) in head.headers {
                response.headers.append(&key, &value).map_err(invalid)?;
            }
            response
                .headers
                .append("Connection", b"close")
                .map_err(invalid)?;
            socket.write_all(&response.encode().map_err(invalid)?)?;
            socket.write_all(&body)
        }
        HttpAction::Upgrade => {
            let reply = websocket::accept(&head).map_err(invalid)?;
            socket.write_all(&reply.encode().map_err(invalid)?)?;
            conversation(socket, buffer, shared)
        }
    }
}

fn main() -> io::Result<()> {
    let port: u16 = env::args()
        .nth(1)
        .unwrap_or_else(|| "8765".into())
        .parse()
        .map_err(invalid)?;
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    println!("Agent OS Preview http://{}/", listener.local_addr()?);
    let shared = Arc::new(Mutex::new(Echo::new().map_err(invalid)?));
    for connection in listener.incoming() {
        let socket = connection?;
        let shared = Arc::clone(&shared);
        thread::spawn(move || {
            if let Err(error) = serve(socket, &shared)
                && !matches!(
                    error.kind(),
                    io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                )
            {
                eprintln!("preview: {error}");
            }
        });
    }
    Ok(())
}
