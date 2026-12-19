use crate::error::{ArgosError, Result};
use crate::storage::raw::{managed_pool::ManagedPool, paged_metadata::objects::NamespaceKind};
use crate::types::BackendKind;
use crate::Volume;
use serde::Serialize;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RootMountMode {
    ReadWrite,
    ReadOnly,
    DegradedReadOnly,
    DegradedReadWrite,
    Recovery,
}

#[derive(Clone, Debug, Serialize)]
pub struct RootPreflightReport {
    pub ok: bool,
    pub backend: BackendKind,
    pub mode: String,
    pub total_devices: usize,
    pub available_devices: usize,
    pub missing_devices: usize,
    pub redundancy: usize,
    pub degraded: bool,
    pub readonly: bool,
    pub can_mount_readonly: bool,
    pub can_mount_readwrite: bool,
    pub recommended_mode: String,
    pub replayed: bool,
    pub invalid_journal_entries: u64,
    pub issues: Vec<RootPreflightIssue>,
    pub errors: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RootPreflightIssue {
    pub severity: String,
    pub code: String,
    pub message: String,
}

impl std::str::FromStr for RootMountMode {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "rw" => Ok(Self::ReadWrite),
            "ro" => Ok(Self::ReadOnly),
            "degraded-ro" => Ok(Self::DegradedReadOnly),
            "degraded-rw" => Ok(Self::DegradedReadWrite),
            "recovery" => Ok(Self::Recovery),
            other => Err(format!("unknown root mount mode: {other}")),
        }
    }
}

impl RootMountMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadWrite => "rw",
            Self::ReadOnly => "ro",
            Self::DegradedReadOnly => "degraded-ro",
            Self::DegradedReadWrite => "degraded-rw",
            Self::Recovery => "recovery",
        }
    }

    fn is_readwrite(self) -> bool {
        matches!(self, Self::ReadWrite | Self::DegradedReadWrite)
    }

    fn is_readonly(self) -> bool {
        matches!(
            self,
            Self::ReadOnly | Self::DegradedReadOnly | Self::Recovery
        )
    }
}

/// Root preflight uses the same authenticated state as the production mount.
/// Ordinary mounts do not require initramfs switch_root mountpoints.
pub fn report_pool(pool: &ManagedPool, mode: RootMountMode, boot: bool) -> RootPreflightReport {
    let backend = pool.backend_kind();
    let total = pool.configured_devices().len();
    let readable = pool.has_read_quorum_per_vdev();
    let available = pool.available.len();
    let degraded = !pool.all_members_present();
    let readonly = mode.is_readonly();
    let mut issues = Vec::new();
    let mut error = |code: &str, message: String| {
        issues.push(RootPreflightIssue {
            severity: "error".into(),
            code: code.into(),
            message,
        });
    };
    let backend_ok = !boot || backend != BackendKind::Host;
    if !backend_ok {
        error(
            "unsupported-root-backend",
            "host backend is not a CapOS rootfs backend".into(),
        );
    }
    let keys_ready = match pool.fs.locked_key_epochs() {
        Ok(locked) if locked.is_empty() => true,
        Ok(locked) => {
            error(
                "missing-payload-keys",
                format!("missing payload keys for epochs {locked:?}"),
            );
            false
        }
        Err(e) => {
            error(
                "invalid-key-registry",
                format!("cannot validate payload keys: {e}"),
            );
            false
        }
    };
    let mut dirs_ready = true;
    if boot && readonly && mode != RootMountMode::Recovery {
        for path in ["/dev", "/proc", "/run", "/sys"] {
            let node = pool
                .fs
                .resolve_path("live", path.as_bytes(), true)
                .and_then(|id| pool.fs.stat("live", id));
            match node {
                Ok(inode) if inode.kind == NamespaceKind::Directory => {}
                Ok(_) => {
                    dirs_ready = false;
                    error(
                        "root-mountpoint-not-directory",
                        format!("{path} must be a directory for switch_root"),
                    );
                }
                Err(e) => {
                    dirs_ready = false;
                    error("root-mountpoint-missing", format!("{path}: {e}"));
                }
            }
        }
    }
    let can_mount_readonly = backend_ok && keys_ready && dirs_ready && readable;
    let can_mount_readwrite =
        backend_ok && keys_ready && !degraded && pool.fs.view_writable("live").unwrap_or(false);
    if !can_mount_readonly || (mode.is_readwrite() && !can_mount_readwrite) {
        error(
            "insufficient-root-layout",
            "requested root mode lacks sufficient certified members or a complete writable layout"
                .into(),
        );
    }
    if degraded && matches!(mode, RootMountMode::ReadOnly | RootMountMode::ReadWrite) {
        error(
            "degraded-rootfs-requires-explicit-mode",
            "degraded root requires an explicit degraded or recovery mode".into(),
        );
    }
    let errors = issues
        .iter()
        .map(|issue| issue.message.clone())
        .collect::<Vec<_>>();
    RootPreflightReport {
        ok: errors.is_empty(),
        backend,
        mode: mode.as_str().into(),
        total_devices: total,
        available_devices: available,
        missing_devices: total.saturating_sub(available),
        redundancy: pool.vdevs().iter().map(|v| v.m()).min().unwrap_or(0),
        degraded,
        readonly,
        can_mount_readonly,
        can_mount_readwrite,
        recommended_mode: if !backend_ok {
            "unsupported"
        } else if !keys_ready || !dirs_ready || !readable {
            "recovery"
        } else if degraded {
            "degraded-ro"
        } else {
            "rw"
        }
        .into(),
        replayed: false,
        invalid_journal_entries: 0,
        issues,
        errors,
    }
}

pub fn preflight_volume(volume: &Volume, mode: RootMountMode) -> Result<RootPreflightReport> {
    let report = volume.inspect(|pool| Ok(report_pool(pool, mode, true)))?;
    if report.ok {
        Ok(report)
    } else {
        let message = report.errors.join("; ");
        Err(if report.degraded && mode.is_readwrite() {
            ArgosError::ReadonlyRequired(message)
        } else {
            ArgosError::UnsafeMount(message)
        })
    }
}

#[cfg(test)]
#[path = "rootfs_tests.rs"]
mod tests;
