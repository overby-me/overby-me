//! `src/vmspawn/vmspawn-settings.c`: what options can be set to.

use sd_machine_shared::machine_util::{DiskType, ImageFormat};

pub struct ExtraDrive {
    pub path: String,
    pub format: ImageFormat,
    /// That of the image if `None`.
    pub disk_type: Option<DiskType>,
}

sd_basic::string_table! {
    pub enum ConsoleMode {
        /// By way of our own forwarder.
        Interactive = "interactive",
        ReadOnly = "read-only",
        /// QEMU itself looks after the terminal.
        Native = "native",
        Gui = "gui",
        Headless = "headless",
    }
}

sd_basic::string_table! {
    pub enum ConsoleTransport {
        /// `hvc0`
        Virtio = "virtio",
        /// `ttyS0` or `ttyAMA0`
        Serial = "serial",
    }
}

sd_basic::string_table! {
    pub enum Firmware {
        /// OVMF
        Uefi = "uefi",
        /// What QEMU has built in, such as SeaBIOS.
        Bios = "bios",
        /// Only with `--linux=`.
        None = "none",
    }
}

sd_basic::string_table! {
    pub enum ConfidentialComputing { No = "no", SevSnp = "sev-snp", Tdx = "tdx" }
}
