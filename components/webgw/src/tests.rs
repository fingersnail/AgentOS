use alloc::boxed::Box;
use alloc::{
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use iface_display::{DisplayAsset, DisplayAssets, DisplayLink, ProjectionKind};
use iface_display::gateway::{CommandError, GatewayCommand, Update};
use iface_http::{Error as HttpError, Responder, WebSocket};
use iface_http::{Request, ResponseHead, SocketMessage};
use iface_kernel::Value;
use iface_object::{ObjectError, ObjectId, ObjectVersion};
use serde_json::{Value as Json, json};

use crate::{
    http::{HttpAction, SOCKET_PATH, route},
    protocol::{BrowserAction, MAX_COMMAND_BYTES, Uploads},
};

const ID: &str = "display_1234567890abcdef1234567890abcdef";

fn revision() -> ObjectVersion {
    ObjectVersion {
        id: ObjectId {
            kind: "display".into(),
            random: 0x1234567890abcdef1234567890abcdef,
        },
        version: u64::MAX,
    }
}

fn reference() -> Json {
    json!({"id": ID, "version": "18446744073709551615"})
}
fn read_command(message: SocketMessage, current: Option<&ObjectVersion>) -> Result<Option<(u32, GatewayCommand)>, CommandError> {
    crate::protocol::receive(message, |display| Ok(Some(display) == current), &mut Uploads::new(Default::default()))
        .map(|row| row.map(|(id, action)| match action {
            BrowserAction::Execute(command) => (id, command),
            BrowserAction::Acknowledge => panic!("expected a browser command"),
        }))
}

fn command(value: Json) -> SocketMessage {
    SocketMessage::Text(json!({"request": 17, "command": value}).to_string())
}

struct Packages;

impl DisplayAssets for Packages {
    fn asset(&self, display: &ObjectVersion, path: &str) -> Result<DisplayAsset, ObjectError> {
        if display != &revision() {
            return Err(ObjectError::NotFound);
        }
        match path {
            "assets/数 据.bin" => Ok(DisplayAsset {
                media_type: "application/octet-stream".into(),
                body: vec![0, 255, 64],
            }),
            "bad.mime" => Ok(DisplayAsset {
                media_type: "text/plain\r\nX: 1".into(),
                body: Vec::new(),
            }),
            _ => Err(ObjectError::NotFound),
        }
    }
}

fn http(method: &str, target: &str) -> Request {
    Request {
        method: method.into(),
        target: target.into(),
        headers: Vec::new(),
        body: Vec::new(),
    }
}
fn response(req: &Request) -> (ResponseHead, Vec<u8>) {
    match route(req, &Packages) {
        HttpAction::Respond(head, body) => (head, body),
        HttpAction::Upgrade => panic!("expected HTTP response"),
    }
}
fn header<'a>(head: &'a ResponseHead, name: &str) -> &'a [u8] {
    head.headers
        .iter()
        .find(|(key, _)| key == name)
        .expect(name)
        .1
        .as_slice()
}

#[test]
fn static_resources_and_head_match_get() {
    for (path, mime) in [
        ("/?source=preview", "text/html"),
        ("/ui.css", "text/css"),
        ("/ui.js", "text/javascript"),
        ("/attachments.mjs", "text/javascript"),
        ("/display-bridge.js", "text/javascript"),
    ] {
        let (get, bytes) = response(&http("GET", path));
        assert_eq!(get.status, 200);
        assert!(header(&get, "Content-Type").starts_with(mime.as_bytes()));
        assert_eq!(
            header(&get, "Content-Length"),
            format!("{}", bytes.len()).as_bytes()
        );
        assert!(!bytes.is_empty());
        let (head, empty) = response(&http("HEAD", path));
        assert_eq!(get, head);
        assert!(empty.is_empty());
    }
    assert_eq!(response(&http("POST", "/")).0.status, 405);
    assert_eq!(response(&http("GET", "/not-found")).0.status, 404);
}

#[test]
fn a_busy_responder_can_retry_the_same_response() {
    struct BusyOnce(bool);
    impl Responder for BusyOnce {
        fn respond(&mut self, head: &ResponseHead, body: &[u8]) -> Result<(), HttpError> {
            assert_eq!(head.status, 200);
            assert_eq!(body, [0, 255, 64]);
            if core::mem::take(&mut self.0) {
                Err(HttpError::Busy)
            } else {
                Ok(())
            }
        }
        fn upgrade(&mut self, _: Option<&str>) -> Result<Box<dyn WebSocket>, HttpError> {
            panic!("file request attempted upgrade")
        }
    }
    let path = format!(
        "/display/{ID}/{}/assets/%E6%95%B0%20%E6%8D%AE.bin",
        u64::MAX
    );
    let action = route(&http("GET", &path), &Packages);
    let mut responder = BusyOnce(true);
    assert!(matches!(action.send(&mut responder), Err(HttpError::Busy)));
    assert!(action.send(&mut responder).unwrap().is_none());
}

