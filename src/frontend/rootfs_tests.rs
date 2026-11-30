use super::*;
use crate::BackendKind;
use tempfile::tempdir;

fn fixture(count: usize, k: u32, m: u32) -> (tempfile::TempDir, Vec<std::path::PathBuf>, Volume) {
    let dir = tempdir().unwrap();
    let paths = (0..count)
        .map(|i| {
            let path = dir.path().join(format!("{i}.img"));
            std::fs::File::create(&path)
                .unwrap()
                .set_len(128 * 1024 * 1024)
                .unwrap();
            path
        })
        .collect::<Vec<_>>();
    let fs = Volume::format(BackendKind::LoopBlock, &paths, k, m, "root-preflight").unwrap();
    (dir, paths, fs)
}
#[test]
fn root_mount_modes_round_trip() {
    for name in ["rw", "ro", "degraded-ro", "degraded-rw", "recovery"] {
        assert_eq!(name.parse::<RootMountMode>().unwrap().as_str(), name);
    }
    assert!("auto".parse::<RootMountMode>().is_err());
}
#[test]
fn certified_root_preflight_validates_readonly_handoff_and_degraded_policy() {
    let (_dir, paths, fs) = fixture(3, 2, 1);
    assert!(preflight_volume(&fs, RootMountMode::ReadWrite).is_ok());
    let report = fs
        .inspect(|p| Ok(report_pool(p, RootMountMode::ReadOnly, true)))
        .unwrap();
    assert!(!report.ok);
    assert!(!report.can_mount_readonly);
    assert_eq!(
        report
            .issues
            .iter()
            .filter(|i| i.code == "root-mountpoint-missing")
            .count(),
        4
    );
    fs.write_file("/dev", b"not a directory", 0o644).unwrap();
    let report = fs
        .inspect(|p| Ok(report_pool(p, RootMountMode::ReadOnly, true)))
        .unwrap();
    assert!(report
        .issues
        .iter()
        .any(|i| i.code == "root-mountpoint-not-directory"));
    fs.unlink_path("/dev").unwrap();
    for path in ["/dev", "/proc", "/run", "/sys"] {
        fs.mkdir(path, 0o755).unwrap();
    }
    assert!(preflight_volume(&fs, RootMountMode::ReadOnly).is_ok());
    drop(fs);
    let fs = Volume::open(BackendKind::LoopBlock, &paths[..2], true).unwrap();
    let report = fs
        .inspect(|p| Ok(report_pool(p, RootMountMode::ReadWrite, true)))
        .unwrap();
    assert!(!report.ok);
    assert_eq!(report.recommended_mode, "degraded-ro");
    assert!(report
        .issues
        .iter()
        .any(|i| i.code == "degraded-rootfs-requires-explicit-mode"));
    assert!(matches!(
        preflight_volume(&fs, RootMountMode::ReadWrite),
        Err(ArgosError::ReadonlyRequired(_))
    ));
    assert!(preflight_volume(&fs, RootMountMode::DegradedReadOnly).is_ok());
    assert!(preflight_volume(&fs, RootMountMode::DegradedReadWrite).is_err());
}
#[test]
fn certified_root_preflight_fails_closed_when_payload_keys_are_locked() {
    let (_dir, paths, fs) = fixture(1, 1, 0);
    fs.enable_encryption("preflight key").unwrap();
    assert!(preflight_volume(&fs, RootMountMode::ReadWrite).is_ok());
    drop(fs);
    let fs = Volume::open(BackendKind::LoopBlock, &paths, false).unwrap();
    let report = fs
        .inspect(|p| Ok(report_pool(p, RootMountMode::ReadWrite, true)))
        .unwrap();
    assert!(!report.ok);
    assert_eq!(report.recommended_mode, "recovery");
    assert!(report
        .issues
        .iter()
        .any(|i| i.code == "missing-payload-keys"));
    fs.unlock("preflight key").unwrap();
    assert!(preflight_volume(&fs, RootMountMode::ReadWrite).is_ok());
}
