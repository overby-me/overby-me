//! LUKS2 volumes on new partitions.

use super::target::{DecryptedPartitionTarget, PartitionTarget, open_and_lock_volume};
use super::types::*;
use crate::arguments::arg;
use nix::unistd::ftruncate;
use sd_basic::fs_util::var_tmp_dir;
use sd_basic::hexdecoct::base64mem;
use sd_basic::log::LOG_ERR;
use sd_basic::memory_util::Erased;
use sd_basic::path_util::filename_is_valid;
use sd_basic::random_util::random_u64;
use sd_basic::tmpfile_util::{TmpfileCleanup, fopen_temporary_child_at};
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno, log_info, log_notice};
use sd_shared::cryptsetup_util::{
    CRYPT_ACTIVATE_ALLOW_DISCARDS, CRYPT_ACTIVATE_PRIVATE, CRYPT_ANY_SLOT, CryptDevice,
    Luks2NewKey, cryptsetup_add_token_json, cryptsetup_get_volume_key_id, dlopen_cryptsetup,
};
use sd_shared::log_error_synthetic;
use sd_tpm2::tpm2_util::*;

/// libcryptsetup has names of its own for integrity algorithms, "hmac(sha1)" for "hmac-sha1".
fn dmcrypt_integrity_alg_name(p: &Partition) -> Option<&'static str> {
    (p.integrity == IntegrityMode::Inline).then_some(match p.integrity_alg {
        IntegrityAlg::HmacSha1 => "hmac(sha1)",
        IntegrityAlg::HmacSha256 => "hmac(sha256)",
        IntegrityAlg::HmacSha512 => "hmac(sha512)",
    })
}

/// With integrity the key has a second part, which depends on the algorithm.
fn dmcrypt_proper_key_size(p: &Partition) -> usize {
    if p.integrity != IntegrityMode::Inline {
        return VOLUME_KEY_SIZE;
    }
    match p.integrity_alg {
        IntegrityAlg::HmacSha1 => 672 / 8,
        IntegrityAlg::HmacSha256 => 768 / 8,
        IntegrityAlg::HmacSha512 => 1024 / 8,
    }
}

