extern crate std;
use super::*;
use std::{fs, process::Command};

#[test]
fn copies_only_the_requested_range_across_physical_pages() {
    let data = (0..OUTPUT_CHUNK * 2 + 3)
        .map(|i| (i % 251) as u8)
        .collect::<Vec<_>>();
    let pages = RegionPages::from_bytes(&data);
    for start in [
        0,
        iface_object::PAGE_SIZE - 2,
        iface_object::PAGE_SIZE,
        iface_object::PAGE_SIZE * 2,
        data.len(),
    ] {
        assert_eq!(
            page_bytes(&pages, start, OUTPUT_CHUNK).unwrap(),
            data[start..(start + OUTPUT_CHUNK).min(data.len())]
        );
    }
    assert_eq!(
        page_bytes(&pages, 0, OutputPage::PREVIEW.limit).unwrap(),
        data[..4096]
    );
    assert!(page_bytes(&pages, data.len() + 1, OUTPUT_CHUNK).is_err());
}

#[test]
fn file_edit_matches_literal_once_and_preserves_trailing_newlines() {
    let file = std::env::temp_dir().join(format!("agent-os-cli-edit-{}", std::process::id()));
    let edit = |old: &str, new: &str| {
        Command::new("/bin/sh")
            .args(["-c", include_str!("file-edit.sh"), "sh"])
            .arg(&file)
            .args([old, new])
            .output()
            .unwrap()
    };
    fs::write(&file, b"left *[x] right\n\n").unwrap();
    assert!(edit("*[x]", "$two\nlines").status.success());
    assert_eq!(fs::read(&file).unwrap(), b"left $two\nlines right\n\n");
    assert!(!edit("l", "bad").status.success());
    assert!(!edit("missing", "bad").status.success());
    assert_eq!(fs::read(&file).unwrap(), b"left $two\nlines right\n\n");
    fs::write(&file, b"ababa").unwrap();
    assert!(!edit("aba", "x").status.success());
    assert_eq!(fs::read(&file).unwrap(), b"ababa");
    fs::remove_file(file).unwrap();
}

