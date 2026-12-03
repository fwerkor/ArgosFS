//! Stable checksum identifiers for immutable object content and shards.
//! In raw format 2 an unprefixed canonical 64-digit value is BLAKE3.
//! Alternate algorithms have disjoint tags; never guess by trying hashes.
use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ContentDigest {
    Blake3,
    #[cfg(feature = "sha256-checksums")]
    Sha256,
}

impl ContentDigest {
    pub(super) fn parse(encoded: &str) -> Result<Self> {
        #[cfg(feature = "sha256-checksums")]
        if let Some(hex) = encoded.strip_prefix("sha256:") {
            Self::validate_hex(hex)?;
            return Ok(Self::Sha256);
        }
        Self::validate_hex(encoded)?;
        Ok(Self::Blake3)
    }
    fn validate_hex(hex: &str) -> Result<()> {
        if hex.len() != 64
            || !hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(corrupt("unsupported or malformed content digest"));
        }
        Ok(())
    }
    pub(super) fn encode(self, bytes: &[u8]) -> String {
        match self {
            Self::Blake3 => crate::util::digest_hex(bytes),
            #[cfg(feature = "sha256-checksums")]
            Self::Sha256 => {
                use sha2::Digest;
                format!("sha256:{}", hex::encode(sha2::Sha256::digest(bytes)))
            }
        }
    }
    pub(super) fn matches(bytes: &[u8], encoded: &str) -> bool {
        // Exact comparison with the canonical output also checks length,
        // lowercase hex and the algorithm tag, without a second hex scan.
        #[cfg(feature = "sha256-checksums")]
        if encoded.starts_with("sha256:") {
            return Self::Sha256.encode(bytes) == encoded;
        }
        Self::Blake3.encode(bytes) == encoded
    }
    pub(super) fn preferred(tree: &TypedMetadata) -> Result<Self> {
        let _ = tree;
        #[cfg(feature = "sha256-checksums")]
        if tree.features()?.compat & super::super::MetadataFeatures::PREFER_SHA256 != 0 {
            return Ok(Self::Sha256);
        }
        Ok(Self::Blake3)
    }
    pub(super) fn validate_encoding(tree: &TypedMetadata, encoding: &FileBlock) -> Result<()> {
        let _ = tree;
        for digest in
            std::iter::once(&encoding.raw_sha256).chain(encoding.shards.iter().map(|s| &s.sha256))
        {
            let _algorithm = Self::parse(digest)?;
            #[cfg(feature = "sha256-checksums")]
            if _algorithm == Self::Sha256
                && tree.features()?.incompat & super::super::MetadataFeatures::SHA256_OBJECTS == 0
            {
                return Err(invalid("SHA-256 object feature is not enabled"));
            }
        }
        Ok(())
    }
}
