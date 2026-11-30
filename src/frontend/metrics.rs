use crate::advanced_io;
use crate::error::Result;
use crate::storage::raw::paged_metadata::objects::ManagedFilesystem;
use crate::types::DiskStatus;
use crate::volume::ArgosFs;
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
type Renderer = Arc<dyn Fn(bool) -> Result<String> + Send + Sync>;
use std::thread;
use std::time::Duration;

pub fn serve(volume: ArgosFs, listen: &str) -> Result<()> {
    let listener = TcpListener::bind(listen)?;
    let render = legacy_renderer(volume);
    serve_listener(listener, render)
}

/// Optional HTTP server sharing the mounted volume's counters. Dropping it
/// stops the listener and drains accepted request workers before releasing the
/// final mounted-volume handle, so clean-unmount cannot race a live scrape.
pub struct MountedMetricsServer {
    stop: Sender<()>,
    join: Option<thread::JoinHandle<()>>,
    address: SocketAddr,
}

impl MountedMetricsServer {
    pub fn start(volume: &ArgosFs, listen: &str) -> Result<Self> {
        Self::start_renderer(listen, legacy_renderer(volume.clone()))
    }

    pub(crate) fn start_managed(
        listen: &str,
        render: impl Fn(bool) -> Result<String> + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::start_renderer(listen, Arc::new(render))
    }

