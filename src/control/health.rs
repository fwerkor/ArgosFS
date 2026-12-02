use crate::error::{ArgosError, Result};
use crate::types::{
    Disk, DiskClass, DiskProbe, DiskStatus, HealthCounters, HealthDiskReport, StorageTier,
};
use crate::util::{ensure_dir, now_f64};
use serde_json::Value;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::process::Command;
use std::time::Instant;

const SMART_EVIDENCE_HALF_LIFE_SEC: f64 = 24.0 * 60.0 * 60.0;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SmartCounterObservations {
    pub reallocated_sectors: bool,
    pub crc_errors: bool,
    pub io_errors: bool,
}

impl SmartCounterObservations {
    #[cfg(test)]
    pub(crate) const fn all() -> Self {
        Self {
            reallocated_sectors: true,
            crc_errors: true,
            io_errors: true,
        }
    }

    fn any(self) -> bool {
        self.reallocated_sectors || self.crc_errors || self.io_errors
    }
}

#[cfg(test)]
pub(crate) fn update_smart_evidence(
    previous: &HealthCounters,
    current: &mut HealthCounters,
    now: f64,
    establish_baseline: bool,
) {
    update_smart_evidence_for_observations(
        previous,
        current,
        now,
        establish_baseline,
        SmartCounterObservations::all(),
    );
}

pub(crate) fn update_smart_evidence_for_observations(
    previous: &HealthCounters,
    current: &mut HealthCounters,
    now: f64,
    establish_baseline: bool,
    observations: SmartCounterObservations,
) {
    if !observations.any() {
        return;
    }
    let initialized =
        previous.last_smart_refresh_at > 0.0 || previous.smart_evidence_updated_at > 0.0;
    let elapsed = if previous.smart_evidence_updated_at > 0.0 {
        (now - previous.smart_evidence_updated_at).max(0.0)
    } else {
        0.0
    };
    let mut evidence = if previous.smart_evidence_score > 0.0 && elapsed > 0.0 {
        previous.smart_evidence_score * 0.5_f64.powf(elapsed / SMART_EVIDENCE_HALF_LIFE_SEC)
    } else {
        previous.smart_evidence_score
    };

    current.recent_reallocated_delta = previous.recent_reallocated_delta;
    current.recent_reallocated_delta_at = previous.recent_reallocated_delta_at;
    current.recent_crc_delta = previous.recent_crc_delta;
    current.recent_crc_delta_at = previous.recent_crc_delta_at;
    current.recent_io_error_delta = previous.recent_io_error_delta;
    current.recent_io_error_delta_at = previous.recent_io_error_delta_at;

    if establish_baseline && !initialized {
        if observations.reallocated_sectors {
            current.recent_reallocated_delta = 0;
            current.recent_reallocated_delta_at = 0.0;
        }
        if observations.crc_errors {
            current.recent_crc_delta = 0;
            current.recent_crc_delta_at = 0.0;
        }
        if observations.io_errors {
            current.recent_io_error_delta = 0;
            current.recent_io_error_delta_at = 0.0;
        }
    } else {
        if observations.reallocated_sectors {
            current.recent_reallocated_delta = current
                .reallocated_sectors
                .saturating_sub(previous.reallocated_sectors);
            current.recent_reallocated_delta_at = if current.recent_reallocated_delta > 0 {
                now
            } else {
                0.0
            };
            evidence += (current.recent_reallocated_delta as f64 / 400.0).min(0.25);
        }
        if observations.crc_errors {
            current.recent_crc_delta = current.crc_errors.saturating_sub(previous.crc_errors);
            current.recent_crc_delta_at = if current.recent_crc_delta > 0 {
                now
            } else {
                0.0
            };
            evidence += (current.recent_crc_delta as f64 / 500.0).min(0.12);
        }
        if observations.io_errors {
            current.recent_io_error_delta = current.io_errors.saturating_sub(previous.io_errors);
            current.recent_io_error_delta_at = if current.recent_io_error_delta > 0 {
                now
            } else {
                0.0
            };
            evidence += (current.recent_io_error_delta as f64 / 100.0).min(0.25);
        }
    }
    current.smart_evidence_score = evidence.clamp(0.0, 1.0);
    current.smart_evidence_updated_at = now;
}

