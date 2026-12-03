//! Namespace behavior through the production certified library API.
//! Migrated from the retired integration/namespace tests:
//! - invalid and overlong names, byte-exact names, unlink ctime;
//! - rename no-op/replacement, type and cycle errors, missing link source;
//! - open-unlink and rename-replaced orphan lifetime.
//!
//! Also qualifies atomic exchange under full quotas and historical snapshots.
use argosfs::storage::raw::paged_metadata::objects::NamespaceKind;
use argosfs::{BackendKind, Volume};
use std::{
    ffi::{OsStr, OsString},
    os::unix::ffi::OsStringExt,
    path::PathBuf,
};
use tempfile::TempDir;

fn fixture() -> (TempDir, Vec<PathBuf>, Volume) {
    let tmp = tempfile::tempdir().unwrap();
    let paths: Vec<_> = (0..3)
        .map(|i| {
            let p = tmp.path().join(format!("{i}.img"));
            std::fs::File::create(&p)
                .unwrap()
                .set_len(128 * 1024 * 1024)
                .unwrap();
            p
        })
        .collect();
    let fs = Volume::format(BackendKind::LoopBlock, &paths, 2, 1, "volume-api").unwrap();
    (tmp, paths, fs)
}

#[test]
fn exchange_is_atomic_quota_aware_and_snapshot_scoped() {
    let (_tmp, paths, fs) = fixture();
    fs.mkdir("/left", 0o755).unwrap();
    fs.mkdir("/right", 0o755).unwrap();
    fs.write_file("/left/a", b"aaaa", 0o600).unwrap();
    fs.write_file("/right/b", b"bbbb", 0o600).unwrap();
    let a = fs.resolve_path("/left/a", false).unwrap();
    let b = fs.resolve_path("/right/b", false).unwrap();
    fs.set_directory_quota("/left", 4).unwrap();
    fs.set_directory_quota("/right", 4).unwrap();
    fs.transact(|p| p.fs.fork_view("live", "before", false))
        .unwrap();
    let prior = fs.txid();
    fs.exchange_paths("/left/a", "/right/b").unwrap();
    assert_eq!(fs.txid(), prior + 1);
    assert_eq!(fs.resolve_path("/left/a", false).unwrap(), b);
    assert_eq!(fs.resolve_path("/right/b", false).unwrap(), a);
    assert_eq!(fs.directory_quota("/left").unwrap(), (Some(4), 4));
    assert_eq!(fs.directory_quota("/right").unwrap(), (Some(4), 4));
    fs.set_directory_quota("/left", 8).unwrap();
    fs.mkdir("/left/sub", 0o755).unwrap();
    fs.mkdir("/left/sub/nested", 0o755).unwrap();
    let sub = fs.resolve_path("/left/sub", false).unwrap();
    let right = fs.resolve_path("/right", false).unwrap();
    let before = fs.txid();
    assert!(fs.exchange_paths("/left/sub", "/left/sub/nested").is_err());
    assert_eq!(fs.txid(), before);
    fs.exchange_paths("/left/sub", "/right/b").unwrap();
    assert_eq!(fs.resolve_path("/right/b", false).unwrap(), sub);
    assert_eq!(fs.attr_inode(sub).unwrap().parent, right);
    assert_eq!(fs.attr_path("/left", false).unwrap().nlink(), 2);
    assert_eq!(fs.attr_path("/right", false).unwrap().nlink(), 3);
    fs.inspect(|p| {
        assert_eq!(p.fs.resolve_path("before", b"/left/a", false)?, a);
        assert_eq!(p.fs.resolve_path("before", b"/right/b", false)?, b);
        p.fs.audit().map(|_| ())
    })
    .unwrap();
    fs.sync().unwrap();
    drop(fs);
    let fs = Volume::open(BackendKind::LoopBlock, &paths, false).unwrap();
    assert_eq!(
        fs.resolve_path("/right/b/nested", false).unwrap(),
        fs.resolve_path("/right/b/nested", true).unwrap()
    );
    fs.inspect(|p| p.fs.audit()).unwrap();
}