#[test]
fn only_pinned_cli_bindings_unwrap_a_single_structured_result() {
    let values = vec![Value::Text(r#"{"state":"completed"}"#.into())];
    assert_eq!(
        structured("shell_run", &values),
        Some(r#"{"state":"completed"}"#.into())
    );
    assert_eq!(structured("env.resolve", &values), None);
    assert_eq!(structured("shell_run", &[]), None);
}

#[test]
fn saved_shell_job_reports_the_binding_its_activity_is_waiting_for() {
    use crate::tests::{test_registry, wake_start};

    let r = test_registry();
    let services = shell_services(&r);
    let env = services.env.create().unwrap();
    let path = "/work/incoming";
    services
        .env
        .declare(&env, "incoming", TargetKind::Region, Some(path))
        .unwrap();
    let start = wake_start(&env);
    let owner = start.agent.clone();
    let resume = start.resume.clone();
    services.activities.set_manual_claims(true);
    let activity = services.activities.create(start).unwrap();
    assert_eq!(services.activities.next_shared(0).unwrap().id, activity);
    services
        .activities
        .wait(
            &activity,
            resume,
            WaitCondition::Binding {
                environment: env.clone(),
                name: "incoming".into(),
            },
        )
        .unwrap();
    let cli = CommandLine::install(services).unwrap();
    let saved = serde_json::to_vec(&Job {
        owner,
        environment: env.clone(),
        activity,
        output: env,
        deadline: u64::MAX,
        terminal: None,
    }).unwrap();
    let job: Job = serde_json::from_slice(&saved).unwrap();
    assert_eq!(cli.state(&job).unwrap(), ("missing", None, Some(path.into())));
}

pub(super) fn shell_services(r: &agent_assembly::Registry) -> ShellServices {
    struct Workspace;
    impl iface_harness::PrivateWorkspaces for Workspace {
        fn owns_view(&self, _: &iface_activity::Start) -> Result<bool, CallError> {
            Ok(true)
        }
    }
    ShellServices {
        max_job_lifetime_ms: None,
        current_cpu: || 0,
        monitor_program: ObjectVersion {
            id: ObjectId {
                kind: "program".into(),
                random: 9,
            },
            version: 1,
        },
        carriers: r.require::<Arc<dyn Carriers>>().clone(),
        workspaces: Arc::new(Workspace),
        activities: r.require::<Arc<dyn Activities>>().clone(),
        env: r.require::<Arc<dyn Environments>>().clone(),
        catalog: r.require::<Arc<dyn Builtins>>().clone(),
        objects: r.require::<Arc<dyn Objects>>().clone(),
        store: r.require::<Arc<dyn ObjectStore>>().clone(),
        clock: r.require::<Arc<dyn Clock>>().clone(),
        entropy: r.require::<Arc<dyn Entropy>>().clone(),
        host: r.require::<Arc<dyn HarnessHost>>().clone(),
    }
}

#[test]
fn shell_run_checks_both_deadlines_before_dispatch() {
    use crate::tests::{test_registry, wake_start};
    let r = test_registry();
    let mut services = shell_services(&r);
    services.max_job_lifetime_ms = Some(100);
    services.activities.set_manual_claims(true);
    let env = services.env.create().unwrap();
    let start = wake_start(&env);
    let agent = start.agent.clone();
    let activity = services.activities.create(start).unwrap();
    let cli = CommandLine::install(services).unwrap();
    let caller = CallContext { agent, activity };

    for (wait, lifetime, closed) in [
        (0, 101, false),
        (10, 101, true),
        (10, 0, false),
        (u64::MAX, 100, true),
    ] {
        let call = Call {
            name: "shell_run".into(),
            arguments: vec![
                Value::Text("true".into()),
                Value::U64(wait),
                Value::U64(lifetime),
                Value::Bool(closed),
            ],
        };
        assert_eq!(cli.invoke(&caller, call), Err(CallError::InvalidArguments));
    }
}

#[cfg(feature = "native-tools")]
#[test]
fn native_job_tickets_are_private_and_waits_do_not_restart_the_command() {
    use crate::tests::{test_registry, wake_start};
    let r = test_registry();
    let mut services = shell_services(&r);
    services.max_job_lifetime_ms = Some(30000);
    let activities = services.activities.clone();
    activities.set_manual_claims(true);
    let env = services.env.create().unwrap();
    let start = wake_start(&env);
    let caller = CallContext {
        agent: start.agent.clone(),
        activity: activities.create(start.clone()).unwrap(),
    };
    let cli = CommandLine::install(services).unwrap();
    let run = |wait, life| cli.native_run(&caller, &start, "echo hello", "/", "once", wait, life);
    for (wait, life) in [(0, 0), (0, 30001), (u64::MAX, 1)] {
        assert_eq!(run(wait, life), Err(CallError::InvalidArguments));
    }
    let CallOutcome::Returned(reply) = run(0, 30000).unwrap() else { panic!() };
    let Value::Text(text) = &reply[0] else { panic!() };
    let v: Json = serde_json::from_str(text).unwrap();
    assert_eq!(v["state"], "running");
    assert_eq!(v["version"], 0);
    let id = ObjectId::parse(v["activity"].as_str().unwrap()).unwrap();
    let mut other = caller.clone();
    other.activity.random ^= 1;
    assert_eq!(cli.native_page(&other, &id, 0, true, true), Err(CallError::InvalidArguments));
    assert_eq!(cli.native_page(&caller, &id, 1, false, false), Err(CallError::InvalidArguments));
    assert_eq!(cli.native_page(&caller, &id, 0, false, false), Ok(CallOutcome::Returned(reply)));
    assert!(matches!(cli.native_page(&caller, &id, 0, true, true), Ok(CallOutcome::Pending(_))));
    assert_eq!(cli.native_page(&caller, &id, 0, true, false), Err(CallError::InvalidArguments));
    assert!(matches!(run(10, 30000), Ok(CallOutcome::Pending(_))));
    activities.cancel(&caller.activity).unwrap();
    let next = CallContext {
        agent: start.agent.clone(),
        activity: activities.create(start.clone()).unwrap(),
    };
    assert!(matches!(
        cli.native_run(&next, &start, "echo next", "/", "once", 0, 30000),
        Ok(CallOutcome::Returned(_))
    ));
    assert_eq!(cli.native_page(&caller, &id, 0, false, false), Err(CallError::InvalidArguments));
    assert_eq!(cli.native_jobs.with(|jobs| jobs.len()), 1);
}

fn check_shell_launch(
    install: impl FnOnce(ShellServices) -> Result<Arc<CommandLine>, CallError>,
    expected_path: &'static str,
    closed_paths: bool,
) {
    use crate::tests::{test_registry, wake_start};
    use iface_environment::{Parameter, Signature};

    struct Inspect(&'static str, bool);
    impl KernelInterface for Inspect {
        fn invoke(&self, _: &CallContext, call: Call) -> Result<CallOutcome, CallError> {
            let [Value::Object(_), Value::Text(program), Value::Text(argv), Value::Text(envp), Value::Bool(closed)] =
                &call.arguments[..]
            else {
                panic!("unexpected shell launch arguments");
            };
            assert_eq!(program, "/bin/sh");
            assert_eq!(*closed, self.1);
            assert_eq!(serde_json::from_str::<Vec<String>>(argv).unwrap(), ["sh", "-c", "true"]);
            assert_eq!(
                serde_json::from_str::<Vec<String>>(envp).unwrap(),
                [alloc::format!("PATH={}", self.0), "LC_ALL=C".into()]
            );
            Err(CallError::Failed("observed shell invocation".into()))
        }
    }

    let r = test_registry();
    let services = shell_services(&r);
    let environment = services.env.create().unwrap();
    let agent = wake_start(&environment).agent;
    services
        .catalog
        .register_call(
            "linux.run",
            Signature::new(
                vec![
                    Parameter::new("environment", Object),
                    Parameter::new("program", Text),
                    Parameter::new("argv", Text),
                    Parameter::new("envp", Text),
                    Parameter::new("closed_paths", iface_environment::ValueType::Bool),
                ],
                vec![Object],
            ),
            Arc::new(Inspect(expected_path, closed_paths)),
        )
        .unwrap();
    let cli = install(services).unwrap();
    let launch = Launch {
        caller: CallContext {
            agent: agent.clone(),
            activity: agent.clone(),
        },
        environment,
        operation: Operation::Run(ShellCommand {
            source: "true".into(),
            closed_paths,
            deadline: u64::MAX,
            wait_deadline: u64::MAX,
        }),
        request: agent,
    };
    assert_eq!(
        cli.perform(&launch),
        Err(CallError::Failed("observed shell invocation".into()))
    );
}

#[test]
fn shell_launch_defaults_to_system_executables() {
    check_shell_launch(CommandLine::install, "/bin:/usr/bin", false);
}

#[test]
fn shell_launch_preserves_configured_tool_directories_and_their_order() {
    let path = r#"/opt/custom "tools"/bin:/bin:/usr/bin"#;
    check_shell_launch(
        |s| CommandLine::install_with_path(s, Some(path)),
        path,
        true,
    );
}

#[test]
fn command_poll_keeps_the_exit_after_reclamation_before_monitor_persistence() {
    use crate::tests::{test_registry, wake_start};
    use iface_activity::{ActivityError, ReleaseWhen};

    let r = test_registry();
    let services = shell_services(&r);
    let environment = services.env.create().unwrap();
    let start = wake_start(&environment);
    let owner = start.agent.clone();
    let activities = services.activities.clone();
    activities.set_manual_claims(true);
    let cli = CommandLine::install(services).unwrap();
    let status = Arc::new(iface_harness::CommandStatus::new());
    let activity = activities
        .create_with_attachment(start, status.clone())
        .unwrap();
    let job = Job {
        owner,
        environment: environment.clone(),
        activity: activity.clone(),
        output: environment,
        deadline: u64::MAX,
        terminal: None,
    };
    cli.save(&job).unwrap();
    cli.start_monitor(&job).unwrap();
    let claimed = activities.next_shared(0).unwrap();
    assert_eq!(claimed.id, activity);
    status.call_once(|| iface_harness::CommandExit {
        code: 7,
        diagnostic: None,
    });
    activities
        .finish(&activity, EndState::Completed(None))
        .unwrap();
    activities.release(&activity, ReleaseWhen::Now).unwrap();
    assert!(matches!(
        activities.get_shared(&activity),
        Err(ActivityError::Unknown)
    ));
    assert!(cli.saved_terminal(&activity).unwrap().is_none());
    assert_eq!(cli.state(&job).unwrap(), ("completed", Some(7), None));
}