fn recent_delta_is_fresh(observed_at: f64, now: f64) -> bool {
    observed_at > 0.0 && (now - observed_at).max(0.0) <= SMART_EVIDENCE_HALF_LIFE_SEC
}

pub(crate) fn recent_io_error_spike(health: &HealthCounters, now: f64) -> bool {
    health.recent_io_error_delta >= 40
        && recent_delta_is_fresh(health.recent_io_error_delta_at, now)
}

pub fn risk_report(disk: &Disk, _disk_path: &Path) -> HealthDiskReport {
    let now = now_f64();
    let used_bytes = disk.used_bytes;
    let available_bytes = disk.capacity_bytes.saturating_sub(used_bytes);
    let mut score = 0.0;
    let mut reasons = Vec::new();
    match disk.status {
        DiskStatus::Failed | DiskStatus::Offline => {
            score += 1.0;
            reasons.push(format!("{:?}", disk.status).to_ascii_lowercase());
        }
        DiskStatus::Degraded | DiskStatus::Draining => {
            score += 0.35;
            reasons.push(format!("{:?}", disk.status).to_ascii_lowercase());
        }
        DiskStatus::Online | DiskStatus::Removed => {}
    }
    if disk.health.recent_reallocated_delta > 0
        && recent_delta_is_fresh(disk.health.recent_reallocated_delta_at, now)
    {
        reasons.push("reallocated-sectors-increasing".to_string());
    } else if disk.health.reallocated_sectors > 0 {
        reasons.push("reallocated-sectors-history".to_string());
    }
    if disk.health.pending_sectors > 0 {
        score += (disk.health.pending_sectors as f64 / 100.0).min(0.25);
        reasons.push("pending-sectors".to_string());
    }
    if disk.health.recent_crc_delta > 0
        && recent_delta_is_fresh(disk.health.recent_crc_delta_at, now)
    {
        reasons.push("crc-errors-increasing".to_string());
    } else if disk.health.crc_errors > 0 {
        reasons.push("crc-errors-history".to_string());
    }
    if disk.health.recent_io_error_delta > 0
        && recent_delta_is_fresh(disk.health.recent_io_error_delta_at, now)
    {
        reasons.push("io-errors-increasing".to_string());
    } else if disk.health.io_errors > 0 {
        reasons.push("io-errors-history".to_string());
    }
    let smart_evidence =
        if disk.health.smart_evidence_score > 0.0 && disk.health.smart_evidence_updated_at > 0.0 {
            let age = (now - disk.health.smart_evidence_updated_at).max(0.0);
            disk.health.smart_evidence_score * 0.5_f64.powf(age / SMART_EVIDENCE_HALF_LIFE_SEC)
        } else {
            disk.health.smart_evidence_score
        };
    if smart_evidence > 0.0 {
        score += smart_evidence;
        reasons.push("recent-smart-change".to_string());
    }
    if disk.health.smart_status_failed {
        score = score.max(1.0);
        reasons.push("smart-status-failed".to_string());
    }
    if disk.health.latency_ms > 50.0 {
        score += ((disk.health.latency_ms - 50.0) / 500.0).min(0.20);
        reasons.push("high-latency".to_string());
    }
    if disk.health.wear_percent > 80.0 {
        score += ((disk.health.wear_percent - 80.0) / 100.0).min(0.20);
        reasons.push("wear".to_string());
    }
    if disk.health.temperature_c > 55.0 {
        score += ((disk.health.temperature_c - 55.0) / 80.0).min(0.10);
        reasons.push("temperature".to_string());
    }
    let smart_stale = disk.health.last_smart_refresh_at <= 0.0
        || now - disk.health.last_smart_refresh_at > 24.0 * 60.0 * 60.0;
    if smart_stale {
        reasons.push("smart-stale-or-unavailable".to_string());
    }
    if disk.capacity_bytes > 0 && used_bytes as f64 / disk.capacity_bytes as f64 > 0.92 {
        score += 0.10;
        reasons.push("near-capacity".to_string());
    }
    let score = score.min(1.0);
    let predicted_failure = score >= 0.65
        || disk.health.pending_sectors >= 8
        || recent_io_error_spike(&disk.health, now)
        || disk.health.smart_status_failed
        || disk.status == DiskStatus::Failed;
    HealthDiskReport {
        id: disk.id.clone(),
        status: disk.status,
        tier: disk.tier,
        weight: disk.weight,
        used_bytes,
        capacity_bytes: disk.capacity_bytes,
        used_bytes_source: "metadata-counter".to_string(),
        capacity_source: disk.capacity_source,
        available_bytes,
        class: disk.class,
        backing_device: disk.backing_device.clone(),
        rotational: disk.rotational,
        numa_node: disk.numa_node,
        read_latency_ewma_ms: disk.read_latency_ewma_ms,
        write_latency_ewma_ms: disk.write_latency_ewma_ms,
        observed_read_mib_s: disk.observed_read_mib_s,
        observed_write_mib_s: disk.observed_write_mib_s,
        risk_score: score,
        predicted_failure,
        smart_stale,
        reasons,
        health: disk.health.clone(),
    }
}

