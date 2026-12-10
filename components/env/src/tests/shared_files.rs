use super::{fixtures::Fixture, *};
use iface_environment::{Environments, ForkMode, LocalDirectory, LocalLink};
use iface_object::{ObjectError, ObjectStore, ObjectVersion};

#[test]
fn named_shared_windows_get_private_backings_on_every_fork_and_restore() {
    let f = Fixture::new();
    let env = f.env.create().unwrap();
    f.env.mkdir(&env, "/dev", 0o755).unwrap();
    f.env.mkdir(&env, "/dev/shm", 0o755).unwrap();
    f.env
        .set_local_directory(&env, "/", Some(LocalDirectory::default()))
        .unwrap();
    let object = f
        .objects
        .create(
            "bytes",
            ObjectData {
                bytes: b"abcdefgh".to_vec(),
                references: Vec::new(),
            },
        )
        .unwrap()
        .id;
    let data = f
        .env
        .declare(&env, "data", TargetKind::Region, Some("/dev/shm/data"))
        .unwrap();
    f.env.bind(&env, data, region(&object, 2, 3)).unwrap();
    assert_eq!(
        f.env.link_local_file(&env, "/dev/shm/data", "/alias"),
        Ok(LocalLink::Linked)
    );
    f.env.rename_path(&env, "/dev/shm/data", "/moved").unwrap();
    let sibling = f
        .env
        .declare(&env, "sibling", TargetKind::Region, Some("/sibling"))
        .unwrap();
    f.env.bind(&env, sibling, region(&object, 4, 3)).unwrap();
    let pathless = f
        .env
        .declare(&env, "binding", TargetKind::Region, None)
        .unwrap();
    f.env.bind(&env, pathless, region(&object, 2, 3)).unwrap();
    let iface_environment::FileEntry::File(alias) = f.env.lookup_file(&env, "/alias").unwrap()
    else {
        panic!("missing hard link")
    };
    let read = |e: &ObjectId, slot| {
        let mut bytes = [0; 3];
        f.env.read_region(e, slot, 0, &mut bytes).unwrap();
        bytes
    };
    let saved = f.env.save(&env).unwrap();
    let encoded = f.objects.read(&env, Some(saved.version)).unwrap().data;
    assert_eq!(&encoded.bytes[..4], b"ENV\x0c");
    let snapshot = BindingSnapshot::decode(&encoded).unwrap();
    // A store reopened without the live environment's pin cache must keep
    // the named window's historical source alive for an admitted reader.
    let cold = Fixture::new();
    let source = &snapshot.shared_files[0].source;
    let original = f.objects.read(&source.id, Some(source.version)).unwrap().data;
    assert_eq!(cold.store.write(&source.id, original.clone()), Ok(source.version));
    let cold_version = cold.store.write(&env, encoded.clone()).unwrap();
    let lease = cold.objects.retain_version(&ObjectVersion { id: env.clone(), version: cold_version }).unwrap();
    for _ in 0..3 {
        cold.store.write(&source.id, original.clone()).unwrap();
    }
    cold.store.collect();
    assert_eq!(cold.store.read(&source.id, Some(source.version)).unwrap().data, original);
    drop(lease);
    cold.store.collect();
    assert!(matches!(cold.store.read(&source.id, Some(source.version)), Err(ObjectError::NotFound)));
    let fork = f.env.fork(&env, ForkMode::Shared).unwrap();
    let trial = f.env.fork(&env, ForkMode::TrialCopyOnWrite).unwrap();
    for ch in b"QRST" {
        f.env.write_region(&env, data, 0, &[*ch]).unwrap();
        f.env.save(&env).unwrap();
    }
    f.store.collect();
    let first = f.env.restore_version(&saved).unwrap();
    let second = f.env.restore_version(&saved).unwrap();
    for (copy, byte) in [
        (&first, b'1'),
        (&second, b'2'),
        (&fork, b'3'),
        (&trial, b'4'),
    ] {
        assert_eq!(&read(copy, data), b"cde");
        assert_eq!(
            f.env.resolve(copy, data).unwrap().target,
            f.env.resolve(copy, alias.slot).unwrap().target
        );
        f.env.write_region(copy, alias.slot, 0, &[byte]).unwrap();
        assert_eq!(read(copy, data), [byte, b'd', b'e']);
    }
    assert_eq!(&read(&first, data), b"1de");
    assert_eq!(&read(&second, data), b"2de");
    assert_eq!(&read(&env, data), b"Tde");
    f.env.write_region(&fork, sibling, 0, b"!").unwrap();
    assert_eq!(&read(&env, sibling), b"!fg");
    assert_eq!(&read(&fork, pathless), b"Td!");
    assert_eq!(&read(&trial, sibling), b"efg");
    assert_eq!(&read(&first, data), b"1de");
}

#[test]
fn closed_shared_file_observation_tracks_first_open_and_last_unlink() {
    use core::sync::atomic::Ordering;
    let mut table = BindingTable::default();
    let path = "/dev/shm/file";
    let slot = table.declare("file", TargetKind::Region, Some(path)).unwrap();
    let Target::Region(window) = region(&id("bytes", 1), 16, 32) else { unreachable!() };
    table.bind(slot, Target::Region(window.clone())).unwrap();
    table.set_local_dir("/", Some(LocalDirectory::default())).unwrap();
    table.link_local(path, "/alias").unwrap();

    let (generation, before_open) = table.observe_shared(&window);
    let (fd, shared) = table.open_local_with_sharing(slot, &window).unwrap().unwrap();
    assert!(shared);
    assert_ne!(generation.load(Ordering::Acquire), before_open);
    table.close_local(fd.id);

    let (generation, closed) = table.observe_shared(&window);
    table.unlink_file(path, None).unwrap();
    assert_eq!(generation.load(Ordering::Acquire), closed);
    table.unlink_file("/alias", None).unwrap();
    assert_ne!(generation.load(Ordering::Acquire), closed);
}
