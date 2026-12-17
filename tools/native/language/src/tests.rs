use super::*;
use serde_json::{Value, json};
fn request(args: &[&str]) -> Value {
    json!({"v":1,"cwd":"/app","argv":args})
}
fn wire(req: Value) -> Value {
    let reply = invoke(&serde_json::to_vec(&req).unwrap()).unwrap();
    serde_json::from_slice(&reply).unwrap()
}
fn run(code: &str) -> Value {
    wire(request(&["python3", "-c", code]))
}
fn stream(res: &Value, key: &str) -> String {
    String::from_utf8(decode(res[key].as_str().unwrap()).unwrap()).unwrap()
}
fn success(code: &str) -> String {
    let res = run(code);
    assert_eq!(res["status"], 0, "{}", stream(&res, "stderr_b64"));
    stream(&res, "stdout_b64")
}
#[test]
fn wire_and_ownership() {
    assert!(invoke(br#"{"v":1,"cwd":"/","argv":["other"]}"#).is_none());
    let mut req = request(&["python", "-"]);
    req["stdin_b64"] = "xxx".into();
    assert_ne!(wire(req)["status"], 0);
    assert_ne!(run("from nonexistent import something")["status"], 0);
    assert_ne!(wire(request(&["pip", "install", "absent"]))["status"], 0);
}
#[test]
fn dynamic_input_and_scopes() {
    let mut req = request(&[
        "python3",
        "-c",
        "import sys\nprint([i**2 for i in range(int(sys.argv[1])) if i % 2],input())",
        "7",
    ]);
    req["stdin_b64"] = B64.encode(b"new\n").into();
    assert_eq!(stream(&wire(req), "stdout_b64"), "[1, 9, 25] new\n");
    assert_eq!(
        success(
            "def f(x):\n def g(y=3):\n  return x+y\n return g\nh=f(4)\nprint(h(),h(7),0<2<3,3<2<4)"
        ),
        "7 11 True False\n"
    )
}
#[test]
fn exceptions_and_deltas() {
    let mut r = request(&["python3", "-B", "main.py"]);
    r["files"] = json!({"/app/main.py":{"mode":256,"data_b64":B64.encode("from words import tag\ntry:\n with open('bad','w') as f: f.write('no')\nexcept PermissionError:\n with open('out','w') as f: f.write(tag)\nfinally:\n print('end')\nraise ValueError('boom')")},"/app/words.py":{"mode":420,"data_b64":B64.encode("tag='ready'")},"/app/bad":{"mode":292,"data_b64":""}});
    let v = wire(r);
    assert_eq!(v["status"], 1);
    assert_eq!(
        v["writes"],
        json!({"/app/out":{"mode":420,"data_b64":B64.encode("ready")}})
    );
    assert_eq!(stream(&v, "stdout_b64"), "end\n");
    assert!(stream(&v, "stderr_b64").contains("ValueError: boom"))
}
#[test]
fn permissions_and_limits() {
    let mut r = request(&["python3", "-c", "print(open('/private/input').read())"]);
    r["files"] = json!({"/private/input":{"mode":420,"data_b64":"YQ=="}});
    r["dirs"] = json!({"/private":384});
    assert!(stream(&wire(r), "stderr_b64").contains("PermissionError"));
    for code in [
        "open('/absent/out','w')",
        "print('x' * 4000000)",
        "print(2**500)",
        "print(10//0)",
        "import missing",
        "print([1,2][::0])",
        "print(1,",
        "import numpy as x; x.empty(9000000)",
    ] {
        let r = run(code);
        assert_ne!(r["status"], 0);
        assert_eq!(r["writes"], json!({}))
    }
}
#[test]
fn cooperative_cancel() {
    let r = request(&["python3", "-c", "print('go')\nwhile True:\n pass"]);
    let ticks = core::cell::Cell::new(0);
    let r = invoke_with_cancel(&serde_json::to_vec(&r).unwrap(), &|| {
        ticks.set(ticks.get() + 1);
        ticks.get() > 60
    })
    .unwrap();
    let value: Value = serde_json::from_slice(&r).unwrap();
    assert_eq!(value["status"], 130);
    assert_eq!(stream(&value, "stdout_b64"), "go\n")
}
#[test]
fn numerical_ops_and_saved_payload() {
    let src = "import numpy as np\nJ=np.array([[0.,2.],[3.,1.]])\nb=np.array([6.,9.])\nx=np.linalg.solve(J,b)\ny=np.empty(9,dtype=np.float64)\ny[:3]=x[0]\ny[3:]=x[1]\nprint(y.size, y.sum(), np.linalg.norm(x,ord=np.inf))\nnp.save('weights',y/y.sum())";
    let r = run(src);
    assert_eq!(stream(&r, "stdout_b64"), "9 24.0 3.0\n");
    let b = decode(
        r["writes"]["/app/weights.npy"]["data_b64"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(&b[..8], b"\x93NUMPY\x01\x00");
    assert_eq!(b.len(), 128 + 9 * 8);
    assert_eq!(&b[128..136], &(2.0f64 / 24.0).to_le_bytes());
    assert_eq!(&b[192..], &(3.0f64 / 24.0).to_le_bytes())
}