pub fn probe_disk_path(path: &Path, benchmark_bytes: usize) -> DiskProbe {
    let mut probe = DiskProbe {
        recommended_weight: 1.0,
        recommended_tier: StorageTier::Warm,
        ..DiskProbe::default()
    };
    let metadata = fs::metadata(path).ok();
    let is_block_device = metadata
        .as_ref()
        .is_some_and(|metadata| metadata.file_type().is_block_device());
    if let Some(metadata) = metadata.as_ref() {
        let dev = if is_block_device {
            metadata.rdev()
        } else {
            metadata.dev()
        };
        if !is_block_device {
            probe.backing_fs_id = Some(format!("dev:{dev}"));
        }
        if let Some((block, backing)) = sysfs_block_from_dev(dev) {
            probe.sysfs_block = Some(block.clone());
            probe.backing_device = Some(backing);
            probe.rotational = read_bool(
                &Path::new("/sys/block")
                    .join(&block)
                    .join("queue/rotational"),
            );
            probe.numa_node = read_i32(
                &Path::new("/sys/block")
                    .join(&block)
                    .join("device/numa_node"),
            )
            .filter(|node| *node >= 0);
            probe.capacity_bytes = read_u64(&Path::new("/sys/block").join(&block).join("size"))
                .map(|sectors| sectors.saturating_mul(512))
                .unwrap_or(0);
            probe.class = classify_block(&block, probe.rotational);
        }
    }
    if !is_block_device {
        if let Ok((capacity, available)) = statvfs_capacity(path) {
            probe.capacity_bytes = capacity;
            probe.available_bytes = available;
        }
    }
    if benchmark_bytes > 0 && metadata.as_ref().is_some_and(|metadata| metadata.is_dir()) {
        if let Ok(result) = benchmark_path(path, benchmark_bytes) {
            probe.measured_write_mib_s = result.write_mib_s;
            probe.measured_read_mib_s = result.read_mib_s;
            probe.measured_write_latency_ms = result.write_latency_ms;
            probe.measured_read_latency_ms = result.read_latency_ms;
        }
    }
    let class_weight = match probe.class {
        DiskClass::Nvme => 4.0,
        DiskClass::Ssd => 2.5,
        DiskClass::Hdd => 1.0,
        DiskClass::Unknown => 1.0,
    };
    let measured = if probe.measured_read_mib_s > 0.0 || probe.measured_write_mib_s > 0.0 {
        ((probe.measured_read_mib_s + probe.measured_write_mib_s) / 2.0 / 180.0).clamp(0.5, 6.0)
    } else {
        class_weight
    };
    probe.recommended_weight = ((class_weight + measured) / 2.0).clamp(0.25, 8.0);
    probe.recommended_tier = match probe.class {
        DiskClass::Nvme | DiskClass::Ssd => StorageTier::Hot,
        DiskClass::Hdd => StorageTier::Cold,
        DiskClass::Unknown => {
            if probe.recommended_weight >= 2.0 {
                StorageTier::Hot
            } else {
                StorageTier::Warm
            }
        }
    };
    probe
}

