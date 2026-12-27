//! The plugin of libcryptsetup for LUKS2 tokens of type `systemd-pkcs11`: volumes that a PKCS#11 token unlocks.
#![no_main]

use sd_cryptsetup::luks2_pkcs11::Pkcs11Plugin;

sd_cryptsetup::cryptsetup_token_plugin!(Pkcs11Plugin);
