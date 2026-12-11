//! Reproducible pool geometry, independent of compression and fault profiles.
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

const MIB: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum GeometryMode {
    /// Three to six members, 512 MiB to 2 GiB each.
    Compact,
    /// Seven to twelve members, 1 GiB to 4 GiB each.
    Wide,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Geometry {
    pub k: usize,
    pub m: usize,
    pub image_sizes: Vec<u64>,
}

impl Geometry {
    pub fn uniform(k: usize, m: usize, size: u64) -> Self {
        Self {
            k,
            m,
            image_sizes: vec![size; k + m],
        }
    }

    pub fn generate(seed: u64, mode: GeometryMode) -> Self {
        // Independent SplitMix64 stream: changing workload generation must
        // not alter a seed's starting geometry.
        let mut state = seed ^ 0xE17A_8D4C_71B9_620F;
        let mut next = || {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };
        let (layouts, sizes): (&[(usize, usize)], &[u64]) = match mode {
            GeometryMode::Compact => (
                &[(2, 1), (3, 1), (3, 2), (4, 2)],
                &[512, 768, 1024, 1536, 2048],
            ),
            GeometryMode::Wide => (
                &[(5, 2), (6, 2), (7, 3), (8, 3), (9, 3)],
                &[1024, 1536, 2048, 3072, 4096],
            ),
        };
        let (k, m) = layouts[(next() % layouts.len() as u64) as usize];
        let first = (next() % sizes.len() as u64) as usize;
        // Force at least two different capacities, even on the smallest pool.
        let second = (first + 1 + (next() % (sizes.len() - 1) as u64) as usize) % sizes.len();
        let mut image_sizes = vec![sizes[first] * MIB, sizes[second] * MIB];
        image_sizes.extend((2..k + m).map(|_| sizes[(next() % sizes.len() as u64) as usize] * MIB));
        Self { k, m, image_sizes }
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.k > 0 && self.k.checked_add(self.m) == Some(self.image_sizes.len()),
            "geometry must have k+m members and k > 0"
        );
        ensure!(
            self.image_sizes.iter().all(|&size| size > 0),
            "member capacity must be positive"
        );
        Ok(())
    }
}

/// A larger replacement/growth device must fit the old certified member.
/// Keep the increase bounded so repeated topology rounds stay practical.
pub fn larger_member(size: u64, seed: u64) -> u64 {
    size + (1 + seed % 4) * 64 * MIB
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn seed_geometry_is_heterogeneous_reproducible_and_bounded() {
        for (mode, min, max, min_members, max_members) in [
            (GeometryMode::Compact, 512, 2048, 3, 6),
            (GeometryMode::Wide, 1024, 4096, 7, 12),
        ] {
            let mut widths = BTreeSet::new();
            for seed in 0..256 {
                let g = Geometry::generate(seed, mode);
                g.validate().unwrap();
                assert_eq!(g, Geometry::generate(seed, mode));
                assert!((min_members..=max_members).contains(&g.image_sizes.len()));
                assert!(g
                    .image_sizes
                    .iter()
                    .all(|s| (min * MIB..=max * MIB).contains(s)));
                assert_ne!(g.image_sizes[0], g.image_sizes[1]);
                assert_eq!(
                    serde_json::from_slice::<Geometry>(&serde_json::to_vec(&g).unwrap()).unwrap(),
                    g
                );
                widths.insert(g.image_sizes.len());
            }
            assert!(widths.len() >= 4);
        }
    }
}