pub fn refresh_smart(disk: &Disk) -> Result<HealthCounters> {
    let Some(device) = disk.backing_device.as_ref() else {
        return Err(ArgosError::Unsupported(format!(
            "disk {} has no probed backing device",
            disk.id
        )));
    };
    let output = Command::new("smartctl")
        .arg("-j")
        .arg("-a")
        .arg(device)
        .output()
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                ArgosError::Unsupported("smartctl is not installed".to_string())
            } else {
                ArgosError::Io(err)
            }
        })?;
    if output.stdout.is_empty() {
        return Err(ArgosError::Unsupported(format!(
            "smartctl produced no JSON for {}",
            device.display()
        )));
    }
    parse_smartctl_json(disk, &output.stdout)
}

/// Read-only SMART probe for background use. The subprocess is never run
/// while the mount owns its transaction lock. ATA power-mode failures are
/// not retried with a potentially waking command.
pub(crate) fn poll_smart(
    probe: &DiskProbe,
    cancelled: impl Fn() -> bool,
) -> Result<Option<Vec<u8>>> {
    use std::process::Stdio;
    let Some(device) = &probe.backing_device else {
        return Ok(None);
    };
    // Do not run smartctl against loop, device-mapper or unknown virtual
    // devices. Direct physical members and resolved backing disks are OK.
    let Some(block) = &probe.sysfs_block else {
        return Ok(None);
    };
    if !Path::new("/sys/block").join(block).join("device").exists() {
        return Ok(None);
    }
    let mut command = Command::new("smartctl");
    command.args(["-j", "-a"]);
    if probe.class != DiskClass::Nvme {
        command.args(["-n", "standby,3,5"]);
    }
    command
        .arg(device)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    poll_smart_command(command, cancelled)
}

fn poll_smart_command(
    mut command: Command,
    cancelled: impl Fn() -> bool,
) -> Result<Option<Vec<u8>>> {
    use std::time::Duration;
    if cancelled() {
        return Ok(None);
    }
    let mut child = command.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ArgosError::Unsupported("smartctl is not installed".into())
        } else {
            ArgosError::Io(e)
        }
    })?;
    let stdout = child.stdout.take().expect("SMART stdout pipe");
    // Drain concurrently so a large SMART log cannot block the child.
    let reader = std::thread::spawn(move || {
        let mut output = Vec::new();
        stdout.take(1024 * 1024).read_to_end(&mut output)?;
        Ok::<_, std::io::Error>(output)
    });
    let started = Instant::now();
    let status = loop {
        if cancelled() || started.elapsed() >= Duration::from_secs(15) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return Ok(None);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(e.into());
            }
        }
    };
    let output = reader
        .join()
        .map_err(|_| ArgosError::Message("SMART output reader failed".into()))??;
    // Bits 0 and 1 indicate invocation/open errors. 3 and 5 are the
    // explicitly requested standby / unsupported power-check exit codes.
    // Other nonzero SMART health bits are important telemetry, not errors.
    let Some(code) = status.code() else {
        return Ok(None);
    };
    if code & 3 != 0 || code == 5 || output.is_empty() {
        return Ok(None);
    }
    let value: Value = serde_json::from_slice(&output)?;
    if value
        .pointer("/smart_status/passed")
        .and_then(Value::as_bool)
        .is_none()
        && value
            .pointer("/nvme_smart_health_information_log")
            .is_none()
        && value.pointer("/ata_smart_attributes/table").is_none()
        && value
            .pointer("/temperature/current")
            .and_then(Value::as_f64)
            .is_none()
    {
        return Ok(None);
    }
    Ok(Some(output))
}