#[test]
fn registered_object_kinds_round_trip_in_calls_and_package_urls() {
    let object = ObjectId {
        kind: "图/主题_v2".into(),
        random: u128::MAX,
    };
    let args = update_json(&Update::Result {
        request: 1,
        values: vec![Value::Object(object.clone())],
    });
    let req = read_command(command(json!({"type":"call","name":"inspect","display":reference(),"arguments":args["values"]})), Some(&revision())).unwrap().unwrap();
    assert!(
        matches!(req.1, GatewayCommand::Call { call, .. } if call.arguments == [Value::Object(object.clone())])
    );

    struct NamedPackage(ObjectId);
    impl DisplayAssets for NamedPackage {
        fn asset(&self, revision: &ObjectVersion, path: &str) -> Result<DisplayAsset, ObjectError> {
            assert_eq!(revision.id, self.0);
            assert_eq!(path, "index.html");
            Ok(DisplayAsset {
                media_type: "text/html".into(),
                body: Vec::new(),
            })
        }
    }
    let path = format!(
        "/display/%E5%9B%BE%2F%E4%B8%BB%E9%A2%98_v2_{:032x}/7/index.html",
        u128::MAX
    );
    assert!(
        matches!(route(&http("GET", &path), &NamedPackage(object)), HttpAction::Respond(head, _) if head.status == 200)
    );
}

#[test]
fn only_same_origin_browser_can_upgrade() {
    let mut req = http("GET", SOCKET_PATH);
    assert_eq!(response(&req).0.status, 426);
    req.headers = vec![
        ("hOSt".into(), b"localhost:4321".into()),
        ("UPGRADE".into(), b"WebSocket".into()),
    ];
    assert!(matches!(route(&req, &Packages), HttpAction::Upgrade));
    for origin in [
        "null",
        "https://other.test",
        "http://localhost:1234",
        "https://localhost:4321.example",
    ] {
        req.headers
            .push(("Origin".into(), origin.as_bytes().into()));
        assert_eq!(response(&req).0.status, 403);
        req.headers.pop();
    }
    req.headers
        .push(("origin".into(), b"http://localhost:4321".into()));
    assert!(matches!(route(&req, &Packages), HttpAction::Upgrade));
    req.headers.push(("origin".into(), b"null".into()));
    assert_eq!(response(&req).0.status, 403);
    assert_eq!(response(&http("HEAD", SOCKET_PATH)).0.status, 405);
}

#[test]
fn pinned_package_preserves_binary_and_utf8_paths() {
    let path = format!(
        "/display/{ID}/{}/assets/%E6%95%B0%20%E6%8D%AE.bin?cache=1",
        u64::MAX
    );
    let (head, body) = response(&http("GET", &path));
    assert_eq!(head.status, 200);
    assert_eq!(body, [0, 255, 64]);
    let policy = core::str::from_utf8(header(&head, "Content-Security-Policy")).unwrap();
    assert!(policy.contains("sandbox allow-scripts"));
    assert!(!policy.contains("allow-same-origin"));
    assert_eq!(
        response(&http("GET", &path.replace(&format!("{}", u64::MAX), "1")))
            .0
            .status,
        404
    );
    assert_eq!(
        response(&http(
            "GET",
            &format!("/display/{ID}/{}/bad.mime", u64::MAX)
        ))
        .0
        .status,
        500
    );
}

#[test]
fn malformed_package_paths_do_not_reach_the_provider() {
    struct Unreachable;
    impl DisplayAssets for Unreachable {
        fn asset(&self, _: &ObjectVersion, _: &str) -> Result<DisplayAsset, ObjectError> {
            panic!("bad path passed to provider")
        }
    }
    for tail in [
        "../other",
        "%2e%2e/x",
        "assets//x",
        "a%2Fb",
        "a%5Cb",
        "%00",
        "%ff",
        "a%2",
        ".",
    ] {
        let target = format!("/display/{ID}/1/{tail}");
        assert!(
            matches!(route(&http("GET", &target), &Unreachable), HttpAction::Respond(head, _) if head.status == 404)
        );
    }
    for target in [
        format!("/display/{ID}/01/index.html"),
        "/display/display_bad/1/index.html".into(),
    ] {
        assert!(
            matches!(route(&http("GET", &target), &Unreachable), HttpAction::Respond(head, _) if head.status == 404)
        );
    }
}

