//! The plugin of libcryptsetup for LUKS2 tokens of type `systemd-fido2`: volumes that a FIDO2 token unlocks.
#![no_main]

use sd_cryptsetup::luks2_fido2::Fido2Plugin;

sd_cryptsetup::cryptsetup_token_plugin!(Fido2Plugin);
