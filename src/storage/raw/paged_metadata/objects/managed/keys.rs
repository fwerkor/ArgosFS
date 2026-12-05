//! Persistent key epochs. Only KDF parameters and an authenticated key check
//! are stored on disk. Old epochs remain available for historical roots;
//! removing an epoch requires a complete ownership scan and all-member root barrier.
use super::*;
use crate::{data::crypto, types::EncryptionConfig};

const MAX_EPOCHS: usize = 32;

/// Result of converting a plaintext pool, or of resuming an interrupted one.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ConversionReport {
    pub epoch: u64,
    pub scanned: u64,
    pub rekeyed: u64,
    pub damaged: u64,
    pub failures: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(in crate::storage::raw::paged_metadata::objects) struct KeyRegistry {
    pub active: u64,
    pub slots: BTreeMap<u64, EncryptionConfig>,
    /// Transaction that registered the first epoch. Every placement older
    /// than this may legitimately still be plaintext while a conversion is
    /// in flight; nothing newer ever can be.
    #[serde(default)]
    pub registered_txid: Option<u64>,
}
pub(in crate::storage::raw::paged_metadata::objects) fn registry_key() -> TypedKey {
    key(LIFECYCLE, b"managed-keys/v1")
}
impl KeyRegistry {
    pub(in crate::storage::raw::paged_metadata::objects) fn validate(&self) -> Result<()> {
        if self.active == 0
            || self.slots.len() > MAX_EPOCHS
            || !self.slots.contains_key(&self.active)
            || self.slots.keys().any(|id| *id == 0 || *id > self.active)
            || self.slots.values().any(|c| {
                !c.enabled
                    || c.kdf != "argon2id"
                    || c.salt_hex.len() != 32
                    || c.key_check_nonce_hex.len() != 48
                    || c.key_check_ciphertext_hex.len() != 66
                    || [
                        &c.salt_hex,
                        &c.key_check_nonce_hex,
                        &c.key_check_ciphertext_hex,
                    ]
                    .iter()
                    .any(|s| hex::decode(s).is_err())
            })
        {
            return Err(corrupt("invalid managed key registry"));
        }
        Ok(())
    }
}
fn key_aad(pool: [u8; 16], epoch: u64) -> Vec<u8> {
    let mut aad = b"ArgosFS/V3/KeyEpoch/v1".to_vec();
    aad.extend(pool);
    aad.extend(epoch.to_be_bytes());
    aad
}
pub(super) struct ObjectCipher<'a> {
    pub pool: [u8; 16],
    pub id: u64,
    pub epoch: u64,
    pub key: &'a [u8; 32],
}
impl ObjectCipher<'_> {
    pub(super) fn aad(
        &self,
        raw_size: usize,
        codec: crate::types::Compression,
        digest: &str,
    ) -> Vec<u8> {
        let mut aad = b"ArgosFS/V3/Object/v1".to_vec();
        aad.extend(self.pool);
        aad.extend(self.id.to_be_bytes());
        aad.extend(self.epoch.to_be_bytes());
        aad.extend((raw_size as u64).to_be_bytes());
        aad.extend(codec.as_str().as_bytes());
        aad.push(0);
        aad.extend(digest.as_bytes());
        aad
    }
}
pub(in crate::storage::raw::paged_metadata::objects) fn encoding_epoch(
    encoding: &FileBlock,
) -> Result<Option<u64>> {
    if !encoding.encrypted {
        return Ok(None);
    }
    let epoch = encoding
        .stripe_id
        .strip_prefix("managed-rs-enc-v1:")
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .ok_or_else(|| corrupt("invalid encrypted object epoch"))?;
    if encoding.stripe_id != format!("managed-rs-enc-v1:{epoch}")
        || encoding.nonce_hex.len() != 48
        || hex::decode(&encoding.nonce_hex).is_err()
    {
        return Err(corrupt("invalid encrypted object nonce or epoch"));
    }
    Ok(Some(epoch))
}