#[test]
fn upload_offsets_completion_and_capacity_are_connection_scoped() {
    use core::sync::atomic::{AtomicUsize, Ordering};
    let budget = alloc::sync::Arc::new(AtomicUsize::new(0));
    let mut first = Uploads::new(budget.clone());
    let mut second = Uploads::new(budget.clone());
    let send = |peer: &mut Uploads, value: Json| {
        crate::protocol::receive(command(value), |_| Ok(false), peer).map(|row| row.unwrap().1)
    };
    let chunk = |file, path, size, offset, data| {
        json!({"type":"attachment_chunk","upload":7,
        "file":file,"path":path,"size":size,"offset":offset,"data":data})
    };
    let finish = |files| json!({"type":"message","text":"ok","upload":{"id":7,"files":files}});
    assert!(send(&mut first, chunk(0, "x", 3, 0, "!!")).is_err());
    assert!(send(&mut first, chunk(0, "../x", 3, 0, "AA==")).is_err());
    assert!(send(&mut first, chunk(0, "x", 128 << 20, 0, "AA==")).is_err());
    assert_eq!(budget.load(Ordering::Relaxed), 0);
    send(&mut first, chunk(0, "x", 3, 0, "AAE=")).unwrap();
    send(&mut first, chunk(0, "x", 3, 0, "AAE=")).unwrap();
    assert!(send(&mut first, chunk(0, "x", 3, 1, "Ag==")).is_err());
    assert!(send(&mut first, chunk(0, "x", 3, 3, "Ag==")).is_err());
    assert!(send(&mut first, chunk(1, "y", 0, 0, "")).is_err());
    assert!(send(&mut first, finish(1)).is_err());
    assert!(send(&mut second, finish(1)).is_err());
    send(&mut first, chunk(0, "x", 3, 2, "/w==")).unwrap();
    send(&mut first, chunk(1, "empty", 0, 0, "")).unwrap();
    assert!(send(&mut first, finish(1)).is_err());
    let BrowserAction::Execute(GatewayCommand::Message { files, .. }) =
        send(&mut first, finish(2)).unwrap()
    else {
        panic!("missing uploaded files")
    };
    assert_eq!(files[0].bytes, [0, 1, 255]);
    assert_eq!(files[1].path, "empty");
    assert!(files[1].bytes.is_empty());
    assert!(send(&mut first, finish(2)).is_err());
    assert_eq!(budget.load(Ordering::Relaxed), 0);
    send(&mut first, chunk(0, "x", 0, 0, "")).unwrap();
    send(&mut first, chunk(1, "x/y", 0, 0, "")).unwrap();
    assert!(send(&mut first, finish(2)).is_err());
    send(&mut first, json!({"type":"discard_upload","upload":7})).unwrap();
    assert_eq!(budget.load(Ordering::Relaxed), 0);
    send(&mut second, chunk(0, "x", 3, 0, "AA==")).unwrap();
    drop(second);
    assert_eq!(budget.load(Ordering::Relaxed), 0);
}

#[test]
fn message_files_preserve_binary_bytes_and_validate_paths_at_the_gateway() {
    let upload = |files: Json| command(json!({"type":"message","text":"检查","attachments":files}));
    let decode = |message| read_command(message, None);
    let (_, request) = decode(upload(json!([{"path":"资料/输入","bytes":[0,255,0]}])))
        .unwrap()
        .unwrap();
    assert!(
        matches!(request,GatewayCommand::Message{text,files} if
        text == "检查" && files.len() == 1 && files[0].path == "资料/输入" && files[0].bytes == [0,255,0])
    );
    for files in [
        json!([{"path":"a/../b","bytes":[]}]),
        json!([{"path":"/b","bytes":[]}]),
        json!([{"path":"a","bytes":[]},{"path":"a","bytes":[]}]),
        json!([{"path":"a/b/c","bytes":[]},{"path":"a","bytes":[]}]),
        json!([{"path":"b","bytes":[256]}]),
    ] {
        assert_eq!(decode(upload(files)).err().unwrap().request, Some(17));
    }
    let id = "message_1234567890abcdef1234567890abcdef";
    let export = |path: &str, id: &str| {
        command(json!({"type":"export","message":id,"path":path,"offset":8192}))
    };
    assert!(matches!(
        decode(export("out/b", id)).unwrap(),
        Some((17, GatewayCommand::Export { offset: 8192, .. }))
    ));
    assert!(decode(export("../b", id)).is_err());
    assert!(decode(export("b", ID)).is_err());
}

#[test]
fn receive_preserves_original_text_and_historical_selection() {
    let original = " \n 请画图\t";
    let req = read_command(command(json!({"type":"message","text":original})), None)
        .unwrap()
        .unwrap();
    assert_eq!(req.0, 17);
    assert!(matches!(req.1, GatewayCommand::Message { text, files } if files.is_empty() && text == original));
    let req = read_command(command(json!({"type":"open","display":reference()})), None)
        .unwrap()
        .unwrap();
    assert!(matches!(req.1, GatewayCommand::Select(Some(v)) if v == revision()));
    let req = read_command(command(json!({"type":"close"})), Some(&revision()))
        .unwrap()
        .unwrap();
    assert!(matches!(req.1, GatewayCommand::Select(None)));
}