impl Context {
    /// Encrypts the target of a partition. Online its dm-crypt device is opened, to be written to.
    /// Offline what is in it gets encrypted in place, for which the end of the target has to be free.
    #[expect(
        clippy::too_many_lines,
        reason = "one sequence of steps on the header, in upstream's order"
    )]
    pub fn partition_encrypt(
        &mut self,
        id: PartitionId,
        target: &mut PartitionTarget,
        offline: bool,
        temporary: bool,
    ) -> Result {
        dlopen_cryptsetup(LOG_ERR)?;

        let p = &self.partitions[id];
        let partno = p.partno;
        let volume_key_size = dmcrypt_proper_key_size(p);
        log_info!("Encrypting future partition {partno}...");

        let vl = p.volume_label()?;
        let node = target.path().to_owned();
        let uuid = p.luks_uuid.to_uuid_string();
        let luks_params = Luks2NewKey {
            uuid: &uuid,
            volume_key_size,
            sector_size: self.partition_fs_sector_size(p) as u32,
            label: &vl,
            data_device: offline.then_some(node.as_str()),
            integrity: dmcrypt_integrity_alg_name(p),
        };

        let vt;
        let mut header = None;
        let mut dm_name = String::new();
        if offline {
            // libcryptsetup does not support reencryption of devices with integrity profiles.
            if p.integrity == IntegrityMode::Inline {
                return Err(log_error_synthetic!(
                    Errno::EOPNOTSUPP,
                    "Integrity=inline cannot be enabled in offline mode."
                ));
            }
            vt = var_tmp_dir().map_err(|e| {
                log_error_errno!(e, "Failed to determine temporary files directory")
            })?;
            let (h, hp) = fopen_temporary_child_at(sd_basic::fd_util::AT_FDCWD, Some(&vt))
                .map_err(|e| log_error_errno!(e, "Failed to create temporary LUKS header file"))?;
            // Upstream leaves this file with the key slots behind.
            let cleanup = TmpfileCleanup::new(sd_basic::fd_util::AT_FDCWD, Some(hp.clone()));
            // cryptsetup requires it to have the size of at least one sector.
            ftruncate(&h, luks_params.sector_size.into())
                .map_err(|e| log_error_errno!(e, "Failed to grow temporary LUKS header file"))?;
            header = Some((hp, cleanup));
        } else {
            dm_name = match &p.volume_name {
                Some(name) if !temporary => name.clone(),
                None if !temporary && filename_is_valid(&vl) => vl.clone(),
                _ => format!("luks-repart-{:08x}", random_u64()),
            };
        }

        let header_node = header.as_ref().map_or(node.as_str(), |(hp, _)| hp);
        let cd = CryptDevice::init(header_node).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to allocate libcryptsetup context for {header_node}"
            )
        })?;
        if offline {
            // Works around https://gitlab.com/cryptsetup/cryptsetup/-/merge_requests/273, so that
            // offline encryption is possible in a container.
            cd.volume_key_keyring(false)
                .map_err(|e| log_error_errno!(e, "Failed to disable kernel keyring"))?;
            cd.metadata_locking(false)
                .map_err(|e| log_error_errno!(e, "Failed to disable metadata locking"))?;
            cd.set_data_offset(LUKS2_METADATA_SIZE / 512)
                .map_err(|e| log_error_errno!(e, "Failed to set data offset"))?;
        }
        cd.format_luks2_new_key(&luks_params)
            .map_err(|e| log_error_errno!(e, "Failed to LUKS2 format future partition"))?;

        // Before any key slots are added
        match p.encrypt_kdf {
            None => Ok(()),
            Some(EncryptKDF::Minimal) => cd.set_minimal_pbkdf(),
            Some(kdf) => {
                let kind = if kdf == EncryptKDF::Argon2id {
                    c"argon2id"
                } else {
                    c"pbkdf2"
                };
                cd.set_default_pbkdf_type(kind)
            }
        }
        .map_err(|e| log_error_errno!(e, "Failed to set KDF type"))?;

        let allow_discards = p.integrity != IntegrityMode::Inline
            && if arg().discard {
                p.discard != Some(false)
            } else {
                p.discard == Some(true)
            };
        if allow_discards {
            let flags = cd.persistent_activation_flags().map_err(|e| {
                log_error_errno!(e, "Failed to get persistent activation flags for {node}")
            })?;
            if flags & CRYPT_ACTIVATE_ALLOW_DISCARDS == 0 {
                cd.set_persistent_activation_flags(flags | CRYPT_ACTIVATE_ALLOW_DISCARDS)
                    .map_err(|e| {
                        log_error_errno!(e, "Failed to set persistent activation flags for {node}")
                    })?;
            }
        }

        let hash_option = match &p.encrypted_volume {
            Some(v) if v.fixate_volume_key => Some(fixate_volume_key_option(&cd, v)?),
            _ => None,
        };

        let mut passphrase = Erased::default();
        if matches!(p.encrypt, EncryptMode::KeyFile | EncryptMode::KeyFileTpm2) {
            // The global key wins over that of the partition.
            let key = arg().key.as_deref().unwrap_or(&p.key);
            cd.keyslot_add_by_own_volume_key(volume_key_size, key)
                .map_err(|e| log_error_errno!(e, "Failed to add LUKS2 key"))?;
            passphrase = Erased::from(key.to_vec());
        }
        if matches!(p.encrypt, EncryptMode::Tpm2 | EncryptMode::KeyFileTpm2) {
            passphrase = self.enroll_tpm2(id, &cd, volume_key_size)?;
        }

        if let Some((hp, _)) = &header {
            cd.reencrypt_init_encrypt(&passphrase, &luks_params, LUKS2_METADATA_SIZE / 512, true)
                .map_err(|e| log_error_errno!(e, "Failed to prepare for reencryption"))?;

            // This doesn't put the LUKS header at the front, we have to do that ourselves.
            drop(cd);
            let cd = CryptDevice::init(&node).map_err(|e| {
                log_error_errno!(e, "Failed to allocate libcryptsetup context for {node}")
            })?;
            cd.header_restore(hp).map_err(|e| {
                log_error_errno!(e, "Failed to place new LUKS header at head of {node}")
            })?;
            cd.reencrypt_init_encrypt(&passphrase, &luks_params, LUKS2_METADATA_SIZE / 512, false)
                .map_err(|e| log_error_errno!(e, "Failed to load reencryption context"))?;
            cd.reencrypt_run()
                .map_err(|e| log_error_errno!(e, "Failed to encrypt {node}"))?;
        } else {
            let discards = if allow_discards {
                CRYPT_ACTIVATE_ALLOW_DISCARDS
            } else {
                0
            };
            cd.activate_by_own_volume_key(
                &dm_name,
                volume_key_size,
                discards | CRYPT_ACTIVATE_PRIVATE,
            )
            .map_err(|e| log_error_errno!(e, "Failed to activate LUKS superblock"))?;
            // From here on it gets deactivated if something fails.
            let mut decrypted = DecryptedPartitionTarget {
                fd: None,
                volume: format!("/dev/mapper/{dm_name}"),
                dm_name,
                keep: false,
                device: cd,
            };

            if p.integrity == IntegrityMode::Inline {
                // Else there are integrity errors upon mkfs.
                decrypted
                    .device
                    .wipe_zero(&decrypted.volume, U64_MB as usize)
                    .map_err(|e| log_error_errno!(e, "Failed to wipe LUKS device"))?;
                log_info!(
                    "{} integrity protection for future partition {partno} initialized.",
                    p.integrity_alg
                );
            }
            decrypted.fd = Some(open_and_lock_volume(&decrypted.volume)?);
            target.decrypted = Some(decrypted);
        }

        if let Some(option) = hash_option
            && let Some(v) = &mut self.partitions[id].encrypted_volume
        {
            v.options = Some(match v.options.take().filter(|o| !o.is_empty()) {
                Some(options) => format!("{options},{option}"),
                None => option,
            });
        }

        log_info!("Successfully encrypted future partition {partno}.");
        Ok(())
    }

    /// Seals a new key to the TPM2, adds a key slot for it and the token that describes it. Returns the
    /// passphrase of the key slot.
    #[expect(
        clippy::too_many_lines,
        reason = "one sequence of steps for the policy, in upstream's order"
    )]
    fn enroll_tpm2(
        &self,
        id: PartitionId,
        cd: &CryptDevice,
        volume_key_size: usize,
    ) -> Result<Erased> {
        let p = &self.partitions[id];
        let a = arg();
        let mut pcr_values = if a.tpm2_hash_pcr_values.is_empty() {
            p.tpm2_hash_pcr_values.clone()
        } else {
            a.tpm2_hash_pcr_values.clone()
        };

        if pcr_values.is_empty()
            && self.tpm2_public_key_pcr_mask.get() == 0
            && a.tpm2_pcrlock.is_none()
        {
            log_notice!(
                "Notice: encrypting future partition {}, locking against TPM2 with an empty policy, i.e. without any state or access restrictions.\n\
                 Use --tpm2-public-key=, --tpm2-pcrlock=, or --tpm2-pcrs= to enable one or more restrictions.",
                p.partno
            );
        }

        let mut pubkey = Vec::new();
        if self.tpm2_public_key_pcr_mask.get() != 0 {
            match tpm2_load_pcr_public_key(a.tpm2_public_key.as_deref()) {
                Ok(key) => pubkey = key,
                Err(e) if a.tpm2_public_key.is_some() || e != Errno::ENOENT => {
                    return Err(log_error_errno!(e, "Failed to read TPM PCR public key"));
                }
                Err(e) => {
                    log_debug_errno!(e, "Failed to read TPM2 PCR public key, proceeding without");
                    self.tpm2_public_key_pcr_mask.set(0);
                }
            }
        }
        let public =
            if pubkey.is_empty() {
                None
            } else {
                Some(tpm2_tpm2b_public_from_pem(&pubkey).map_err(|e| {
                    log_error_errno!(e, "Could not convert public key to TPM2B_PUBLIC")
                })?)
            };
        let policyref = a
            .tpm2_public_key_policyref
            .as_deref()
            .filter(|_| public.is_some());

        let mut flags = TPM2Flags::empty();
        let mut pcrlock_policy = None;
        if let Some(path) = &a.tpm2_pcrlock {
            pcrlock_policy = Some(tpm2_pcrlock_policy_load(Some(path))?.unwrap_or_default());
            flags |= TPM2Flags::USE_PCRLOCK;
        }

        let mut context = None;
        let mut device_key_public = None;
        if let Some(path) = &a.tpm2_device_key {
            device_key_public = Some(tpm2_load_public_key_file(path)?);
            if !tpm2_pcr_values_has_all_values(&pcr_values) {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Must provide all PCR values when using TPM2 device key."
                ));
            }
        } else {
            let c = tpm2_context_new_or_warn(a.tpm2_device.as_deref())?;
            if !tpm2_pcr_values_has_all_values(&pcr_values) {
                tpm2_pcr_read_missing_values(&c, &mut pcr_values)
                    .map_err(|e| log_error_errno!(e, "Could not read pcr values"))?;
            }
            context = Some(c);
        }

        let (mut hash_pcr_bank, mut hash_pcr_mask) = (0, 0);
        if let Some(first) = pcr_values.first() {
            let hash_count = tpm2_pcr_values_hash_count(&pcr_values)
                .map_err(|e| log_error_errno!(e, "Could not get hash count"))?;
            if hash_count > 1 {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Multiple PCR banks selected."
                ));
            }
            hash_pcr_bank = first.hash;
            hash_pcr_mask = tpm2_pcr_values_to_mask(&pcr_values, hash_pcr_bank)
                .map_err(|e| log_error_errno!(e, "Could not get hash mask"))?;
        }

        // If both unlocking by a signed PCR policy and by pcrlock are selected, the key is split.
        let shards = [
            (
                public.as_ref(),
                policyref,
                pcrlock_policy.as_ref().filter(|_| public.is_none()),
            ),
            (None, None, pcrlock_policy.as_ref()),
        ];
        let n_shards = if public.is_some() && pcrlock_policy.is_some() {
            2
        } else {
            1
        };
        let mut policy_hash = Vec::new();
        for (i, (public, policyref, pcrlock)) in shards.into_iter().take(n_shards).enumerate() {
            let mut digest = vec![0; sd_basic::sha256::SHA256_DIGEST_SIZE];
            tpm2_calculate_sealing_policy(
                &pcr_values,
                public,
                policyref,
                false,
                pcrlock,
                &mut digest,
            )
            .map_err(|e| {
                log_error_errno!(e, "Could not calculate sealing policy digest for shard {i}")
            })?;
            policy_hash.push(digest);
        }

        // There is a device key or an open TPM, see above.
        let sealed = if let Some(c) = &context {
            tpm2_seal(c, a.tpm2_seal_key_handle, &policy_hash, None)
                .map(|s| (s.secret, s.blobs, s.srk))
        } else if let Some(device_key) = &device_key_public {
            if policy_hash.len() > 1 {
                return Err(log_error_synthetic!(
                    Errno::EOPNOTSUPP,
                    "Combined signed PCR policies and pcrlock policies cannot be calculated offline, currently."
                ));
            }
            tpm2_calculate_seal(
                a.tpm2_seal_key_handle,
                device_key,
                None,
                None,
                Some(&policy_hash[0]),
                None,
            )
            .map(|(secret, blob, srk)| (secret, vec![blob], srk))
        } else {
            Err(Errno::EINVAL)
        };
        let (secret, blobs, srk) =
            sealed.map_err(|e| log_error_errno!(e, "Failed to seal to TPM2"))?;
        let passphrase = Erased::from(base64mem(&secret).into_bytes());

        cd.set_minimal_pbkdf()
            .map_err(|e| log_error_errno!(e, "Failed to set minimal PBKDF"))?;
        let keyslot = cd
            .keyslot_add_by_own_volume_key(volume_key_size, &passphrase)
            .map_err(|e| log_error_errno!(e, "Failed to add new TPM2 key"))?;

        let v = tpm2_make_luks2_json(&Tpm2Luks2 {
            keyslot,
            hash_pcr_mask,
            pcr_bank: hash_pcr_bank,
            pubkey,
            pubkey_policy_ref: policyref.map(str::to_owned),
            pubkey_pcr_mask: self.tpm2_public_key_pcr_mask.get(),
            blobs,
            policy_hash,
            srk,
            pcrlock_nv: pcrlock_policy.map(|p| p.nv_handle).unwrap_or_default(),
            flags,
            ..Default::default()
        })
        .map_err(|e| log_error_errno!(e, "Failed to prepare TPM2 JSON token object"))?;
        cryptsetup_add_token_json(cd, &v)
            .map_err(|e| log_error_errno!(e, "Failed to add TPM2 JSON token to LUKS2 header"))?;
        Ok(passphrase)
    }
}

/// The option for crypttab that pins the volume key.
fn fixate_volume_key_option(cd: &CryptDevice, v: &PartitionEncryptedVolume) -> Result<String> {
    let size = cd
        .volume_key_size()
        .map_err(|e| log_error_errno!(e, "Failed to determine volume key size"))?;
    if size == 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Volume key has zero size and 'fixate-volume-key' is used"
        ));
    }
    let (_, key) = cd
        .volume_key_get(CRYPT_ANY_SLOT, &[])
        .map_err(|e| log_error_errno!(e, "Failed to get volume key"))?;
    let key_id = cryptsetup_get_volume_key_id(cd, v.name.as_deref(), &key)
        .map_err(|e| log_error_errno!(e, "Failed to get volume key hash"))?;
    Ok(format!("fixate-volume-key={key_id}"))
}
