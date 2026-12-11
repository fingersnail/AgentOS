//! A failing sibling gets the same parent identity as the healthy roots. Only
//! immutable tool regions are shared. The probe runs outside throughput trials.
use super::*;
use iface_environment::FileEntry;

pub(super) struct Failure {
    env: ObjectId,
    pub(super) root: ObjectId,
}

const PRIVATE: &str = "/app/private";
const EXCLUSIVE: &str = "/app/failure-only";

fn mode(index: usize) -> u16 {
    if index.is_multiple_of(2) {
        0o400
    } else {
        0o600
    }
}

impl Failure {
    pub(super) fn start(s: &Scene<'_>, jobs: &[Job]) -> Self {
        let linux = &s.svc;
        for (i, j) in jobs.iter().enumerate() {
            region(
                linux,
                &j.env,
                "private",
                Some(PRIVATE),
                &(i as u64).to_le_bytes(),
            );
            linux.env.chmod(&j.env, PRIVATE, mode(i)).unwrap();
        }
        let env = linux.env.create().unwrap();
        s.watch_missing(&env);
        s.call("linux.mount_tools", vec![Value::Object(env.clone())]);
        region(linux, &env, "private", Some(PRIVATE), b"original");
        region(linux, &env, "failure-only", Some(EXCLUSIVE), b"local");
        let command = "set -e\nkill -0 $$\ntest \"$(cat /app/failure-only)\" = local\nprintf changed! > /app/private\nchmod 000 /app/private\nif cat /app/private; then exit 19; fi\necho isolated-failure\nexit 23";
        let argv = ["/bin/sh", "-c", command];
        let root = s.start_program(&env, "/bin/sh", &argv, &["PATH=/bin"], false);
        Self { env, root }
    }

    pub(super) fn ended(&self, linux: &Services) -> bool {
        matches!(
            linux.activities.get_shared(&self.root).unwrap().state,
            State::Ended(_)
        )
    }

    pub(super) fn verify(&self, scene: &Scene, jobs: &[Job]) {
        let linux = &scene.svc;
        let (status, out) = scene.result(&self.root);
        let output = linux.objects.read(&out, None).unwrap().data.bytes;
        assert_eq!(status, 23, "{:?}", core::str::from_utf8(&output));
        assert!(output.ends_with(b"isolated-failure\n"));
        assert_eq!(linux.env.file_mode(&self.env, PRIVATE).unwrap(), Some(0));
        let mut bytes = [0; 8];
        for (i, j) in jobs.iter().enumerate() {
            assert_eq!(
                linux.env.lookup_file(&j.env, EXCLUSIVE).unwrap(),
                FileEntry::Absent
            );
            assert_eq!(linux.env.file_mode(&j.env, PRIVATE).unwrap(), Some(mode(i)));
            let slot = linux.env.find(&j.env, "private").unwrap();
            linux.env.read_region(&j.env, slot, 0, &mut bytes).unwrap();
            assert_eq!(u64::from_le_bytes(bytes), i as u64);
        }
    }
}
