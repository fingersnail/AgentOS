use super::*;
use iface_platform::BootFiles;
use stream::{StreamRuntime, StreamState};

#[path = "../../../../../components/stream/test_support/suite.rs"]
mod suite;

pub fn run(r: &Registry) {
    let (s, _claims) = Scene::manual("stream-workloads", r);
    let controller = s.controller("workload.owner", &s.env.create().unwrap());
    let rig = suite::Rig {
        stream: &s.stream,
        env: s.env.as_ref(),
        objects: s.objects.as_ref(),
        activities: s.activities.as_ref(),
        owner: &controller.agent,
        cpu: (s.cpu)(),
    };
    let files = service::<dyn BootFiles>(r);
    if let Some(spec) = files.get("candidate.json") {
        let input: Json = serde_json::from_slice(spec).unwrap();
        let task = suite::TASKS
            .into_iter()
            .find(|t| input["task"] == t.name())
            .unwrap();
        let source = input["source"].as_str().unwrap();
        // Candidates receive only the data files specified by their task. The harness
        // supplies the trusted caller in the missing-interface case.
        let result = if stream::verify(source, &[]).is_ok_and(|p| {
            p.names()
                .iter()
                .any(|n| matches!(n.expected, stream::Expected::Interface(_)))
        }) {
            Err("this fragment has no external interface bindings".into())
        } else {
            rig.evaluate(task, source)
        };
        match result {
            Ok(tests) => s.line(&format!(
                "workload-result {}",
                json!({"task":task.name(),"tests":tests})
            )),
            Err(error) => s.line(&format!(
                "workload-result {}",
                json!({"task":task.name(),"error":error})
            )),
        }
    } else {
        assert!(
            rig.evaluate(suite::Task::Debug, suite::ORIGINAL)
                .unwrap_err()
                .contains("output /out")
        );
        for task in suite::TASKS {
            let tests = rig
                .evaluate(task, task.example())
                .unwrap_or_else(|e| panic!("{}: {e}", task.name()));
            s.line(&format!(
                "workload-result {}",
                json!({"task":task.name(),"tests":tests})
            ));
        }
    }
    s.line("stream-workloads: ok");
}
