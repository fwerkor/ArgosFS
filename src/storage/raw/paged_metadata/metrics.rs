//! Lock-free mounted-volume counters for the certified v3 engine.
//!
//! These counters are intentionally process-local and reset when a handle is
//! opened. They do not persist samples, take metadata locks, or change write
//! ordering.
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Payload accounting for a successful foreground write.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DataPlaneByteKind {
    RangeAccepted,
    RangeAlignedAppend,
    RangeRewriteInput,
    ShardPayloadWritten,
}

impl DataPlaneByteKind {
    pub(crate) const ALL: [Self; 4] = [
        Self::RangeAccepted,
        Self::RangeAlignedAppend,
        Self::RangeRewriteInput,
        Self::ShardPayloadWritten,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::RangeAccepted => "range_accepted",
            Self::RangeAlignedAppend => "range_aligned_append",
            Self::RangeRewriteInput => "range_rewrite_input",
            Self::ShardPayloadWritten => "shard_payload_written",
        }
    }
}

/// Certified metadata transaction stages.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CommitPhase {
    Total,
    Prepare,
    Body,
    Root,
    Certificate,
    DeferredDrain,
    Materialize,
    Payload,
    PayloadVerify,
}

impl CommitPhase {
    pub(crate) const ALL: [Self; 9] = [
        Self::Total,
        Self::Prepare,
        Self::Body,
        Self::Root,
        Self::Certificate,
        Self::DeferredDrain,
        Self::Materialize,
        Self::Payload,
        Self::PayloadVerify,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Total => "total",
            Self::Prepare => "prepare",
            Self::Body => "body",
            Self::Root => "root",
            Self::Certificate => "certificate",
            Self::DeferredDrain => "deferred_drain",
            Self::Materialize => "materialize",
            Self::Payload => "payload",
            Self::PayloadVerify => "payload_verify",
        }
    }
}

#[derive(Default)]
struct PhaseCounters {
    count: AtomicU64,
    total_ns: AtomicU64,
    max_ns: AtomicU64,
}

impl PhaseCounters {
    fn observe(&self, duration: Duration) {
        let nanos = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
        self.total_ns.fetch_add(nanos, Ordering::Relaxed);
        self.max_ns.fetch_max(nanos, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct PhaseSnapshot {
    pub count: u64,
    pub total_ns: u64,
    pub max_ns: u64,
}

/// Counters shared by the mounted frontend and the storage engine.
#[derive(Default)]
pub(crate) struct PerformanceMetrics {
    data_plane: [AtomicU64; DataPlaneByteKind::ALL.len()],
    phases: [PhaseCounters; CommitPhase::ALL.len()],
}

impl PerformanceMetrics {
    pub(crate) fn add_data_plane_bytes(&self, kind: DataPlaneByteKind, bytes: usize) {
        let bytes = u64::try_from(bytes).unwrap_or(u64::MAX);
        let counter = &self.data_plane[kind as usize];
        let mut current = counter.load(Ordering::Relaxed);
        loop {
            let next = current.saturating_add(bytes);
            match counter.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }

    pub(crate) fn data_plane_snapshots(&self) -> impl Iterator<Item = (&'static str, u64)> + '_ {
        DataPlaneByteKind::ALL.into_iter().map(|kind| {
            (
                kind.name(),
                self.data_plane[kind as usize].load(Ordering::Relaxed),
            )
        })
    }

    pub(crate) fn observe(&self, phase: CommitPhase, duration: Duration) {
        self.phases[phase as usize].observe(duration);
    }

    pub(crate) fn phase_snapshots(
        &self,
    ) -> impl Iterator<Item = (&'static str, PhaseSnapshot)> + '_ {
        CommitPhase::ALL.into_iter().map(|phase| {
            let counters = &self.phases[phase as usize];
            (
                phase.name(),
                PhaseSnapshot {
                    count: counters.count.load(Ordering::Relaxed),
                    total_ns: counters.total_ns.load(Ordering::Relaxed),
                    max_ns: counters.max_ns.load(Ordering::Relaxed),
                },
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_are_monotonic_and_saturating() {
        let metrics = PerformanceMetrics::default();
        metrics.add_data_plane_bytes(DataPlaneByteKind::RangeAccepted, 1024);
        metrics.add_data_plane_bytes(DataPlaneByteKind::RangeAccepted, 2048);
        let accepted = metrics
            .data_plane_snapshots()
            .find(|(kind, _)| *kind == "range_accepted")
            .unwrap()
            .1;
        assert_eq!(accepted, 3072);
        metrics.observe(CommitPhase::Prepare, Duration::from_millis(2));
        let snapshot = metrics
            .phase_snapshots()
            .find(|(phase, _)| *phase == "prepare")
            .unwrap()
            .1;
        assert_eq!(snapshot.count, 1);
        assert_eq!(snapshot.total_ns, 2_000_000);
        assert_eq!(snapshot.max_ns, 2_000_000);
    }
}