#[test]
fn interact_and_call_require_the_exact_current_version() {
    let content = json!({"category":"文字","counts":[1,2]});
    let click = command(
        json!({"type":"interact","display":reference(),"operation":"pick","content":content}),
    );
    let args = json!([{"kind":"u64","value":"18446744073709551615"},{"kind":"i64","value":"-9223372036854775808"},
                      {"kind":"object","value": ID},{"kind":"bytes","value":[0,255]},{"kind":"unit"}]);
    let call =
        command(json!({"type":"call","display":reference(),"name":"data.read","arguments":args}));
    let old = ObjectVersion {
        version: 1,
        ..revision()
    };
    for message in [&click, &call] {
        for current in [None, Some(&old)] {
            assert!(matches!(
                read_command(message.clone(), current),
                Err(CommandError {
                    request: Some(17),
                    ..
                })
            ));
        }
    }
    let req = read_command(click, Some(&revision())).unwrap().unwrap();
    let GatewayCommand::Interact(interaction) = req.1 else {
        panic!("expected interaction")
    };
    assert_eq!(interaction.display, revision());
    assert_eq!(interaction.operation, "pick");
    let Value::Text(body) = interaction.content else {
        panic!("expected JSON text")
    };
    assert_eq!(serde_json::from_str::<Json>(&body).unwrap(), content);
    let req = read_command(call, Some(&revision())).unwrap().unwrap();
    let GatewayCommand::Call { display, call } = req.1 else {
        panic!("expected bound call")
    };
    assert_eq!(display, revision());
    assert_eq!(call.name, "data.read");
    assert_eq!(
        call.arguments,
        [
            Value::U64(u64::MAX),
            Value::I64(i64::MIN),
            Value::Object(revision().id),
            Value::Bytes(vec![0, 255]),
            Value::Unit
        ]
    );
    let update = Update::Result {
        request: req.0,
        values: call.arguments,
    };
    assert_eq!(
        update_json(&update),
        json!({"type":"result","request":17,"values":args})
    );
}

#[test]
fn malformed_input_is_rejected_with_correlation_when_available() {
    for bad in [
        json!({"type":"message", "text":" \n"}),
        json!({"type":"open","display":{"id":ID,"version":1}}),
        json!({"type":"call","display":reference(),"name":"data","arguments":[],"environment":ID}),
        json!({"type":"call","display":reference(),"name":"data","arguments":[{"kind":"u64","value":"18446744073709551616"}]}),
        json!({"type":"interact","display":reference(),"operation":"","content":null}),
        json!({"type":"missing"}),
    ] {
        assert!(matches!(
            read_command(command(bad), Some(&revision())),
            Err(CommandError {
                request: Some(17),
                ..
            })
        ));
    }
    for bad in [
        SocketMessage::Text("{".into()),
        SocketMessage::Binary(vec![1]),
        SocketMessage::Text("x".repeat(MAX_COMMAND_BYTES + 1)),
    ] {
        assert!(matches!(
            read_command(bad, None),
            Err(CommandError { request: None, .. })
        ));
    }
    assert!(
        read_command(
            SocketMessage::Close {
                code: Some(1000),
                reason: String::new()
            },
            None
        )
        .unwrap()
        .is_none()
    );
}

fn update_json(update: &Update) -> Json {
    let SocketMessage::Text(text) = update.socket_message().unwrap() else {
        panic!("expected text frame")
    };
    serde_json::from_str(&text).unwrap()
}

#[test]
fn projections_carry_original_output_version_and_display_reference() {
    let message = ObjectId {
        kind: "message".into(),
        random: 2,
    };
    let output = ObjectVersion {
        id: ObjectId {
            kind: "output".into(),
            random: 3,
        },
        version: 9,
    };
    let link = DisplayLink {
        revision: revision(),
        title: "统计图".into(),
    };
    let row = update_json(&Update::Projection {
        message,
        output,
        kind: ProjectionKind::Reply,
        text: "<图>".into(),
        displays: vec![link.clone()],
    });
    assert_eq!(row["message"], "message_00000000000000000000000000000002");
    assert_eq!(row["output"]["version"], "9");
    assert_eq!(row["kind"], "reply");
    assert_eq!(row["displays"][0]["revision"], reference());
    assert_eq!(row["text"], "<图>");
    assert_eq!(
        update_json(&Update::Current {
            display: Some(link)
        })["display"]["revision"],
        reference()
    );
    assert_eq!(
        update_json(&Update::Current { display: None }),
        json!({"type":"current","display":null})
    );
}