#[test]
fn namespace_names_links_and_read_transactions() {
    let (_tmp, _paths, fs) = fixture();
    fs.write_file("/source", b"payload", 0o644).unwrap();
    let id = fs.resolve_path("/source", false).unwrap();
    let long = OsString::from("x".repeat(256));
    fs.transact(|p| {
        let t = p.fs.txid();
        for error in [
            p.fs.create("live", 1, b".", NamespaceKind::File, 0o644, 0, 0)
                .unwrap_err(),
            p.fs.create(
                "live",
                1,
                b"bad/name",
                NamespaceKind::Directory,
                0o755,
                0,
                0,
            )
            .unwrap_err(),
            p.fs.symlink("live", 1, b"", b"target", 0, 0).unwrap_err(),
        ] {
            assert_eq!(error.errno(), libc::EINVAL);
        }
        let name = long.as_encoded_bytes();
        for error in [
            p.fs.create("live", 1, name, NamespaceKind::File, 0o644, 0, 0)
                .unwrap_err(),
            p.fs.create("live", 1, name, NamespaceKind::Directory, 0o755, 0, 0)
                .unwrap_err(),
            p.fs.symlink("live", 1, name, b"target", 0, 0).unwrap_err(),
            p.fs.link("live", id, 1, name).unwrap_err(),
            p.fs.lookup("live", 1, name).unwrap_err(),
            p.fs.unlink("live", 1, name).unwrap_err(),
            p.fs.rename("live", 1, b"source", 1, name).unwrap_err(),
        ] {
            assert_eq!(error.errno(), libc::ENAMETOOLONG);
        }
        assert_eq!(p.fs.txid(), t);
        Ok(())
    })
    .unwrap();
    let raw = OsString::from_vec(vec![b'/', b'f', 0xff, b'x']);
    fs.write_file(&raw, b"bytes", 0o644).unwrap();
    let raw_id = fs.resolve_path(&raw, false).unwrap();
    assert!(fs
        .readdir(1)
        .unwrap()
        .contains(&(vec![b'f', 0xff, b'x'], raw_id)));
    fs.link_at(id, 1, OsStr::new("alias")).unwrap();
    let before = fs.attr_inode(id).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    fs.unlink_path("/alias").unwrap();
    let after = fs.attr_inode(id).unwrap();
    assert_eq!(after.nlink(), 1);
    assert!(after.ctime_ns > before.ctime_ns);
    let txid = fs.txid();
    assert_eq!(fs.read_inode(id).unwrap(), b"payload");
    fs.readdir(1).unwrap();
    assert_eq!(fs.txid(), txid);
    fs.inspect(|p| p.fs.audit()).unwrap();
}

#[test]
fn rename_and_open_orphans_preserve_inode_identity() {
    let (_tmp, _paths, fs) = fixture();
    fs.mkdir("/dir", 0o755).unwrap();
    fs.mkdir("/dir/sub", 0o755).unwrap();
    fs.write_file("/a", b"alpha", 0o644).unwrap();
    let ino = fs.resolve_path("/a", false).unwrap();
    fs.rename_path("/a", "/a").unwrap();
    fs.link_at(ino, 1, OsStr::new("b")).unwrap();
    fs.rename_path("/a", "/b").unwrap();
    assert_eq!(fs.attr_inode(ino).unwrap().nlink(), 2);
    assert_eq!(
        fs.rename_path("/a", "/dir").unwrap_err().errno(),
        libc::EISDIR
    );
    assert_eq!(
        fs.rename_path("/dir", "/a").unwrap_err().errno(),
        libc::ENOTDIR
    );
    assert_eq!(
        fs.rename_path("/dir", "/dir/sub/moved")
            .unwrap_err()
            .errno(),
        libc::EINVAL
    );
    assert_eq!(
        fs.link_at(9999, 1, OsStr::new("bad")).unwrap_err().errno(),
        libc::ENOENT
    );
    assert!(fs.resolve_path("/bad", false).is_err());
    fs.write_file("/c", b"charlie", 0o644).unwrap();
    fs.rename_path("/c", "/b").unwrap();
    assert_eq!(fs.read_file("/a", true).unwrap(), b"alpha");
    assert_eq!(fs.attr_inode(ino).unwrap().nlink(), 1);
    assert_eq!(fs.read_file("/b", true).unwrap(), b"charlie");
    fs.unlink_path("/b").unwrap();
    fs.write_file("/target", b"open-target", 0o644).unwrap();
    let target = fs.resolve_path("/target", false).unwrap();
    fs.transact(|p| p.fs.rename_preserving_target("live", 1, b"a", 1, b"target"))
        .unwrap();
    assert_eq!(fs.read_file("/target", false).unwrap(), b"alpha");
    assert_eq!(fs.attr_inode(target).unwrap().nlink(), 0);
    assert_eq!(fs.read_inode(target).unwrap(), b"open-target");
    fs.transact(|p| p.fs.reap_orphan("live", target)).unwrap();
    assert!(fs.attr_inode(target).is_err());
    fs.transact(|p| p.fs.unlink_preserving("live", 1, b"target"))
        .unwrap();
    assert!(fs.resolve_path("/target", false).is_err());
    assert_eq!(fs.attr_inode(ino).unwrap().nlink(), 0);
    assert_eq!(fs.read_inode(ino).unwrap(), b"alpha");
    fs.transact(|p| p.fs.reap_orphan("live", ino)).unwrap();
    assert!(fs.attr_inode(ino).is_err());
    fs.inspect(|p| p.fs.audit()).unwrap();
}

