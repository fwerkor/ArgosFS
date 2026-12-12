//! Ordered compound keys and certified metadata feature bitmasks.
use crate::error::{ArgosError, Result};

pub(super) const PAGE_SIZE: usize = 4096;
pub(super) const MAX_LEVEL: u8 = 32;
pub(super) const MAX_VALUE: usize = 1024 * 1024 * 1024;
pub(super) type Hash = [u8; 32];

pub(super) fn corrupt(message: impl Into<String>) -> ArgosError {
    ArgosError::CorruptedMetadata(message.into())
}

/// Ordered key encoding trait used by the block-tree node wire format and caches.
pub trait TreeKey: sealed::Sealed + Clone + Ord + std::fmt::Debug + Send + Sync {
    fn encoded_len(&self) -> usize;
    fn domain_id(&self) -> Option<u16> {
        None
    }
    fn encode_key(&self, out: &mut Vec<u8>);
    fn decode_key(input: &mut &[u8]) -> Result<Self>;
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::TypedKey {}
}

/// A lexicographic, length-delimited key. The first two bytes are the
/// big-endian namespace ID. Binary names (including non-UTF8) are lossless.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct TypedKey(Vec<u8>);

impl TypedKey {
    pub const MAX_LEN: usize = 1024;

    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self> {
        if !(2..=Self::MAX_LEN).contains(&bytes.len()) {
            return Err(ArgosError::Invalid("compound metadata key length".into()));
        }
        Ok(Self(bytes.into_boxed_slice().into_vec()))
    }

    pub fn new(domain: u16, suffix: &[u8]) -> Result<Self> {
        if suffix.len() > Self::MAX_LEN - 2 {
            return Err(ArgosError::Invalid("compound metadata key length".into()));
        }
        let mut bytes = domain.to_be_bytes().to_vec();
        bytes.extend_from_slice(suffix);
        Self::from_bytes(bytes)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn domain(&self) -> u16 {
        u16::from_be_bytes(self.0[..2].try_into().unwrap())
    }

    /// Exclusive upper bound of a prefix, or None for the maximal prefix.
    pub fn prefix_end(&self) -> Option<Self> {
        let mut bytes = self.0.clone();
        for pos in (0..bytes.len()).rev() {
            if bytes[pos] != u8::MAX {
                bytes[pos] += 1;
                bytes.truncate((pos + 1).max(2));
                if pos == 0 {
                    bytes[1] = 0;
                }
                return Some(Self(bytes));
            }
        }
        None
    }
}

impl TreeKey for TypedKey {
    fn domain_id(&self) -> Option<u16> {
        Some(self.domain())
    }
    fn encoded_len(&self) -> usize {
        2 + self.0.len()
    }
    fn encode_key(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&(self.0.len() as u16).to_le_bytes());
        out.extend_from_slice(&self.0);
    }
    fn decode_key(input: &mut &[u8]) -> Result<Self> {
        let (head, rest) = input
            .split_at_checked(2)
            .ok_or_else(|| corrupt("truncated metadata key length"))?;
        let len = u16::from_le_bytes(head.try_into().unwrap()) as usize;
        if !(2..=Self::MAX_LEN).contains(&len) {
            return Err(corrupt("invalid compound metadata key length"));
        }
        let (key_bytes, tail) = rest
            .split_at_checked(len)
            .ok_or_else(|| corrupt("truncated metadata key"))?;
        *input = tail;
        Ok(Self(key_bytes.to_vec()))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MetadataFeatures {
    pub compat: u64,
    pub ro_compat: u64,
    pub incompat: u64,
}

impl Default for MetadataFeatures {
    fn default() -> Self {
        Self {
            compat: 0,
            ro_compat: 0,
            incompat: Self::REQUIRED,
        }
    }
}

impl MetadataFeatures {
    // Keep the established authenticated feature bitmap unchanged.
    const REQUIRED: u64 = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 63);
    /// Once set, SHA-256-tagged pages and objects may exist. Never clear these
    /// incompatibility bits merely because new writes return to BLAKE3.
    pub const SHA256_PAGES: u64 = 1 << 3;
    pub const SHA256_OBJECTS: u64 = 1 << 4;
    pub const SHA256_CAPABILITY: u64 = Self::SHA256_PAGES | Self::SHA256_OBJECTS;
    /// Preference affects new writes only. Existing digest identities persist.
    pub const PREFER_SHA256: u64 = 1 << 0;
    const SUPPORTED_INCOMPAT: u64 = Self::REQUIRED
        | if cfg!(feature = "sha256-checksums") {
            Self::SHA256_CAPABILITY
        } else {
            0
        };

    pub fn validate(self, writable: bool) -> Result<()> {
        if self.incompat & Self::REQUIRED != Self::REQUIRED
            || self.incompat & !Self::SUPPORTED_INCOMPAT != 0
        {
            return Err(ArgosError::IncompatibleFormat(format!(
                "unsupported certified incompatible features: {:#x}",
                self.incompat
            )));
        }
        if self.compat & Self::PREFER_SHA256 != 0
            && self.incompat & Self::SHA256_CAPABILITY != Self::SHA256_CAPABILITY
        {
            return Err(corrupt("digest preference lacks required capabilities"));
        }
        if writable && self.ro_compat != 0 {
            return Err(ArgosError::ReadonlyRequired(format!(
                "unsupported certified read-only features: {:#x}",
                self.ro_compat
            )));
        }
        Ok(())
    }
}
