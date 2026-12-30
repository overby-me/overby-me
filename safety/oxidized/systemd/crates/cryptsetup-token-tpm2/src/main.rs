//! The plugin of libcryptsetup for LUKS2 tokens of type `systemd-tpm2`: volumes that a TPM2 unlocks.
#![no_main]

use sd_cryptsetup::luks2_tpm2::Tpm2Plugin;

sd_cryptsetup::cryptsetup_token_plugin!(Tpm2Plugin);