#[test]
fn bounded_range_updates_preserve_other_objects_and_sparse_contents() {
    let (_tmp, paths, fs) = fixture();
    fs.set_compression(argosfs::Compression::None, 0).unwrap();
    let data: Vec<u8> = (0..(512 * 1024)).map(|i| (i % 251) as u8).collect();
    fs.write_file("/data", &data, 0o644).unwrap();
    let ino = fs.resolve_path("/data", false).unwrap();
    let before = fs.file_object(ino, 0).unwrap().unwrap();
    let tail = fs.file_object(ino, 393216).unwrap().unwrap();
    assert_ne!(before.id, tail.id);
    let tx = fs.txid();
    assert_eq!(fs.write_inode_range(ino, 900000, b"").unwrap(), 0);
    assert_eq!(fs.txid(), tx);
    assert_eq!(fs.attr_inode(ino).unwrap().size, data.len() as u64);
    let mut expected = data;
    fs.write_inode_range(ino, 17, b"patched").unwrap();
    expected[17..24].copy_from_slice(b"patched");
    assert_ne!(fs.file_object(ino, 0).unwrap().unwrap(), before);
    assert_eq!(fs.file_object(ino, 393216).unwrap().unwrap(), tail);
    assert_eq!(fs.read_inode(ino).unwrap(), expected);
    fs.truncate_inode(ino, 400001).unwrap();
    expected.truncate(400001);
    assert_eq!(fs.read_inode(ino).unwrap(), expected);
    let old = fs.attr_inode(ino).unwrap().allocated_sectors;
    fs.truncate_inode(ino, 64 * 1024 * 1024).unwrap();
    assert_eq!(fs.attr_inode(ino).unwrap().allocated_sectors, old);
    fs.write_inode_range(ino, 63 * 1024 * 1024, b"end").unwrap();
    fs.inspect(|p| {
        assert_eq!(
            p.fs.read_at("live", ino, 400000, 8)?,
            [expected[400000], 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            p.fs.read_at("live", ino, 63 * 1024 * 1024 - 2, 7)?,
            b"\0\0end\0\0"
        );
        p.fs.audit()
    })
    .unwrap();
    fs.sync().unwrap();
    drop(fs);
    let fs = Volume::open(BackendKind::LoopBlock, &paths, false).unwrap();
    fs.inspect(|p| {
        assert_eq!(p.fs.read_at("live", ino, 0, expected.len())?, expected);
        assert_eq!(
            p.fs.read_at("live", ino, 63 * 1024 * 1024 - 2, 7)?,
            b"\0\0end\0\0"
        );
        p.fs.audit()
    })
    .unwrap();
}

#[test]
fn certified_setgid_inheritance_native_symlinks_and_special_nodes() {
    let (_tmp, paths, fs) = fixture();
    fs.transact(|p| {
        let dir = p.fs.create(
            "live",
            1,
            b"shared",
            NamespaceKind::Directory,
            0o2770,
            1234,
            5678,
        )?;
        let child = p.fs.create(
            "live",
            dir,
            b"child",
            NamespaceKind::Directory,
            0o750,
            1111,
            2222,
        )?;
        let file =
            p.fs.create("live", dir, b"file", NamespaceKind::File, 0o640, 1111, 2222)?;
        let link = p.fs.symlink("live", dir, b"link", b"file", 1111, 2222)?;
        let fifo = p.fs.mknod(
            "live",
            dir,
            b"fifo",
            libc::S_IFIFO | 0o640,
            0,
            0,
            1111,
            2222,
        )?;
        for id in [child, file, link, fifo] {
            let node = p.fs.stat("live", id)?;
            assert_eq!((node.uid, node.gid), (1111, 5678));
        }
        assert_eq!(p.fs.stat("live", child)?.mode & 0o2000, 0o2000);
        assert_eq!(p.fs.stat("live", file)?.mode & 0o2000, 0);
        assert_eq!(p.fs.stat("live", fifo)?.kind, NamespaceKind::Fifo);
        assert_eq!(p.fs.readlink("live", link)?, b"file");
        assert_eq!(p.fs.resolve_path("live", b"/shared/link", true)?, file);
        assert_eq!(p.fs.resolve_path("live", b"/shared/child/..", true)?, dir);
        let tx = p.fs.txid();
        assert!(p.fs.write_at("live", fifo, 0, b"x", &p.layout).is_err());
        assert!(p.fs.write_at("live", dir, 0, b"x", &p.layout).is_err());
        assert_eq!(p.fs.txid(), tx);
        p.fs.audit()
    })
    .unwrap();
    fs.sync().unwrap();
    drop(fs);
    let fs = Volume::open(BackendKind::LoopBlock, &paths, false).unwrap();
    assert_eq!(
        fs.attr_path("/shared/fifo", false).unwrap().kind,
        NamespaceKind::Fifo
    );
    assert_eq!(fs.attr_path("/shared/child", false).unwrap().gid, 5678);
    fs.inspect(|p| p.fs.audit()).unwrap();
}

#[test]
fn raw_format_refuses_unknown_or_existing_data_and_duplicate_members() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a.img");
    let b = tmp.path().join("b.img");
    for path in [&a, &b] {
        std::fs::File::create(path)
            .unwrap()
            .set_len(128 * 1024 * 1024)
            .unwrap();
    }
    use std::os::unix::fs::FileExt;
    let file = std::fs::OpenOptions::new().write(true).open(&a).unwrap();
    file.write_all_at(b"LUKS\xba\xbe", 0).unwrap();
    file.sync_all().unwrap();
    assert!(Volume::format(
        BackendKind::LoopBlock,
        std::slice::from_ref(&a),
        1,
        0,
        "unsafe"
    )
    .is_err());
    let mut signature = [0; 6];
    std::fs::File::open(&a)
        .unwrap()
        .read_exact_at(&mut signature, 0)
        .unwrap();
    assert_eq!(&signature, b"LUKS\xba\xbe");
    assert!(Volume::format(
        BackendKind::LoopBlock,
        &[b.clone(), b.clone()],
        1,
        1,
        "duplicate"
    )
    .is_err());
    let fs = Volume::format(
        BackendKind::LoopBlock,
        std::slice::from_ref(&b),
        1,
        0,
        "safe",
    )
    .unwrap();
    fs.write_file("/kept", b"kept", 0o600).unwrap();
    drop(fs);
    assert!(Volume::format(
        BackendKind::LoopBlock,
        std::slice::from_ref(&b),
        1,
        0,
        "overwrite"
    )
    .is_err());
    let fs = Volume::open(BackendKind::LoopBlock, &[b], false).unwrap();
    assert_eq!(fs.read_file("/kept", false).unwrap(), b"kept");
}
