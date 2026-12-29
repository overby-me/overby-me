//! dm-verity hashes and their signatures.

use super::types::*;
use crate::arguments::arg;
use nix::unistd::fsync;
use sd_basic::format_util::format_bytes;
use sd_basic::hexdecoct::{base64mem, hexmem};
use sd_basic::id128::Id128;
use sd_basic::io_util::pwrite_full;
use sd_basic::log::LOG_ERR;
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field, log_info};
use sd_dissect::dissect_image::VeritySettings;
use sd_shared::crypto_util::{pkcs7_sign_detached, x509_fingerprint};
use sd_shared::cryptsetup_util::{CRYPT_ANY_SLOT, CryptDevice, dlopen_cryptsetup};
use sd_shared::log_error_synthetic;
use sd_varlink::json::{self, FormatFlags};

/// The UUIDs of the data and verity partitions are the first and second half of the root hash, see
/// <https://uapi-group.org/specifications/specs/discoverable_partitions_specification/>.
fn roothash_from_uuid_pair(data_uuid: Id128, hash_uuid: Id128) -> Option<Vec<u8>> {
    (!data_uuid.is_null() && !hash_uuid.is_null())
        .then(|| [data_uuid.bytes, hash_uuid.bytes].concat())
}

fn lookup_verity_settings_by_uuid_pair(
    data_uuid: Id128,
    hash_uuid: Id128,
) -> Option<&'static VeritySettings> {
    let roothash = roothash_from_uuid_pair(data_uuid, hash_uuid)?;
    arg()
        .verity_settings
        .iter()
        .find(|v| v.root_hash == roothash)
}