impl ManagedObjectGraph {
    fn key_registry(&self) -> Result<Option<KeyRegistry>> {
        let registry: Option<KeyRegistry> = read(&self.graph.tree, registry_key())?;
        if let Some(r) = &registry {
            r.validate()?;
        }
        Ok(registry)
    }
    /// Start encrypting a pool that already holds plaintext objects.
    ///
    /// Registering a key epoch is what flips the graph to encrypted mode, so
    /// objects written before that would become unreadable and every new
    /// write would be refused as "plaintext object in encrypted graph". The
    /// conversion therefore registers the epoch and returns the layout the
    /// object set must be rewritten into; the caller runs the ordinary
    /// resumable rekey sweep, which re-encodes each object under the new
    /// active epoch and is safe to interrupt and resume.
    ///
    /// This is a content conversion, not a secure erase: plaintext remains on
    /// media until the old root and every retired placement have aged out.
    pub fn enable_encryption(&mut self, passphrase: &str) -> Result<u64> {
        if self
            .scrub_progress()?
            .is_some_and(|p| !p.complete || p.rekey_epoch.is_some())
        {
            return Err(ArgosError::Conflict(
                "finish the active sweep before converting the pool".into(),
            ));
        }
        if self.active_key_epoch()?.is_some() {
            return Err(invalid(
                "encryption is already enabled; add a key epoch to rotate",
            ));
        }
        self.register_epoch(passphrase, true)
    }

    /// Convert a nonempty plaintext pool in place: register the epoch, then
    /// drive the resumable sweep to completion. `layout` selects the encoding
    /// used for every rewritten object and must span configured members that
    /// are currently available. Interrupting the sweep leaves a durable
    /// cursor, so a later call resumes instead of restarting.
    pub fn convert_plaintext(
        &mut self,
        passphrase: &str,
        layout: ObjectLayout,
    ) -> Result<ConversionReport> {
        let epoch = self.enable_encryption(passphrase)?;
        self.convert_with_layout(epoch, layout)
    }

    /// Resume an incomplete conversion, or finish one whose registry entry
    /// is already present but whose rekey sweep never completed.
    pub fn convert_with_layout(
        &mut self,
        epoch: u64,
        layout: ObjectLayout,
    ) -> Result<ConversionReport> {
        if self.active_key_epoch()? != Some(epoch) {
            return Err(ArgosError::Conflict(
                "conversion epoch is not active".into(),
            ));
        }
        self.require_rekey_keys(epoch)?;
        // Resume an interrupted conversion instead of refusing it: the durable
        // cursor is exactly what makes the operation restartable.
        let active = self
            .scrub_progress()?
            .filter(|p| !p.complete && p.rekey_epoch == Some(epoch));
        let mut progress = match active {
            Some(progress) => progress,
            None => {
                if self.scrub_progress()?.is_some_and(|p| !p.complete) {
                    return Err(ArgosError::Conflict(
                        "finish the active sweep before converting the pool".into(),
                    ));
                }
                self.start_rekey_mode(layout, true)?
            }
        };
        // Bounded pages, resumable at any object boundary. Each step commits
        // its rewritten objects before advancing the persisted cursor.
        while !progress.complete {
            let (next, _page) = self.scrub_step(48)?;
            progress = next;
            if progress.failed != 0 {
                return Err(ArgosError::Message(format!(
                    "conversion stopped after {} failures",
                    progress.failed
                )));
            }
        }
        Ok(ConversionReport {
            epoch,
            scanned: progress.scanned,
            rekeyed: progress.rekeyed,
            damaged: progress.damaged,
            failures: progress.failed,
        })
    }