    fn start_renderer(listen: &str, render: Renderer) -> Result<Self> {
        // Bind synchronously so a port conflict fails the mount cleanly.
        let listener = TcpListener::bind(listen)?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let (stop, receiver) = mpsc::channel();
        let join = thread::Builder::new()
            .name("argosfs-metrics".to_string())
            .spawn(move || {
                let mut clients: Vec<thread::JoinHandle<()>> = Vec::new();
                loop {
                    // Check the stop signal even under a continuous stream
                    // of requests. Otherwise shutdown could starve in accept.
                    match receiver.try_recv() {
                        Ok(()) | Err(mpsc::TryRecvError::Disconnected) => break,
                        Err(mpsc::TryRecvError::Empty) => {}
                    }
                    match listener.accept() {
                        Ok((stream, _)) => {
                            clients.retain(|client| !client.is_finished());
                            if clients.len() < 32 {
                                clients.push(spawn_client(render.clone(), stream));
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            match receiver.recv_timeout(Duration::from_millis(50)) {
                                Err(RecvTimeoutError::Timeout) => continue,
                                Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                            }
                        }
                        Err(err) => {
                            eprintln!("argosfs: metrics listener failed: {err}");
                            break;
                        }
                    }
                }
                // An accepted client's ArgosFs clone must be dropped before
                // the mount can finish its final clean-unmount checkpoint.
                // Read/write timeouts bound requests stalled on network I/O.
                for client in clients {
                    let _ = client.join();
                }
            })?;
        Ok(Self {
            stop,
            join: Some(join),
            address,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.address
    }
}

impl Drop for MountedMetricsServer {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn spawn_client(render: Renderer, stream: TcpStream) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut stream = stream;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        let _ = handle_client(&render, &mut stream);
    })
}

fn legacy_renderer(volume: ArgosFs) -> Renderer {
    Arc::new(move |commit_only| {
        Ok(if commit_only {
            render_commit_metrics(&volume)
        } else {
            render(&volume)
        })
    })
}

fn serve_listener(listener: TcpListener, render: Renderer) -> Result<()> {
    let mut clients: Vec<thread::JoinHandle<()>> = Vec::new();
    for stream in listener.incoming() {
        let stream = stream?;
        clients.retain(|client| !client.is_finished());
        if clients.len() < 32 {
            clients.push(spawn_client(render.clone(), stream));
        }
    }
    Ok(())
}

pub(crate) fn serve_managed(fs: ManagedFilesystem, listen: &str) -> Result<()> {
    serve_listener(
        TcpListener::bind(listen)?,
        Arc::new(move |commit_only| render_managed(&fs, !commit_only)),
    )
}

/// Full tier telemetry may walk the namespace; commit-only scrapes do not.
#[derive(Clone, Copy, Default)]
pub(crate) struct ManagedMountCounters {
    pub write_transactions: u64,
    pub grouped_writes: u64,
    pub write_errors: u64,
    pub create_transactions: u64,
    pub grouped_creates: u64,
    pub create_errors: u64,
    pub sync_requests: u64,
    pub sync_errors: u64,
    pub kernel_writeback: bool,
}

pub(crate) fn render_managed_counters(counters: ManagedMountCounters) -> String {
    let mut out = String::new();
    let mut emitter = MetricEmitter::new(&mut out);
    for (name, help, count) in [
        (
            "argosfs_write_transactions_total",
            "Successful certified FUSE write transactions",
            counters.write_transactions,
        ),
        (
            "argosfs_grouped_writes_total",
            "Writes included in multi-request certified transactions",
            counters.grouped_writes,
        ),
        (
            "argosfs_write_transaction_errors_total",
            "Failed certified write transaction attempts",
            counters.write_errors,
        ),
        (
            "argosfs_create_transactions_total",
            "Successful certified FUSE create transactions",
            counters.create_transactions,
        ),
        (
            "argosfs_grouped_creates_total",
            "Creates included in multi-request certified transactions",
            counters.grouped_creates,
        ),
        (
            "argosfs_create_transaction_errors_total",
            "Failed certified create transaction attempts",
            counters.create_errors,
        ),
        (
            "argosfs_sync_requests_total",
            "FUSE flush and fsync requests completed",
            counters.sync_requests,
        ),
        (
            "argosfs_sync_errors_total",
            "Failed FUSE flush and fsync requests",
            counters.sync_errors,
        ),
    ] {
        emitter.typed_metric(name, help, count as f64, &[], "counter");
    }
    emitter.metric(
        "argosfs_kernel_writeback_enabled",
        "Negotiated kernel writeback cache",
        u8::from(counters.kernel_writeback) as f64,
        &[],
    );
    out
}

pub(crate) fn render_managed(fs: &ManagedFilesystem, include_tiers: bool) -> Result<String> {
    if fs.configuration_fenced() {
        return Err(crate::error::ArgosError::IndeterminateCommit(
            "configuration outcome requires reopen".into(),
        ));
    }
    let mut out = String::new();
    let mut emitter = MetricEmitter::new(&mut out);
    emitter.metric(
        "argosfs_txid",
        "Certified metadata transaction id",
        fs.txid() as f64,
        &[],
    );
    emitter.metric(
        "argosfs_encryption_enabled",
        "Whether payload encryption is enabled",
        u8::from(fs.active_key_epoch()?.is_some()) as f64,
        &[],
    );
    if let Some(pages) = fs.minimum_backed_free_pages()? {
        emitter.metric(
            "argosfs_metadata_free_pages",
            "Minimum backed free metadata pages across members",
            pages as f64,
            &[],
        );
    }
    let replicas = fs.metadata_replica_health();
    for (name, count) in [
        ("configured", replicas.configured),
        ("present", replicas.present),
        ("current", replicas.current),
        ("certified", replicas.certified),
        ("quorum", replicas.quorum),
    ] {
        emitter.metric(
            "argosfs_metadata_replicas",
            "Metadata replica counts by certification state",
            count as f64,
            &[("state", name)],
        );
    }
    for disk in fs.capacity_usage()? {
        let labels = [("disk", disk.disk_id.as_str())];
        emitter.metric(
            "argosfs_disk_capacity_bytes",
            "Authenticated data capacity",
            disk.capacity as f64,
            &labels,
        );
        emitter.metric(
            "argosfs_disk_used_bytes",
            "Allocated data bytes",
            disk.capacity.saturating_sub(disk.free) as f64,
            &labels,
        );
        emitter.metric(
            "argosfs_disk_free_bytes",
            "Authenticated free data bytes",
            disk.free as f64,
            &labels,
        );
    }
    // Live-namespace placement per tier. The audit walks the namespace, so
    // this is reported as a maintenance gauge rather than a hot counter.
    if let Some(tiers) = include_tiers.then(|| fs.tier_usage().ok()).flatten() {
        for (tier, usage) in tiers {
            let name = match tier {
                crate::types::StorageTier::Hot => "hot",
                crate::types::StorageTier::Warm => "warm",
                crate::types::StorageTier::Cold => "cold",
            };
            let labels = [("tier", name)];
            emitter.metric(
                "argosfs_tier_inodes",
                "Live namespace inodes per storage tier",
                usage.inodes as f64,
                &labels,
            );
            emitter.metric(
                "argosfs_tier_logical_bytes",
                "Live namespace logical bytes per storage tier",
                usage.logical_bytes as f64,
                &labels,
            );
        }
    }
    Ok(out)
}

pub fn render(volume: &ArgosFs) -> String {
    let meta = volume.metadata_snapshot();
    let health = volume.health_report();
    let mut out = String::new();
    let mut emitter = MetricEmitter::new(&mut out);
    emitter.metric(
        "argosfs_txid",
        "Volume metadata transaction id",
        meta.txid as f64,
        &[],
    );
    emitter.metric(
        "argosfs_files",
        "Number of regular files",
        health.files as f64,
        &[],
    );
    emitter.metric(
        "argosfs_encryption_enabled",
        "Whether built-in encryption is enabled",
        u8::from(meta.encryption.enabled) as f64,
        &[],
    );
    emitter.metric(
        "argosfs_io_uring_available",
        "Whether io_uring can be initialized",
        u8::from(advanced_io::io_uring_available()) as f64,
        &[],
    );
    for disk in health.disks {
        let labels = [("disk", disk.id.as_str())];
        emitter.metric(
            "argosfs_disk_used_bytes",
            "Used shard bytes",
            disk.used_bytes as f64,
            &labels,
        );
        emitter.metric(
            "argosfs_disk_capacity_bytes",
            "Recorded disk capacity bytes",
            disk.capacity_bytes as f64,
            &labels,
        );
        emitter.metric(
            "argosfs_disk_risk_score",
            "Self-driving disk risk score",
            disk.risk_score,
            &labels,
        );
        emitter.metric(
            "argosfs_disk_online",
            "Disk online status",
            u8::from(disk.status == DiskStatus::Online) as f64,
            &labels,
        );
        emitter.metric(
            "argosfs_disk_read_latency_ms",
            "Disk read latency EWMA",
            disk.read_latency_ewma_ms,
            &labels,
        );
        emitter.metric(
            "argosfs_disk_write_latency_ms",
            "Disk write latency EWMA",
            disk.write_latency_ewma_ms,
            &labels,
        );
    }
    emit_read_cache_metrics(volume, &mut emitter);
    emit_commit_metrics(volume, &mut emitter);
    out
}

/// A metadata-lock-independent scrape for diagnosing long-held metadata writers.
/// Unlike full /metrics, this does not call metadata_snapshot or health_report.
pub fn render_commit_metrics(volume: &ArgosFs) -> String {
    let mut out = String::new();
    let mut emitter = MetricEmitter::new(&mut out);
    emit_read_cache_metrics(volume, &mut emitter);
    emit_commit_metrics(volume, &mut emitter);
    out
}

fn emit_read_cache_metrics(volume: &ArgosFs, emitter: &mut MetricEmitter<'_>) {
    let cache = volume.read_cache_stats();
    for (kind, key) in [
        ("memory_hit", "hits"),
        ("l2_hit", "l2_hits"),
        ("miss", "misses"),
    ] {
        if let Some(value) = cache.get(key).and_then(serde_json::Value::as_u64) {
            emitter.typed_metric(
                "argosfs_read_cache_requests_total",
                "Verified decoded-stripe cache lookups by outcome",
                value as f64,
                &[("result", kind)],
                "counter",
            );
        }
    }
    for (name, key) in [
        (
            "argosfs_read_cache_direct_copy_bytes_total",
            "direct_copy_bytes",
        ),
        ("argosfs_read_cache_l2_read_bytes_total", "l2_read_bytes"),
    ] {
        if let Some(value) = cache.get(key).and_then(serde_json::Value::as_u64) {
            emitter.typed_metric(
                name,
                "Read-cache data bytes since volume open",
                value as f64,
                &[],
                "counter",
            );
        }
    }
    for (name, key) in [
        (
            "argosfs_read_cache_l2_admission_frozen_total",
            "l2_admission_frozen",
        ),
        (
            "argosfs_read_cache_l2_admission_oversize_total",
            "l2_admission_oversize",
        ),
        (
            "argosfs_read_cache_l2_queue_dropped_total",
            "l2_queue_dropped",
        ),
        ("argosfs_read_cache_l2_evictions_total", "l2_evictions"),
        ("argosfs_read_cache_l2_writes_total", "l2_writes"),
        ("argosfs_read_cache_l2_errors_total", "l2_errors"),
    ] {
        if let Some(value) = cache.get(key).and_then(serde_json::Value::as_u64) {
            emitter.typed_metric(
                name,
                "L2 cache admission and eviction events since volume open",
                value as f64,
                &[],
                "counter",
            );
        }
    }
    for (name, key) in [
        ("argosfs_read_cache_l2_loaded_items", "l2_loaded_items"),
        ("argosfs_read_cache_l2_loaded_bytes", "l2_loaded_bytes"),
        ("argosfs_read_cache_memory_bytes", "memory_bytes"),
        ("argosfs_read_cache_memory_items", "memory_items"),
        ("argosfs_read_cache_l2_bytes", "l2_bytes"),
        ("argosfs_read_cache_l2_pending_bytes", "l2_pending_bytes"),
        ("argosfs_read_cache_l2_items", "l2_items"),
        ("argosfs_read_cache_l2_hot_bytes", "l2_hot_bytes"),
        ("argosfs_read_cache_l2_hot_items", "l2_hot_items"),
        ("argosfs_read_cache_l2_stream_frozen", "l2_stream_frozen"),
    ] {
        if let Some(value) = cache.get(key).and_then(serde_json::Value::as_u64) {
            emitter.metric(
                name,
                "Current decoded-stripe cache residency",
                value as f64,
                &[],
            );
        }
    }
}

fn emit_commit_metrics(volume: &ArgosFs, emitter: &mut MetricEmitter<'_>) {
    // The counter families share the non-blocking commit-only metrics endpoint.
    // `shard_payload_written` covers all data-plane writers (including
    // repair/rebalance), while `range_accepted` covers successful range writes.
    // Their ratio is only meaningful over an isolated foreground benchmark.
    for (kind, bytes) in volume.commit_metrics().data_plane_byte_snapshots() {
        emitter.typed_metric(
            "argosfs_data_plane_bytes_total",
            "Successful data-plane payload bytes by accounting stage (metadata I/O excluded)",
            bytes as f64,
            &[("kind", kind)],
            "counter",
        );
    }
    for (reason, count, errors) in volume.commit_metrics().writeback_flush_snapshots() {
        emitter.typed_metric(
            "argosfs_writeback_flushes_total",
            "Dirty FUSE extent flush attempts by reason (full or prefix)",
            count as f64,
            &[("reason", reason)],
            "counter",
        );
        emitter.typed_metric(
            "argosfs_writeback_flush_errors_total",
            "Failed dirty FUSE extent flush attempts by reason",
            errors as f64,
            &[("reason", reason)],
            "counter",
        );
    }
    for (kind, bytes) in volume.commit_metrics().raw_write_byte_snapshots() {
        emitter.typed_metric(
            "argosfs_raw_metadata_write_bytes_total",
            "Successful mounted-volume raw metadata write payload bytes; excludes mount-time recovery",
            bytes as f64,
            &[("kind", kind)],
            "counter",
        );
    }
    for (kind, bytes) in volume.commit_metrics().checkpoint_cow_byte_snapshots() {
        emitter.typed_metric(
            "argosfs_checkpoint_cow_bytes_total",
            "Raw rollover checkpoint target bytes physically read or safely reused",
            bytes as f64,
            &[("kind", kind)],
            "counter",
        );
    }
    for (strategy, attempts) in volume.commit_metrics().rollover_member_strategy_snapshots() {
        emitter.typed_metric(
            "argosfs_checkpoint_rollover_member_strategy_total",
            "Attempted raw journal rollover member writes by checkpoint strategy",
            attempts as f64,
            &[("strategy", strategy)],
            "counter",
        );
    }
    for (reason, attempts) in volume.commit_metrics().checkpoint_reason_snapshots() {
        emitter.typed_metric(
            "argosfs_checkpoint_reason_total",
            "Mounted-volume full checkpoint attempts by cause; excludes mount-time recovery",
            attempts as f64,
            &[("reason", reason)],
            "counter",
        );
    }
    for (reason, buckets, total_ns) in volume.commit_metrics().writeback_flush_duration_snapshots()
    {
        emitter.writeback_flush_histogram(reason, &buckets, total_ns);
    }
    for (phase, snapshot) in volume.commit_metrics().read_snapshots() {
        let labels = [("phase", phase)];
        emitter.typed_metric(
            "argosfs_read_phase_duration_seconds_count",
            "Completed read path phase timings",
            snapshot.count as f64,
            &labels,
            "counter",
        );
        emitter.typed_metric(
            "argosfs_read_phase_duration_seconds_sum",
            "Total read path phase wall time",
            snapshot.total_ns as f64 / 1e9,
            &labels,
            "counter",
        );
        emitter.metric(
            "argosfs_read_phase_duration_seconds_max",
            "Maximum observed read path phase wall time",
            snapshot.max_ns as f64 / 1e9,
            &labels,
        );
    }
    for (phase, snapshot) in volume.commit_metrics().snapshots() {
        let labels = [("phase", phase)];
        emit_commit_phase(emitter, snapshot, &labels);
    }
    for (disk_id, phase, snapshot) in volume.commit_metrics().member_snapshots() {
        let labels = [("phase", phase), ("disk", disk_id.as_str())];
        emit_commit_phase(emitter, snapshot, &labels);
    }
}

fn emit_commit_phase(
    emitter: &mut MetricEmitter<'_>,
    snapshot: crate::commit_metrics::PhaseSnapshot,
    labels: &[(&str, &str)],
) {
    emitter.typed_metric(
        "argosfs_commit_phase_duration_seconds_count",
        "Number of completed metadata commit phase timings (including failures)",
        snapshot.count as f64,
        labels,
        "counter",
    );
    emitter.typed_metric(
        "argosfs_commit_phase_duration_seconds_sum",
        "Total observed metadata commit phase wall time in seconds",
        snapshot.total_ns as f64 / 1e9,
        labels,
        "counter",
    );
    emitter.metric(
        "argosfs_commit_phase_duration_seconds_max",
        "Maximum observed metadata commit phase wall time in seconds since volume opened",
        snapshot.max_ns as f64 / 1e9,
        labels,
    );
}

fn handle_client(render: &Renderer, stream: &mut TcpStream) -> Result<()> {
    let mut request = [0u8; 1024];
    let n = stream.read(&mut request)?;
    let first_line = std::str::from_utf8(&request[..n]).unwrap_or_default();
    let commit_only = first_line.starts_with("GET /commit-metrics ");
    let full = first_line.starts_with("GET /metrics ") || first_line.starts_with("GET / ");
    let (status, body) = if commit_only || full {
        match render(commit_only) {
            Ok(body) => ("200 OK", body),
            Err(_) => ("503 Service Unavailable", "# metadata unavailable\n".into()),
        }
    } else {
        ("404 Not Found", "# unsupported path\n".into())
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )?;
    Ok(())
}

struct MetricEmitter<'a> {
    out: &'a mut String,
    emitted: BTreeSet<String>,
}

