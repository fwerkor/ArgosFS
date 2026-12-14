//! Lock-free mounted-volume counters for the certified BlockTree engine.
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

/// Bounded delayed payload verification performed by Autopilot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BackgroundVerifyKind {
    Checked,
    Damaged,
    Repaired,
}

impl BackgroundVerifyKind {
    pub(crate) const ALL: [Self; 3] = [Self::Checked, Self::Damaged, Self::Repaired];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Checked => "checked",
            Self::Damaged => "damaged",
            Self::Repaired => "repaired",
        }
    }
}

/// Physical metadata body pages written for one certified replica plan.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MetadataBodyPageKind {
    /// Logical tree pages (namespace, object, mapping, ownership records).
    Logical,
    /// Persistent physical allocator pages.
    Allocator,
}

impl MetadataBodyPageKind {
    pub(crate) const ALL: [Self; 2] = [Self::Logical, Self::Allocator];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Logical => "logical",
            Self::Allocator => "allocator",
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
    metadata_body_pages: [AtomicU64; MetadataBodyPageKind::ALL.len()],
    background_verify: [AtomicU64; BackgroundVerifyKind::ALL.len()],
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

    pub(crate) fn add_metadata_body_pages(&self, kind: MetadataBodyPageKind, pages: usize) {
        let pages = u64::try_from(pages).unwrap_or(u64::MAX);
        let counter = &self.metadata_body_pages[kind as usize];
        let mut current = counter.load(Ordering::Relaxed);
        loop {
            let next = current.saturating_add(pages);
            match counter.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }

    pub(crate) fn metadata_body_page_snapshots(
        &self,
    ) -> impl Iterator<Item = (&'static str, u64)> + '_ {
        MetadataBodyPageKind::ALL.into_iter().map(|kind| {
            (
                kind.name(),
                self.metadata_body_pages[kind as usize].load(Ordering::Relaxed),
            )
        })
    }

    pub(crate) fn add_background_verify(&self, kind: BackgroundVerifyKind, objects: usize) {
        let objects = u64::try_from(objects).unwrap_or(u64::MAX);
        let counter = &self.background_verify[kind as usize];
        let mut current = counter.load(Ordering::Relaxed);
        loop {
            let next = current.saturating_add(objects);
            match counter.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }

    pub(crate) fn background_verify_snapshots(
        &self,
    ) -> impl Iterator<Item = (&'static str, u64)> + '_ {
        BackgroundVerifyKind::ALL.into_iter().map(|kind| {
            (
                kind.name(),
                self.background_verify[kind as usize].load(Ordering::Relaxed),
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
        metrics.add_metadata_body_pages(MetadataBodyPageKind::Logical, 3);
        metrics.add_metadata_body_pages(MetadataBodyPageKind::Logical, 4);
        metrics.add_metadata_body_pages(MetadataBodyPageKind::Allocator, 2);
        let pages = metrics
            .metadata_body_page_snapshots()
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(pages["logical"], 7);
        assert_eq!(pages["allocator"], 2);
        metrics.add_background_verify(BackgroundVerifyKind::Checked, 9);
        metrics.add_background_verify(BackgroundVerifyKind::Damaged, 2);
        metrics.add_background_verify(BackgroundVerifyKind::Repaired, 2);
        let verify = metrics
            .background_verify_snapshots()
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(verify["checked"], 9);
        assert_eq!(verify["damaged"], 2);
        assert_eq!(verify["repaired"], 2);
    }
}