pub(crate) fn parse_smartctl_json(disk: &Disk, output: &[u8]) -> Result<HealthCounters> {
    let value: Value = serde_json::from_slice(output)?;
    Ok(parse_smart_health(&disk.health, &value, now_f64()))
}

pub(crate) fn parse_smart_health(
    previous: &HealthCounters,
    value: &Value,
    now: f64,
) -> HealthCounters {
    let mut health = previous.clone();
    let mut observed = std::collections::BTreeSet::new();
    let mut reallocated = None;
    let mut pending = None;
    let mut crc = None;
    let mut io_errors = None;
    let device_type = if value
        .pointer("/nvme_smart_health_information_log")
        .is_some()
    {
        "nvme"
    } else if value.pointer("/ata_smart_attributes/table").is_some() {
        "ata"
    } else {
        "unsupported"
    };
    if let Some(temp) = value
        .pointer("/temperature/current")
        .and_then(Value::as_f64)
    {
        health.temperature_c = temp;
        observed.insert("temperature_c");
    }
    if let Some(temp) = value
        .pointer("/nvme_smart_health_information_log/temperature")
        .and_then(Value::as_f64)
    {
        health.temperature_c = temp;
        observed.insert("temperature_c");
    }
    if let Some(used) = value
        .pointer("/nvme_smart_health_information_log/percentage_used")
        .and_then(Value::as_f64)
    {
        health.wear_percent = used.clamp(0.0, 100.0);
        observed.insert("wear_percent");
    }
    if let Some(errors) = value
        .pointer("/nvme_smart_health_information_log/media_errors")
        .and_then(Value::as_u64)
    {
        io_errors = Some(errors);
        observed.insert("io_errors");
    }
    if let Some(passed) = value
        .pointer("/smart_status/passed")
        .and_then(Value::as_bool)
    {
        health.smart_status_failed = !passed;
    }
    if let Some(table) = value
        .pointer("/ata_smart_attributes/table")
        .and_then(Value::as_array)
    {
        for row in table {
            let name = row.get("name").and_then(Value::as_str).unwrap_or_default();
            let raw = row
                .pointer("/raw/value")
                .and_then(Value::as_u64)
                .or_else(|| row.get("raw").and_then(Value::as_u64))
                .unwrap_or(0);
            match name {
                "Reallocated_Sector_Ct" | "Reallocated_Event_Count" => {
                    reallocated = Some(reallocated.unwrap_or(0).max(raw));
                    observed.insert("reallocated_sectors");
                }
                "Current_Pending_Sector" => {
                    pending = Some(raw);
                    observed.insert("pending_sectors");
                }
                "UDMA_CRC_Error_Count" | "CRC_Error_Count" => {
                    crc = Some(crc.unwrap_or(0).max(raw));
                    observed.insert("crc_errors");
                }
                _ => {}
            }
        }
    }
    if let Some(value) = reallocated {
        health.reallocated_sectors = value;
    }
    if let Some(value) = pending {
        health.pending_sectors = value;
    }
    if let Some(value) = crc {
        health.crc_errors = value;
    }
    if let Some(value) = io_errors {
        health.io_errors = value;
    }
    let expected = [
        "temperature_c",
        "wear_percent",
        "io_errors",
        "reallocated_sectors",
        "pending_sectors",
        "crc_errors",
    ];
    update_smart_evidence_for_observations(
        previous,
        &mut health,
        now,
        true,
        SmartCounterObservations {
            reallocated_sectors: reallocated.is_some(),
            crc_errors: crc.is_some(),
            io_errors: io_errors.is_some(),
        },
    );
    health.last_smart_refresh_at = now;
    health.smart_device_type = device_type.to_string();
    health.smart_fields_observed = observed.iter().map(|field| (*field).to_string()).collect();
    health.smart_fields_missing = expected
        .into_iter()
        .filter(|field| !observed.contains(field))
        .map(ToString::to_string)
        .collect();
    health
}