impl<'a> MetricEmitter<'a> {
    fn new(out: &'a mut String) -> Self {
        Self {
            out,
            emitted: BTreeSet::new(),
        }
    }

    fn metric(&mut self, name: &str, help: &str, value: f64, labels: &[(&str, &str)]) {
        self.typed_metric(name, help, value, labels, "gauge");
    }

    fn writeback_flush_histogram(
        &mut self,
        reason: &str,
        buckets: &[u64; crate::commit_metrics::FLUSH_LATENCY_BUCKETS.len() + 1],
        total_ns: u64,
    ) {
        let base = "argosfs_writeback_flush_duration_seconds";
        if self.emitted.insert(base.to_string()) {
            self.out.push_str(
                "# HELP argosfs_writeback_flush_duration_seconds Writeback flush duration including per-inode queue wait\n# TYPE argosfs_writeback_flush_duration_seconds histogram\n",
            );
        }
        for (index, (le, _)) in crate::commit_metrics::FLUSH_LATENCY_BUCKETS
            .iter()
            .enumerate()
        {
            self.out.push_str(&format!(
                "{base}_bucket{{reason=\"{reason}\",le=\"{le}\"}} {}\n",
                buckets[index]
            ));
        }
        let count = buckets[crate::commit_metrics::FLUSH_LATENCY_BUCKETS.len()];
        self.out.push_str(&format!(
            "{base}_bucket{{reason=\"{reason}\",le=\"+Inf\"}} {count}\n{base}_count{{reason=\"{reason}\"}} {count}\n{base}_sum{{reason=\"{reason}\"}} {}\n",
            total_ns as f64 / 1e9
        ));
    }

    fn typed_metric(
        &mut self,
        name: &str,
        help: &str,
        value: f64,
        labels: &[(&str, &str)],
        metric_type: &str,
    ) {
        if self.emitted.insert(name.to_string()) {
            self.out.push_str(&format!(
                "# HELP {name} {help}\n# TYPE {name} {metric_type}\n"
            ));
        }
        self.out.push_str(name);
        if !labels.is_empty() {
            self.out.push('{');
            for (idx, (key, value)) in labels.iter().enumerate() {
                if idx > 0 {
                    self.out.push(',');
                }
                self.out
                    .push_str(&format!("{key}=\"{}\"", escape_label_value(value)));
            }
            self.out.push('}');
        }
        self.out.push_str(&format!(" {value}\n"));
    }
}

fn escape_label_value(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

#[cfg(test)]
#[path = "metrics_tests.rs"]
mod tests;
