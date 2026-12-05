use crate::error::Result;
use crate::storage::raw::paged_metadata::objects::ManagedFilesystem;
use crate::storage::raw::paged_metadata::PerformanceMetrics;
use crate::{storage::raw::managed_pool::ManagedPool, Volume};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
/// What a scrape is allowed to do. The default Prometheus paths are bounded;
/// the exhaustive namespace/tier audit is only reachable from an explicit
/// `/metrics/full` request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MetricsScope {
    Commit,
    Standard,
    Full,
}

type Renderer = Arc<dyn Fn(MetricsScope) -> Result<String> + Send + Sync>;
use std::thread;
use std::time::Duration;

pub fn serve(volume: Volume, listen: &str) -> Result<()> {
    let listener = TcpListener::bind(listen)?;
    let render = volume_renderer(volume);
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
    pub fn start(volume: &Volume, listen: &str) -> Result<Self> {
        Self::start_renderer(listen, volume_renderer(volume.clone()))
    }

    pub(crate) fn start_managed(
        listen: &str,
        render: impl Fn(MetricsScope) -> Result<String> + Send + Sync + 'static,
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
                // Drop accepted client handles before releasing the mounted pool lease.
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

fn volume_renderer(volume: Volume) -> Renderer {
    Arc::new(move |scope| volume.inspect(|pool| render_pool(pool, scope == MetricsScope::Full)))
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
    /// Writable publication policy actually in force. A synchronous mount is
    /// an explicit operator decision, never a silent fallback, so it has to
    /// be visible in telemetry.
    pub deferred_metadata: bool,
    pub filesystem_wide_sync: bool,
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
    emitter.metric(
        "argosfs_metadata_deferred_enabled",
        "Writable metadata publication is deferred behind explicit durability barriers",
        u8::from(counters.deferred_metadata) as f64,
        &[],
    );
    emitter.metric(
        "argosfs_filesystem_wide_sync_available",
        "Kernel forwards filesystem-wide sync to the daemon",
        u8::from(counters.filesystem_wide_sync) as f64,
        &[],
    );
    out
}

/// Data-plane byte accounting and certified-commit phase timings. The
/// counters are lock-free snapshots, so this is safe on `/commit-metrics`.
pub(crate) fn render_performance_metrics(metrics: &PerformanceMetrics) -> String {
    let mut out = String::new();
    let mut emitter = MetricEmitter::new(&mut out);
    for (kind, bytes) in metrics.data_plane_snapshots() {
        emitter.typed_metric(
            "argosfs_data_plane_bytes_total",
            "Successful data-plane payload bytes by accounting stage (metadata I/O excluded)",
            bytes as f64,
            &[("kind", kind)],
            "counter",
        );
    }
    for (kind, pages) in metrics.metadata_body_page_snapshots() {
        emitter.typed_metric(
            "argosfs_metadata_body_pages_total",
            "Physical metadata body pages written by replica plan stage",
            pages as f64,
            &[("kind", kind)],
            "counter",
        );
    }
    for (kind, objects) in metrics.background_verify_snapshots() {
        emitter.typed_metric(
            "argosfs_background_verify_objects_total",
            "Objects examined by delayed Autopilot payload verification",
            objects as f64,
            &[("result", kind)],
            "counter",
        );
    }
    for (phase, snapshot) in metrics.phase_snapshots() {
        let labels = [("phase", phase)];
        emitter.typed_metric(
            "argosfs_commit_phase_duration_seconds_count",
            "Number of completed certified metadata commit phase timings",
            snapshot.count as f64,
            &labels,
            "counter",
        );
        emitter.typed_metric(
            "argosfs_commit_phase_duration_seconds_sum",
            "Total observed certified metadata commit phase wall time in seconds",
            snapshot.total_ns as f64 / 1e9,
            &labels,
            "counter",
        );
        emitter.metric(
            "argosfs_commit_phase_duration_seconds_max",
            "Maximum observed certified metadata commit phase wall time in seconds",
            snapshot.max_ns as f64 / 1e9,
            &labels,
        );
    }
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
    // Bounded point cache for object/mapping records. A warm read still pays
    // a card round trip for every mapping that misses this cache.
    let metadata = fs.metadata_cache_info();
    for (name, value) in [
        ("entries", metadata.entries as f64),
        ("charged_bytes", metadata.charged_bytes as f64),
        ("budget_bytes", metadata.budget_bytes as f64),
        ("hits", metadata.hits as f64),
        ("misses", metadata.misses as f64),
    ] {
        emitter.metric(
            &format!("argosfs_metadata_cache_{name}"),
            "Bounded metadata point-cache gauges and counters",
            value,
            &[],
        );
    }
    // Verified decoded-block cache. These counters make a warm-read fix
    // observable before and after the physical-read measurement.
    if let Some(stats) = fs.block_cache_stats() {
        for (name, value) in stats {
            let Some(value) = value.as_f64() else {
                continue;
            };
            emitter.metric(
                &format!("argosfs_block_cache_{name}"),
                "Verified decoded-block cache counters and gauges",
                value,
                &[],
            );
        }
    }
    out.push_str(&render_performance_metrics(&fs.performance_metrics()));
    Ok(out)
}

pub fn render(volume: &Volume) -> Result<String> {
    volume.inspect(|pool| render_pool(pool, true))
}

pub(crate) fn render_pool(pool: &ManagedPool, include_tiers: bool) -> Result<String> {
    let mut out = render_managed(&pool.fs, include_tiers)?;
    if !include_tiers {
        return Ok(out);
    }
    let mut emitter = MetricEmitter::new(&mut out);
    for disk in pool.member_health()? {
        let labels = [("disk", disk.id.as_str())];
        for (name, help, value) in [
            (
                "argosfs_disk_risk_score",
                "Authenticated member risk score",
                disk.risk_score,
            ),
            (
                "argosfs_disk_predicted_failure",
                "Predicted member failure",
                u8::from(disk.predicted_failure) as f64,
            ),
            (
                "argosfs_disk_smart_stale",
                "Stale SMART evidence",
                u8::from(disk.smart_stale) as f64,
            ),
            (
                "argosfs_disk_pending_sectors",
                "Observed pending sectors",
                disk.health.pending_sectors as f64,
            ),
            (
                "argosfs_disk_io_errors",
                "Observed member I/O errors",
                disk.health.io_errors as f64,
            ),
        ] {
            emitter.metric(name, help, value, &labels);
        }
    }
    Ok(out)
}

fn handle_client(render: &Renderer, stream: &mut TcpStream) -> Result<()> {
    let mut request = [0u8; 1024];
    let n = stream.read(&mut request)?;
    let first_line = std::str::from_utf8(&request[..n]).unwrap_or_default();
    let path = first_line
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .split('?')
        .next()
        .unwrap_or_default();
    let scope = match path {
        "/commit-metrics" => Some(MetricsScope::Commit),
        "/metrics" | "/" => Some(MetricsScope::Standard),
        // The exhaustive tier/namespace audit is opt-in. A default Prometheus
        // scrape must not allocate the full record and object indexes.
        "/metrics/full" => Some(MetricsScope::Full),
        _ => None,
    };
    let (status, body) = match scope {
        Some(scope) => match render(scope) {
            Ok(body) => ("200 OK", body),
            Err(_) => ("503 Service Unavailable", "# metadata unavailable\n".into()),
        },
        None => ("404 Not Found", "# unsupported path\n".into()),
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
