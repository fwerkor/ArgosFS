//! Independent utility and production CLI tests, with no retired pool engine.
use argosfs::util::{content_hash_hex, directory_size};
use argosfs::{cache::BlockCache, crypto};
use std::fs;
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use tempfile::TempDir;
fn argosfs_binary() -> String {
    std::env::var("CARGO_BIN_EXE_argosfs").unwrap_or_else(|_| {
        let mut path = std::env::current_exe().unwrap();
        path.pop();
        if path.ends_with("deps") {
            path.pop();
        }
        path.push("argosfs");
        path.to_string_lossy().to_string()
    })
}

fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn segmented_cat(binary: &str, volume: &std::path::Path, path: &str) -> Vec<u8> {
    let out = Command::new(binary)
        .arg("cat")
        .arg(volume)
        .arg(path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn segmented_host_volume(volume: &std::path::Path, binary: &str) {
    let status = Command::new(binary)
        .arg("mkfs")
        .arg(volume)
        .args(["--disks", "2", "--k", "2", "--m", "0"])
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn key_files_accept_crlf_line_endings() {
    let _env_guard = env_lock();
    let tmp = TempDir::new().unwrap();
    let key_file = tmp.path().join("key");
    fs::write(&key_file, b"secret\r\n").unwrap();

    std::env::set_var("ARGOSFS_KEY_FILE", &key_file);
    assert_eq!(crypto::passphrase_from_env().unwrap().unwrap(), "secret");
    std::env::remove_var("ARGOSFS_KEY_FILE");
}

#[test]
fn encrypted_host_scrub_accepts_both_environment_key_sources() {
    let dir = TempDir::new().unwrap();
    let volume = dir.path().join("volume");
    let local = dir.path().join("payload");
    let key = dir.path().join("key");
    let payload = vec![b'a'; 32768];
    fs::write(&local, &payload).unwrap();
    fs::write(&key, "test key\r\n").unwrap();
    let binary = argosfs_binary();
    let root = volume.to_str().unwrap();
    let run = |args: &[&str], inline: Option<&str>, file: bool| {
        let mut cmd = Command::new(&binary);
        cmd.args(args)
            .env_remove("ARGOSFS_KEY")
            .env_remove("ARGOSFS_KEY_FILE");
        if let Some(value) = inline {
            cmd.env("ARGOSFS_KEY", value);
        }
        if file {
            cmd.env("ARGOSFS_KEY_FILE", &key);
        }
        cmd.output().unwrap()
    };
    let check = |out: std::process::Output| {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    };
    check(run(
        &["mkfs", root, "--disks", "3", "--k", "2", "--m", "1"],
        None,
        false,
    ));
    check(run(
        &["put", root, local.to_str().unwrap(), "/payload"],
        None,
        false,
    ));
    check(run(
        &[
            "enable-encryption",
            root,
            "--key-file",
            key.to_str().unwrap(),
        ],
        None,
        false,
    ));
    assert!(!run(&["cat", root, "/payload"], None, false)
        .status
        .success());
    assert!(!run(&["scrub", root], None, false).status.success());
    assert!(!run(&["cat", root, "/payload"], Some("wrong"), false)
        .status
        .success());
    for (inline, file) in [(Some("test key"), false), (Some("wrong"), true)] {
        assert_eq!(
            check(run(&["cat", root, "/payload"], inline, file)),
            payload
        );
        let report: serde_json::Value =
            serde_json::from_slice(&check(run(&["scrub", root], inline, file))).unwrap();
        assert_eq!(report["complete"], true);
        assert_eq!(report["failed"], 0);
        assert!(report["scanned"].as_u64().unwrap() > 0);
    }
}

#[test]
fn l2_cache_enforces_limit_and_evicts_bad_entries() {
    let tmp = TempDir::new().unwrap();
    let cache = BlockCache::new(tmp.path(), 0, 6);
    cache.put("a", b"1234").unwrap();
    cache.put("b", b"5678").unwrap();
    assert!(directory_size(tmp.path()) <= 6);

    let corrupt_root = tmp.path().join("corrupt");
    let cache = BlockCache::new(&corrupt_root, 16, 128);
    cache.put("bad", b"stale").unwrap();
    assert!(cache
        .get("bad", Some(&content_hash_hex(b"fresh")))
        .is_none());
    assert_eq!(cache.stats()["memory_items"], serde_json::json!(0));
    assert_eq!(directory_size(&corrupt_root), 0);
}

#[test]
fn l2_cache_write_failure_does_not_break_memory_cache() {
    let tmp = TempDir::new().unwrap();
    let blocked_root = tmp.path().join("not-a-directory");
    fs::write(&blocked_root, b"file blocks cache directory creation").unwrap();
    let cache = BlockCache::new(&blocked_root, 16, 1024);

    cache.put("block", b"data").unwrap();

    assert_eq!(
        cache
            .get("block", Some(&content_hash_hex(b"data")))
            .unwrap(),
        b"data"
    );
    assert_eq!(cache.stats()["l2_errors"].as_u64().unwrap(), 1);
    assert_eq!(cache.stats()["l2_writes"].as_u64().unwrap(), 0);
}

#[test]
fn l2_cache_hit_protects_reused_entry_across_prune() {
    let tmp = TempDir::new().unwrap();

    {
        let cache = BlockCache::new(tmp.path(), 0, 8);
        cache.put("old-hot", b"1111").unwrap();
        cache.put("old-cold", b"2222").unwrap();
    }

    let cache = BlockCache::new(tmp.path(), 4, 8);
    assert_eq!(
        cache
            .get("old-hot", Some(&content_hash_hex(b"1111")))
            .unwrap(),
        b"1111"
    );
    assert_eq!(cache.stats()["l2_hits"].as_u64().unwrap(), 1);

    cache.put("new", b"3333").unwrap();

    // A reused entry is protected. The two never-reused entries are both
    // candidates for the cold-entry eviction, so exactly one of them remains.
    assert_eq!(
        cache
            .get("old-hot", Some(&content_hash_hex(b"1111")))
            .unwrap(),
        b"1111"
    );
    let survivors = [
        cache
            .get("old-cold", Some(&content_hash_hex(b"2222")))
            .is_some(),
        cache.get("new", Some(&content_hash_hex(b"3333"))).is_some(),
    ]
    .into_iter()
    .filter(|present| *present)
    .count();
    assert_eq!(survivors, 1);
}

#[test]
fn l2_cache_hit_promotes_to_memory_without_rewriting_l2() {
    let tmp = TempDir::new().unwrap();
    let cache = BlockCache::new(tmp.path(), 4, 1024);
    cache.put("block", b"data").unwrap();
    drop(cache);
    let cache = BlockCache::new(tmp.path(), 4, 1024);
    assert_eq!(
        cache
            .get("block", Some(&content_hash_hex(b"data")))
            .unwrap(),
        b"data"
    );
    assert_eq!(cache.stats()["l2_hits"].as_u64().unwrap(), 1);
    assert_eq!(cache.stats()["l2_writes"].as_u64().unwrap(), 0);
}

#[test]
fn export_tree_replaces_existing_leaf_symlink_without_following_it() {
    let tmp = TempDir::new().unwrap();
    let volume = tmp.path().join("volume");
    let export = tmp.path().join("export");
    let outside = tmp.path().join("outside.txt");
    let binary = argosfs_binary();

    segmented_host_volume(&volume, &binary);
    let local = tmp.path().join("file.txt");
    fs::write(&local, b"inside export").unwrap();
    assert!(Command::new(&binary)
        .arg("mkdir")
        .arg(&volume)
        .arg("/data")
        .status()
        .unwrap()
        .success());
    assert!(Command::new(&binary)
        .arg("put")
        .arg(&volume)
        .arg(&local)
        .arg("/data/file.txt")
        .status()
        .unwrap()
        .success());

    // A nonempty destination is refused outright, so an attacker-planted
    // symlink cannot be written through by a stale export target.
    fs::create_dir_all(export.join("data")).unwrap();
    fs::write(&outside, b"outside sentinel").unwrap();
    std::os::unix::fs::symlink(&outside, export.join("data/file.txt")).unwrap();
    let refused = Command::new(&binary)
        .arg("export-tree")
        .arg(&volume)
        .arg(&export)
        .status()
        .unwrap();
    assert!(!refused.success());
    assert_eq!(fs::read(&outside).unwrap(), b"outside sentinel");

    // Exporting into a fresh directory produces a regular file, never a link.
    let fresh = tmp.path().join("fresh");
    let status = Command::new(&binary)
        .arg("export-tree")
        .arg(&volume)
        .arg(&fresh)
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(fs::read(&outside).unwrap(), b"outside sentinel");
    assert_eq!(
        fs::read(fresh.join("data/file.txt")).unwrap(),
        b"inside export"
    );
    assert!(!fs::symlink_metadata(fresh.join("data/file.txt"))
        .unwrap()
        .file_type()
        .is_symlink());
}

#[test]
fn import_tree_creates_nested_destination_directories() {
    let tmp = TempDir::new().unwrap();
    let volume = tmp.path().join("volume");
    let source = tmp.path().join("source");
    let binary = argosfs_binary();

    segmented_host_volume(&volume, &binary);
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("file.txt"), b"nested import").unwrap();

    let status = Command::new(&binary)
        .arg("import-tree")
        .arg(&volume)
        .arg(&source)
        .arg("/nested/dest")
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(
        segmented_cat(&binary, &volume, "/nested/dest/file.txt"),
        b"nested import"
    );
}

#[test]
fn import_tree_rejects_dotdot_destination_without_side_effects() {
    let tmp = TempDir::new().unwrap();
    let volume = tmp.path().join("volume");
    let source = tmp.path().join("source");
    let binary = argosfs_binary();

    segmented_host_volume(&volume, &binary);
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("file.txt"), b"clean import").unwrap();

    // A destination containing `..` is rejected, not silently normalized:
    // normalization is exactly the class of bug that lets an import escape the
    // directory the operator named.
    let refused = Command::new(&binary)
        .arg("import-tree")
        .arg(&volume)
        .arg(&source)
        .arg("/nested/../clean/./dest/")
        .status()
        .unwrap();
    assert!(!refused.success());
    // Rejection must not leave the intermediate directory behind either.
    for path in ["/nested", "/clean"] {
        assert!(!Command::new(&binary)
            .arg("stat")
            .arg(&volume)
            .arg(path)
            .status()
            .unwrap()
            .success());
    }
    // The same tree imports cleanly into a literal path.
    assert!(Command::new(&binary)
        .arg("import-tree")
        .arg(&volume)
        .arg(&source)
        .arg("/clean/dest")
        .status()
        .unwrap()
        .success());
    assert_eq!(
        segmented_cat(&binary, &volume, "/clean/dest/file.txt"),
        b"clean import"
    );
}

#[test]
fn host_metadata_is_private_and_reopen_hardens_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let volume = dir.path().join("volume");
    fs::create_dir(&volume).unwrap();
    let binary = argosfs_binary();
    segmented_host_volume(&volume, &binary);
    let system = volume.join(".argosfs");
    let members = system.join("host");
    let image = members.join("disk-0000.img");
    let mode = |path: &std::path::Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&system), 0o700);
    assert_eq!(mode(&members), 0o700);
    assert_eq!(mode(&image), 0o600);
    let file = dir.path().join("payload");
    fs::write(&file, b"private contents").unwrap();
    assert!(Command::new(&binary)
        .arg("put")
        .arg(&volume)
        .arg(&file)
        .arg("/file")
        .status()
        .unwrap()
        .success());
    for path in [&system, &members] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::set_permissions(&image, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        segmented_cat(&binary, &volume, "/file"),
        b"private contents"
    );
    assert_eq!(mode(&system), 0o700);
    assert_eq!(mode(&members), 0o700);
    assert_eq!(mode(&image), 0o600);
    // Reject symlinked internal directories rather than modifying another tree.
    let other = dir.path().join("other");
    fs::create_dir(&other).unwrap();
    let evil = dir.path().join("invalid-volume");
    fs::create_dir(&evil).unwrap();
    std::os::unix::fs::symlink(&other, evil.join(".argosfs")).unwrap();
    assert!(!Command::new(&binary)
        .arg("mkfs")
        .arg(&evil)
        .args(["--disks", "1", "--k", "1", "--m", "0"])
        .status()
        .unwrap()
        .success());
    assert!(fs::read_dir(other).unwrap().next().is_none());
}
