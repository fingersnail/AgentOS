//! libc and BusyBox use the installed Linux tools and the public activity queue.
use super::*;
const CSV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/csv"));
const WAIT_ANY: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/wait-any"));

impl Scene<'_> {
    fn check_wait_any_child(&self) {
        let version = self.import(WAIT_ANY);
        let parent = self.launch(version.id.to_string(), &["wait-any"]);
        let activities = &self.svc.activities;
        for _ in 0..512 {
            let Some(running) = activities.next((self.svc.cpu)()) else {
                break;
            };
            activities.execute(&running).unwrap();
        }
        // Both children block in open(2). Identify them by their requested paths,
        // independently of PID assignment, event order, or scheduler order.
        let mut blocked = BTreeMap::new();
        for event in self.events.drain(&self.context.agent, Delivery::Inbox, 32) {
            if event.kind == "environment.missing" &&
                let Some(Value::Text(path)) = event.attributes.iter().find(|a| a.name == "path").map(|a| &a.value) {
                for id in &event.related {
                    if activities.get(id).is_ok_and(|a| a.start.parent.as_ref() == Some(&parent)) {
                        blocked.insert(path.clone(), id.clone());
                    }
                }
            }
        }
        let first = &blocked["/wait-first"];
        let second = &blocked["/wait-second"];
        let graph = activities.graph();
        for child in [first, second] {
            assert!(
                graph
                    .dependencies
                    .contains(&(parent.clone(), child.clone()))
            );
            assert!(matches!(
                activities.get(child).unwrap().state,
                State::Waiting(WaitCondition::Binding { .. })
            ));
        }
        self.call("linux.deny_path", vec![Value::Object(second.clone())]);
        for _ in 0..128 {
            if matches!(activities.get(second).unwrap().state, State::Ended(_)) {
                break;
            }
            let running = activities
                .next((self.svc.cpu)())
                .expect("second child ready");
            assert_eq!(&running.id, second);
            activities.execute(&running).unwrap();
        }
        assert_eq!(activities.get(&parent).unwrap().state, State::Ready);
        assert!(matches!(
            activities.get(first).unwrap().state,
            State::Waiting(WaitCondition::Binding { .. })
        ));
        assert_eq!(self.drive(parent).bytes, b"second=7\n");
        activities.cancel(first).unwrap();
        self.events.drain(&self.context.agent, Delivery::Inbox, 32);
    }
    fn check_cancelled_domains(&self, shell: &ObjectVersion) {
        let waiting = self.launch(shell.id.to_string(), &["cat", "/missing-cancel-test"]);
        for _ in 0..128 {
            if matches!(
                self.svc.activities.get(&waiting).unwrap().state,
                State::Waiting(WaitCondition::Binding { .. })
            ) {
                break;
            }
            let running = self
                .svc
                .activities
                .next((self.svc.cpu)())
                .expect("reader ready");
            assert_eq!(running.id, waiting);
            self.svc.activities.execute(&running).unwrap();
        }
        assert!(matches!(
            self.svc.activities.get(&waiting).unwrap().state,
            State::Waiting(WaitCondition::Binding { .. })
        ));
        let parent = CallContext {
            activity: waiting.clone(),
            ..self.context.clone()
        };
        let args = vec![
            Value::Object(self.environment.clone()), Value::Text(shell.id.to_string()),
            Value::Text(r#"["true"]"#.into()), Value::Text("[]".into()), Value::Bool(false),
        ];
        let values = self.call_as(&parent, "linux.run", args);
        let [Value::Object(ready)] = values.as_slice() else { panic!("linux.run result") };
        assert_eq!(self.svc.activities.get(ready).unwrap().state, State::Ready);
        self.svc.activities.cancel(&waiting).unwrap();
        for id in [&waiting, ready] {
            assert_eq!(
                self.svc.activities.get(id).unwrap().state,
                State::Ended(EndState::Cancelled)
            );
        }
        self.events.drain(&self.context.agent, Delivery::Inbox, 32);
    }
}

pub(super) fn libc(r: &Registry) {
    let s = Scene::stepped(r, "linux-libc");
    s.check_wait_any_child();
    if s.from_boot(r) {
        s.done();
        return;
    }
    s.file("input", "/input.csv", b"A,10\nA,20\nB,6\nB,10\n");
    let output = s.file("averages", "/averages", &[0; 9]);
    s.svc.env.declare(&s.environment, "demand", TargetKind::Region, Some("/declared-on-demand")).unwrap();
    let Run {
        bytes: stdout,
        missing,
        record,
    } = s.run(
        s.import(CSV).id.to_string(),
        &["csv", "/input.csv"],
    );
    s.line(&record.to_string());
    assert!(missing.iter().any(|p| p == "/late") && missing.iter().any(|p| p == "/denied"));
    assert!(missing.iter().any(|p| p == "/declared-on-demand"));
    assert!(missing.iter().any(|name| name == "clock"));
    assert_eq!(stdout, b"averages ready\n");
    let averages = s.svc.objects.read(&output, None).unwrap().data.bytes;
    assert_eq!(averages, b"A,15\nB,8\n");
    s.line(&format!(
        "averages={:?}",
        String::from_utf8(averages).unwrap()
    ));
    s.done();
}
pub(super) fn busybox(r: &Registry) {
    let s = Scene::stepped(r, "linux-busybox");
    // Independent processes open this binding separately. The reader must see the
    // writer's shortened EOF even though the backing slice still has its full capacity.
    s.file("shared-eof", "/shared-eof", b"original tail");
    let files = r.require::<Arc<dyn BootFiles>>();
    let busybox = s.import(files.get("program").unwrap_or(BUSYBOX));
    s.check_cancelled_domains(&busybox);
    let shell = busybox.id.to_string();
    assert!(
        s.run(shell.clone(), &["sh", "-c", "printf x > /shared-eof"])
            .bytes
            .is_empty()
    );
    assert_eq!(s.run(shell, &["cat", "/shared-eof"]).bytes, b"x");
    if s.from_boot(r) {
        s.done();
        return;
    }
    s.readonly_file("/bin/busybox", BUSYBOX);
    s.file("input", "/input", b"2\n4\n9\n");
    for (applet, cmd, wanted) in [
        ("cat", "exec /bin/busybox cat /input", "2\n4\n9\n"),
        ("wc", "exec /bin/busybox wc -l /input", "3 /input"),
        (
            "awk",
            "exec /bin/busybox awk '{s+=$1} END {print s}' /input",
            "15\n",
        ),
    ] {
        let Run {
            bytes: out, record, ..
        } = s.run("/bin/busybox".into(), &["sh", "-c", cmd]);
        assert_eq!(
            String::from_utf8(out)
                .unwrap()
                .split_whitespace()
                .collect::<Vec<_>>(),
            wanted.split_whitespace().collect::<Vec<_>>(),
            "{applet}"
        );
        s.line(&record.to_string());
        s.line(&format!("applet={applet}"));
    }
    s.done();
}