#[derive(Clone, Copy)]
struct BenchResult {
    read_mib_s: f64,
    write_mib_s: f64,
    read_latency_ms: f64,
    write_latency_ms: f64,
}

fn benchmark_path(path: &Path, bytes: usize) -> Result<BenchResult> {
    ensure_dir(path)?;
    let probe_path = path.join(format!(
        ".argosfs-probe-{}-{}",
        std::process::id(),
        now_f64().to_bits()
    ));
    let payload = (0..bytes).map(|idx| (idx % 251) as u8).collect::<Vec<_>>();
    let start = Instant::now();
    {
        let mut file = File::create(&probe_path)?;
        file.write_all(&payload)?;
        file.sync_all()?;
    }
    let write_sec = start.elapsed().as_secs_f64().max(0.000_001);
    let start = Instant::now();
    let mut read_back = Vec::with_capacity(bytes);
    File::open(&probe_path)?.read_to_end(&mut read_back)?;
    let read_sec = start.elapsed().as_secs_f64().max(0.000_001);
    let _ = fs::remove_file(&probe_path);
    let mib = bytes as f64 / (1024.0 * 1024.0);
    Ok(BenchResult {
        read_mib_s: mib / read_sec,
        write_mib_s: mib / write_sec,
        read_latency_ms: read_sec * 1000.0,
        write_latency_ms: write_sec * 1000.0,
    })
}

fn sysfs_block_from_dev(dev: u64) -> Option<(String, std::path::PathBuf)> {
    let major = linux_major(dev);
    let minor = linux_minor(dev);
    let sys_dev = Path::new("/sys/dev/block").join(format!("{major}:{minor}"));
    let target = fs::read_link(&sys_dev).ok()?;
    let mut after_block = false;
    for component in target.components() {
        let text = component.as_os_str().to_string_lossy();
        if after_block {
            let block = text.to_string();
            return Some((block.clone(), Path::new("/dev").join(block)));
        }
        if text == "block" {
            after_block = true;
        }
    }
    None
}

fn classify_block(block: &str, rotational: Option<bool>) -> DiskClass {
    if block.starts_with("nvme") {
        DiskClass::Nvme
    } else if rotational == Some(true) {
        DiskClass::Hdd
    } else if rotational == Some(false) {
        DiskClass::Ssd
    } else {
        DiskClass::Unknown
    }
}

fn read_bool(path: &Path) -> Option<bool> {
    fs::read_to_string(path)
        .ok()
        .and_then(|value| value.trim().parse::<u8>().ok())
        .map(|value| value != 0)
}

fn read_u64(path: &Path) -> Option<u64> {
    fs::read_to_string(path)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
}

fn read_i32(path: &Path) -> Option<i32> {
    fs::read_to_string(path)
        .ok()
        .and_then(|value| value.trim().parse::<i32>().ok())
}

fn statvfs_capacity(path: &Path) -> Result<(u64, u64)> {
    let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|err| ArgosError::Invalid(format!("invalid path for statvfs: {err}")))?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return Err(ArgosError::Io(std::io::Error::last_os_error()));
    }
    let stat = unsafe { stat.assume_init() };
    Ok((
        stat.f_blocks.saturating_mul(stat.f_frsize),
        stat.f_bavail.saturating_mul(stat.f_frsize),
    ))
}

fn linux_major(dev: u64) -> u64 {
    ((dev >> 8) & 0x0fff) | ((dev >> 32) & !0x0fff)
}

fn linux_minor(dev: u64) -> u64 {
    (dev & 0x00ff) | ((dev >> 12) & !0x00ff)
}

#[cfg(test)]
#[path = "health_tests.rs"]
mod tests;