    pub fn active_key_epoch(&self) -> Result<Option<u64>> {
        Ok(self.key_registry()?.map(|r| r.active))
    }
    pub fn registered_key_epochs(&self) -> Result<Vec<u64>> {
        Ok(self
            .key_registry()?
            .map_or_else(Vec::new, |r| r.slots.into_keys().collect()))
    }
    pub fn locked_key_epochs(&self) -> Result<Vec<u64>> {
        Ok(self
            .registered_key_epochs()?
            .into_iter()
            .filter(|id| !self.keys.contains_key(id))
            .collect())
    }
    pub fn unlock_epoch(&mut self, epoch: u64, passphrase: &str) -> Result<()> {
        let registry = self
            .key_registry()?
            .ok_or_else(|| ArgosError::NotFound("managed key registry".into()))?;
        let config = registry
            .slots
            .get(&epoch)
            .ok_or_else(|| ArgosError::NotFound("key epoch".into()))?;
        let derived = crypto::derive_key_for_config(
            config,
            passphrase,
            &key_aad(self.graph.tree.pool, epoch),
        )?;
        self.keys.insert(epoch, zeroize::Zeroizing::new(derived));
        Ok(())
    }
    /// Enable encryption for a currently empty graph, or rotate the active
    /// write epoch. Old keys are never discarded or silently overwritten.
    /// This is not a secure erase of any historical plaintext on media.
    pub fn add_key_epoch(&mut self, passphrase: &str) -> Result<u64> {
        self.register_epoch(passphrase, false)
    }
    /// Register the first epoch for a graph that may already hold plaintext
    /// objects. Only the conversion path may bypass the empty-graph rule,
    /// because it immediately rewrites every existing object.
    fn register_epoch(&mut self, passphrase: &str, converting: bool) -> Result<u64> {
        if self
            .scrub_progress()?
            .is_some_and(|p| !p.complete && p.rekey_epoch.is_some())
        {
            return Err(ArgosError::Conflict(
                "active rekey sweep must finish before rotating keys".into(),
            ));
        }
        if passphrase.is_empty() {
            return Err(invalid("empty encryption passphrase"));
        }
        let mut registry = match self.key_registry()? {
            Some(r) => {
                if !self.keys.contains_key(&r.active) {
                    return Err(ArgosError::PermissionDenied(
                        "unlock active key epoch first".into(),
                    ));
                }
                r
            }
            None => {
                if !converting
                    && (!self.objects_page(None, 1)?.0.is_empty()
                        || !self.graph.retired_placements(None, 1)?.0.is_empty())
                {
                    return Err(invalid("enable encryption only on an empty managed graph"));
                }
                KeyRegistry {
                    active: 0,
                    slots: BTreeMap::new(),
                    registered_txid: None,
                }
            }
        };
        if registry.slots.len() >= MAX_EPOCHS {
            return Err(invalid("key epoch registry full"));
        }
        let epoch = registry
            .active
            .checked_add(1)
            .ok_or_else(|| invalid("key epoch exhausted"))?;
        let aad = key_aad(self.graph.tree.pool, epoch);
        let config = crypto::new_encryption_config(passphrase, &aad)?;
        let derived = crypto::derive_key_for_config(&config, passphrase, &aad)?;
        registry.active = epoch;
        registry.slots.insert(epoch, config);
        if registry.registered_txid.is_none() {
            // The transaction that publishes this write is the boundary: any
            // placement older than it may still be plaintext.
            registry.registered_txid = Some(self.graph.tree.txid().saturating_add(1));
        }
        registry.validate()?;
        // Publishing the key registry makes the plaintext tier unreachable.
        // Purge before the commit so a failed purge cannot leave decoded
        // plaintext behind with encryption published.
        if let Some(cache) = self.block_cache.take() {
            cache.clear()?;
        }
        let mut tx = edit::Edit::new(&self.graph.tree)?;
        tx.put(registry_key(), &registry)?;
        let changes = tx.finish()?;
        self.graph.tree.commit(&changes)?;
        self.keys.insert(epoch, zeroize::Zeroizing::new(derived));
        Ok(epoch)
    }
    /// Retire a registered non-active epoch only after a complete check
    /// of all live and retired placements and a certified all-member
    /// recovery-root rotation. This removes a registry entry, not old
    /// ciphertext or passphrase-derived secrets from physical media.
    pub fn retire_key_epoch(&mut self, epoch: u64) -> Result<()> {
        let mut registry = self
            .key_registry()?
            .ok_or_else(|| invalid("missing key registry"))?;
        if epoch == registry.active || !registry.slots.contains_key(&epoch) {
            return Err(invalid("cannot retire active or unknown key epoch"));
        }
        if !self.keys.contains_key(&registry.active) {
            return Err(ArgosError::PermissionDenied(
                "unlock active key epoch first".into(),
            ));
        }
        if self
            .scrub_progress()?
            .is_some_and(|p| !p.complete && p.rekey_epoch.is_some())
        {
            return Err(ArgosError::Conflict(
                "finish rekey before retiring epoch".into(),
            ));
        }
        if !self.can_collect_placements() {
            return Err(ArgosError::Conflict(
                "key retirement requires all current metadata members".into(),
            ));
        }
        self.graph
            .tree
            .confirm_all(self.graph.tree.configured_members)?;
        let checked = self.txid();
        let mut after = None;
        loop {
            let (objects, more) = self.objects_page(after, 64)?;
            for object in objects {
                if encoding_epoch(&object.placement.encoding)? == Some(epoch) {
                    return Err(ArgosError::Conflict(
                        "key epoch still has live or historical object references".into(),
                    ));
                }
                after = Some(object.id);
            }
            if !more {
                break;
            }
        }
        let mut after = None;
        loop {
            let (placements, more) = self.graph.retired_placements(after, 64)?;
            for (id, record) in placements {
                if encoding_epoch(&record.placement.encoding)? == Some(epoch) {
                    return Err(ArgosError::Conflict(
                        "key epoch still has retired placement references".into(),
                    ));
                }
                after = Some(id);
            }
            if !more {
                break;
            }
        }
        self.rotate()?;
        self.graph
            .tree
            .confirm_all(self.graph.tree.configured_members)?;
        if self
            .graph
            .tree
            .members
            .iter()
            .flat_map(|m| m.roots.iter().flatten())
            .any(|root| root.txid < checked)
        {
            return Err(ArgosError::Conflict(
                "older recovery root still retained".into(),
            ));
        }
        registry.slots.remove(&epoch);
        registry.validate()?;
        let mut tx = edit::Edit::new(&self.graph.tree)?;
        tx.put(registry_key(), &registry)?;
        let changes = tx.finish()?;
        self.graph.tree.commit(&changes)?;
        self.keys.remove(&epoch);
        Ok(())
    }

