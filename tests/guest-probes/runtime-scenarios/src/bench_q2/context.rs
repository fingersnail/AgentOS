use super::*;
use iface_context::{Part, Segment};

impl Work<'_> {
    pub(super) fn member_context(&self, ordinal: usize) -> ObjectId {
        let context = self.ctx.fork(&self.root).unwrap();
        if self.cfg.params["prefix_bytes"].is_number() {
            self.ctx
                .append(&context, Part::Text(format!("/{ordinal}")))
                .unwrap();
        } else if let Some(size) = self.cfg.params["working_bytes"].as_u64() {
            let fill = (i128::from(self.cfg.seed) + ordinal as i128).rem_euclid(256) as u8;
            self.ctx
                .append(&context, Part::Bytes(vec![fill; size as usize]))
                .unwrap();
        }
        context
    }
    /// Consume the actual ordered view. The reader borrows a resolved immutable
    /// prefix until its hash changes; the open suffix always belongs to this view.
    pub(super) fn read_contexts(&self) -> (usize, usize) {
        let mut aggregate = Sha256::new();
        let mut copied = 0;
        let mut refs = 0;
        let mut readers = 0;
        for &(random, ordinal) in &self.members {
            assert_eq!(readers, ordinal);
            let agent = ObjectId {
                kind: "agent".into(),
                random,
            };
            let context = self.images.context(&agent).unwrap();
            let private =
                (!self.shared_context).then(|| self.ctx.snapshot_pinned(&context).unwrap());
            let view = self.ctx.view(&context, &[0, 1]).unwrap();
            let mut digest = Sha256::new();
            for segment in &view.segments {
                let resolved;
                let body = match segment {
                    Segment::Sealed { hash, .. } if private.is_some() => {
                        let body = private
                            .as_ref()
                            .unwrap()
                            .private_body(*hash)
                            .expect("pinned private prefix");
                        copied += body.bytes();
                        body
                    }
                    Segment::Sealed { hash, .. } => {
                        resolved = self.ctx.read_sealed(*hash).unwrap();
                        copied += resolved.copied_bytes;
                        refs += usize::from(resolved.shared);
                        &*resolved.body
                    }
                    Segment::Open(body) => {
                        copied += body.bytes();
                        body
                    }
                };
                for part in &body.parts {
                    let Part::Text(text) = part else {
                        panic!("expected benchmark text")
                    };
                    digest.update(text.as_bytes());
                }
            }
            aggregate.update(digest.finalize());
            readers += 1;
        }
        let (connections, tls, hits) = self.transport();
        self.record(json!({"kind":"context", "readers":readers,
            "assembled_sha256":iface_object::ContentHash(aggregate.finalize().into()).to_string(), "copied_bytes":copied,
            "connections":connections,"tls_handshakes":tls,"prefix_cache_hits":hits}));
        (copied, refs)
    }

    pub(super) fn working_page(&self, owner: &ObjectId) -> Vec<u8> {
        let image = self.images.image(owner).unwrap();
        let mut view = self.ctx.view_record(&image.context, &[0]).unwrap();
        let Some(Segment::Open(mut segment)) = view.segments.pop() else {
            panic!("working segment")
        };
        let Some(Part::Bytes(bytes)) = segment.parts.pop() else {
            panic!("working page")
        };
        assert!(segment.parts.is_empty());
        bytes
    }
}