impl Context {
    /// Calculates the hashes of what is in `data_node`, and writes them to `node` or, without one, to
    /// the partition.
    #[expect(
        clippy::panic_in_result_fn,
        reason = "upstream asserts the same, this overwrites the partition"
    )]
    pub fn partition_format_verity_hash(
        &mut self,
        id: PartitionId,
        node: Option<&str>,
        data_node: &str,
    ) -> Result {
        let p = &self.partitions[id];
        assert!(p.verity == VerityMode::Hash, "a partition for hashes");
        if p.dropped || p.exists() {
            return Ok(());
        }
        // Either we are minimizing the partition or an existing hash partition gets copied.
        if p.copy_blocks_fd.is_some() {
            return Ok(());
        }
        let dp = p.sibling(VerityMode::Data)?;
        let hint = p
            .partition_hint(node.unwrap_or("n/a"))
            .unwrap_or_else(|_| "n/a".into());

        dlopen_cryptsetup(LOG_ERR)?;

        if p.partno != u64::MAX {
            log_info!(
                "Calculating Verity protection data for future partition {}...",
                p.partno
            );
        }

        let new_size = p.new_size;
        let t = match node {
            Some(_) => None,
            None => Some(self.partition_target_prepare(id, new_size, true)?),
        };
        let node = node.unwrap_or_else(|| t.as_ref().map_or("n/a", |t| t.path()));

        let p = &self.partitions[id];
        let cd = CryptDevice::init(node).map_err(|e| {
            log_error_errno!(e, "Failed to allocate libcryptsetup context for {node}")
        })?;
        if let Err(e) = cd.format_verity(
            &p.verity_uuid.to_uuid_string(),
            data_node,
            p.verity_data_block_size as u32,
            p.verity_hash_block_size as u32,
            &p.verity_salt,
        ) {
            // Of every I/O failure libcryptsetup only says EIO, but it doesn't clobber errno.
            if e == Errno::EIO && Errno::last() == Errno::ENOSPC {
                return Err(log_error_errno_field!(
                    Errno::ENOSPC,
                    "Verity hash data does not fit in partition {hint} with size {}",
                    format_bytes(new_size)
                ));
            }
            return Err(log_error_errno!(
                e,
                "Failed to setup verity hash data of partition {hint}"
            ));
        }

        if let Some(t) = &t {
            self.partition_target_sync(id, t)?;
        }

        let (_, rh) = cd.volume_key_get(CRYPT_ANY_SLOT, &[]).map_err(|e| {
            log_error_errno!(e, "Failed to get verity root hash of partition {hint}")
        })?;
        let (Some(first), Some(last)) = (rh.first_chunk::<16>(), rh.last_chunk::<16>()) else {
            return Err(Errno::EINVAL);
        };

        let data = &mut self.partitions[dp];
        if !data.new_uuid_is_set {
            data.new_uuid = Id128::from_bytes(*first);
            data.new_uuid_is_set = true;
        }
        let p = &mut self.partitions[id];
        if !p.new_uuid_is_set {
            p.new_uuid = Id128::from_bytes(*last);
            p.new_uuid_is_set = true;
        }
        p.roothash = rh.to_vec();
        Ok(())
    }

    fn sign_verity_roothash(&self, roothash: &[u8]) -> Result<Vec<u8>> {
        let Some(private_key) = &self.private_key else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Verity signature partition signing requested but no private key provided (--private-key=)."
            ));
        };
        let Some(certificate) = &self.certificate else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Verity signature partition signing requested but no PEM certificate provided (--certificate=)."
            ));
        };
        // The kernel wants the signature of the hash as text.
        pkcs7_sign_detached(
            certificate,
            private_key,
            hexmem(roothash).as_bytes(),
            LOG_ERR,
        )
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "upstream asserts the same, this overwrites the partition"
    )]
    pub fn partition_format_verity_sig(&mut self, id: PartitionId) -> Result {
        let p = &self.partitions[id];
        assert!(p.verity == VerityMode::Sig, "a partition for a signature");
        if p.dropped || p.exists() || p.copy_blocks_fd.is_some() {
            return Ok(());
        }
        let (hp, rp) = (p.sibling(VerityMode::Hash)?, p.sibling(VerityMode::Data)?);

        // It is only set by formatting the hash partition. If that was skipped because of
        // CopyBlocks= it follows from the UUIDs.
        if self.partitions[hp].roothash.is_empty() {
            let (data, hash) = (self.partitions[rp].new_uuid, self.partitions[hp].new_uuid);
            self.partitions[hp].roothash = roothash_from_uuid_pair(data, hash)
                .ok_or_else(|| log_error_errno!(Errno::EINVAL, "Unable to derive roothash"))?;
        }

        let p = &self.partitions[id];
        let hint = p
            .partition_hint(self.node())
            .unwrap_or_else(|_| "n/a".into());
        let settings = lookup_verity_settings_by_uuid_pair(
            self.partitions[rp].current_uuid,
            self.partitions[hp].current_uuid,
        );
        let (roothash, signature) = match settings {
            Some(v) => (&v.root_hash, v.root_hash_sig.clone()),
            None => {
                let roothash = &self.partitions[hp].roothash;
                (roothash, self.sign_verity_roothash(roothash)?)
            }
        };
        let Some(certificate) = &self.certificate else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Verity signature partition signing requested but no PEM certificate provided (--certificate=)."
            ));
        };
        let fp = x509_fingerprint(certificate)
            .map_err(|e| log_error_errno!(e, "Unable to calculate X509 certificate fingerprint"))?;

        let mut v = sd_basic::json::Map::new();
        v.insert("rootHash".into(), hexmem(roothash).into());
        v.insert("certificateFingerprint".into(), hexmem(fp).into());
        v.insert("signature".into(), base64mem(&signature).into());
        let mut text = json::format(&v.into(), FormatFlags::empty())
            .map_err(|e| log_error_errno!(e, "Failed to format verity signature JSON object"))?
            .into_bytes();

        if text.len() as u64 + 1 > p.new_size {
            return Err(log_error_synthetic!(
                Errno::E2BIG,
                "Verity signature too long for partition."
            ));
        }
        text.resize(p.new_size as usize, 0);

        let whole_fd = self.fdisk().get_devfd();
        pwrite_full(whole_fd, &text, p.offset).map_err(|e| {
            log_error_errno!(e, "Failed to write verity signature to partition {hint}")
        })?;
        fsync(whole_fd)
            .map_err(|e| log_error_errno!(e, "Failed to synchronize partition {hint}"))?;
        Ok(())
    }

    /// What a partition with data brings along, after it was written. The hashes must cover the
    /// contents as stored on disk, i.e. the ciphertext, hence the dm-crypt device goes away first.
    pub fn format_verity_siblings(
        &mut self,
        id: PartitionId,
        t: &mut super::target::PartitionTarget,
    ) -> Result {
        let sibling = |c: &Self, mode: VerityMode| {
            c.partitions[id].siblings[mode as usize]
                .filter(|&s| !c.partition_defer(&c.partitions[s]))
        };
        if let Some(hash) = sibling(self, VerityMode::Hash) {
            t.decrypted = None;
            self.partition_format_verity_hash(hash, None, t.path())?;
        }
        if let Some(sig) = sibling(self, VerityMode::Sig) {
            self.partition_format_verity_sig(sig)?;
        }
        Ok(())
    }
}
