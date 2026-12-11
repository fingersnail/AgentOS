use super::*;

// Leave the open job suspended while a closed job and its descendants access
// the same name. Each phase runs only as long as there are runnable processes.
fn settle(scene: &Scene<'_>) -> Vec<(String, String)> {
    for _ in 0..8192 {
        let Some(next) = scene.svc.activities.next((scene.svc.cpu)()) else {
            return scene.events.drain(&scene.context.agent, Delivery::Inbox, 128)
                .into_iter()
                .filter(|event| event.kind == "environment.missing")
                .map(|event| {
                    let text = |key| event.attributes.iter().find_map(|item| {
                        if item.name == key && let Value::Text(value) = &item.value {
                            Some(value.clone())
                        } else {
                            None
                        }
                    }).unwrap();
                    (text("name"), text("path"))
                })
                .collect();
        };
        scene.svc.activities.execute(&next).unwrap();
    }
    panic!("Linux jobs did not settle");
}

pub(crate) fn run(r: &Registry) {
    let s = Scene::stepped(r, "linux-closed-paths");
    s.readonly_file("/q533-program", CLOSED_PATHS);
    s.svc.env.declare(&s.environment, "q533-demand", TargetKind::Region, Some("/q533-demand")).unwrap();

    let open = s.launch("/q533-program".into(), &["q533-program", "open"]);
    let events = settle(&s);
    let [(reservation, path)] = events.as_slice() else { panic!("expected the open child's missing file") };
    assert_eq!(path, "/q533-shared");

    let closed = s.launch_with("/q533-program".into(), &["q533-program", "closed"], true);
    // Only the explicitly declared file can trigger demand loading. Any
    // anonymous miss in the child or grandchild would add a different event.
    assert_eq!(settle(&s), [("q533-demand".into(), "/q533-demand".into())]);
    s.file("q533-demand", "/q533-demand", b"D");
    assert!(settle(&s).is_empty());
    assert_eq!(s.result(&closed).0, 0);
    assert!(matches!(s.svc.activities.get(&open).unwrap().state, State::Waiting(_)));

    s.file(reservation, path, b"Y");
    assert!(settle(&s).is_empty());
    assert_eq!(s.result(&open).0, 0);
    s.done();
}