    pub(super) fn cipher(&self, id: u64, epoch: u64) -> Result<ObjectCipher<'_>> {
        let key = self
            .keys
            .get(&epoch)
            .ok_or_else(|| ArgosError::PermissionDenied(format!("key epoch {epoch} is locked")))?;
        Ok(ObjectCipher {
            pool: self.graph.tree.pool,
            id,
            epoch,
            key,
        })
    }
    pub(super) fn write_cipher(&self, id: u64) -> Result<Option<ObjectCipher<'_>>> {
        self.active_key_epoch()?
            .map(|epoch| self.cipher(id, epoch))
            .transpose()
    }
    pub(super) fn require_rekey_keys(&self, epoch: u64) -> Result<()> {
        let registry = self
            .key_registry()?
            .ok_or_else(|| invalid("missing rekey registry"))?;
        if registry.active != epoch {
            return Err(ArgosError::Conflict("active rekey epoch changed".into()));
        }
        if registry.slots.keys().any(|id| !self.keys.contains_key(id)) {
            return Err(ArgosError::PermissionDenied(
                "unlock all key epochs before rekey sweep".into(),
            ));
        }
        Ok(())
    }
    pub(super) fn require_unencrypted_api(&self) -> Result<()> {
        if self.active_key_epoch()?.is_some() {
            return Err(invalid(
                "encrypted graph requires native managed object codec",
            ));
        }
        Ok(())
    }
}
