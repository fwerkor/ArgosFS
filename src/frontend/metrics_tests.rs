use super::*;
use crate::BackendKind;
use tempfile::tempdir;

fn fixture() -> (tempfile::TempDir, Vec<std::path::PathBuf>, Volume) {
    let dir = tempdir().unwrap();
    let paths = (0..3)
        .map(|i| {
            let p = dir.path().join(format!("{i}.img"));
            std::fs::File::create(&p)
                .unwrap()
                .set_len(128 * 1024 * 1024)
                .unwrap();
            p
        })
        .collect::<Vec<_>>();
    let fs = Volume::format(BackendKind::LoopBlock, &paths, 2, 1, "metrics").unwrap();
    (dir, paths, fs)
}
fn request(address: SocketAddr, path: &str) -> String {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
        .unwrap();
    let mut body = String::new();
    stream.read_to_string(&mut body).unwrap();
    body
}
#[test]
fn certified_metrics_have_live_authenticated_health_and_capacity() {
    let (_dir, _paths, fs) = fixture();
    fs.write_file("/payload", b"payload", 0o600).unwrap();
    fs.transact(|p| {
        p.set_member_health("disk-0000", |h| {
            h.io_errors = 7;
            h.pending_sectors = 9;
        })
    })
    .unwrap();
    let text = render(&fs).unwrap();
    assert!(text.contains(&format!("argosfs_txid {}\n", fs.txid())));
    assert!(text.contains("argosfs_encryption_enabled 0"));
    assert!(text.contains("argosfs_disk_io_errors{disk=\"disk-0000\"} 7"));
    assert!(text.contains("argosfs_disk_pending_sectors{disk=\"disk-0000\"} 9"));
    assert_eq!(text.matches("# HELP argosfs_disk_used_bytes").count(), 1);
}
#[test]
fn certified_server_http_bind_conflict_and_lease_lifetime() {
    let (_dir, paths, fs) = fixture();
    let server = MountedMetricsServer::start(&fs, "127.0.0.1:0").unwrap();
    let addr = server.local_addr();
    assert!(MountedMetricsServer::start(&fs, &addr.to_string()).is_err());
    for path in ["/", "/metrics"] {
        let response = request(addr, path);
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("argosfs_txid"));
    }
    assert!(request(addr, "/not-found").starts_with("HTTP/1.1 404"));
    // The default scrape must not run the exhaustive tier/namespace audit.
    assert!(!request(addr, "/metrics").contains("argosfs_tier_inodes"));
    let full = request(addr, "/metrics/full");
    assert!(full.starts_with("HTTP/1.1 200 OK"));
    assert!(full.contains("argosfs_tier_inodes"));
    fs.write_file("/next", b"data", 0o600).unwrap();
    assert!(request(addr, "/metrics").contains(&format!("argosfs_txid {}\n", fs.txid())));
    drop(fs);
    assert!(Volume::open(BackendKind::LoopBlock, &paths, false).is_err());
    drop(server);
    assert!(TcpStream::connect(addr).is_err());
    Volume::open(BackendKind::LoopBlock, &paths, false).unwrap();
}
#[test]
fn data_plane_and_commit_phase_metrics_are_live() {
    let (_dir, _paths, fs) = fixture();
    fs.write_file("/payload", &[], 0o600).unwrap();
    let ino = fs.resolve_path("/payload", true).unwrap();
    fs.write_inode_range(ino, 0, &vec![7u8; 8192]).unwrap();
    let text = render(&fs).unwrap();
    for kind in [
        "range_accepted",
        "range_aligned_append",
        "range_rewrite_input",
        "shard_payload_written",
    ] {
        assert!(
            text.contains(&format!(
                "argosfs_data_plane_bytes_total{{kind=\"{kind}\"}}"
            )),
            "missing {kind}: {text}"
        );
    }
    assert!(
        text.contains("argosfs_data_plane_bytes_total{kind=\"range_accepted\"} 8192"),
        "{text}"
    );
    assert!(
        text.contains("argosfs_data_plane_bytes_total{kind=\"range_aligned_append\"} 8192"),
        "{text}"
    );
    assert!(
        text.contains("argosfs_data_plane_bytes_total{kind=\"range_rewrite_input\"} 0"),
        "{text}"
    );
    assert!(text.contains("argosfs_commit_phase_duration_seconds_count{phase=\"total\"}"));
    assert!(text.contains("argosfs_commit_phase_duration_seconds_count{phase=\"prepare\"}"));
    assert!(text.contains("argosfs_commit_phase_duration_seconds_count{phase=\"body\"}"));
    for kind in ["logical", "allocator"] {
        let prefix = format!("argosfs_metadata_body_pages_total{{kind=\"{kind}\"}}");
        let line = text
            .lines()
            .find(|line| line.starts_with(&prefix))
            .unwrap_or_else(|| panic!("missing {kind} body pages: {text}"));
        assert_ne!(line, format!("{prefix} 0"), "{text}");
    }
    for result in ["checked", "damaged", "repaired"] {
        assert!(
            text.contains(&format!(
                "argosfs_background_verify_objects_total{{result=\"{result}\"}}"
            )),
            "missing background verify {result}: {text}"
        );
    }
}

#[test]
fn mount_counters_export_independent_success_and_failure_totals() {
    let text = render_managed_counters(ManagedMountCounters {
        write_transactions: 4,
        grouped_writes: 9,
        write_errors: 2,
        sync_requests: 5,
        sync_errors: 1,
        kernel_writeback: true,
        deferred_metadata: true,
        filesystem_wide_sync: false,
        ..Default::default()
    });
    for expected in [
        "argosfs_write_transactions_total 4",
        "argosfs_grouped_writes_total 9",
        "argosfs_write_transaction_errors_total 2",
        "argosfs_sync_requests_total 5",
        "argosfs_sync_errors_total 1",
        "argosfs_kernel_writeback_enabled 1",
        "argosfs_metadata_deferred_enabled 1",
        "argosfs_filesystem_wide_sync_available 0",
    ] {
        assert!(text.contains(expected), "{expected}");
    }
}

#[test]
fn metric_emitter_escapes_labels_and_deduplicates_metadata() {
    let mut output = String::new();
    let mut emitter = MetricEmitter::new(&mut output);
    let label = "slash\\quote\"line\nend";
    emitter.metric("sample_metric", "sample help", 1.5, &[("disk", label)]);
    emitter.metric("sample_metric", "sample help", 2.5, &[]);
    drop(emitter);
    assert_eq!(output.matches("# HELP sample_metric").count(), 1);
    assert_eq!(output.matches("# TYPE sample_metric gauge").count(), 1);
    assert!(output.contains("disk=\"slash\\\\quote\\\"line\\nend\""));
    assert!(output.contains("sample_metric 2.5"));
    assert_eq!(escape_label_value("plain"), "plain");
    assert_eq!(escape_label_value("\\\"\n"), "\\\\\\\"\\n");
}
