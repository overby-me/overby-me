//! `src/udev/udev-def.h`

use bitflags::bitflags;
use sd_basic::env_util::{env_assignment_is_valid, env_name_is_valid, env_value_is_valid};
use sd_basic::string_table;

pub const UDEV_NAME_SIZE: usize = 512;
pub const UDEV_PATH_SIZE: usize = 1024;
pub const UDEV_LINE_SIZE: usize = 16384;

/// Who applies the rules, and with what consequences.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventMode {
    UdevWorker,
    UdevadmTest,
    UdevadmTestBuiltin,
    TestRuleRunner,
    TestSpawn,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UdevRuleEscapeType {
    #[default]
    Unset,
    /// `OPTIONS="string_escape=none"`
    None,
    /// `OPTIONS="string_escape=replace"`
    Replace,
}

string_table! {
    /// When names of users and groups in rules are looked up.
    pub enum ResolveNameTiming {
        Never = "never",
        Late = "late",
        Early = "early",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum UdevBuiltinCommand {
    Blkid,
    Btrfs,
    DissectImage,
    FactoryReset,
    Hwdb,
    InputId,
    Keyboard,
    Kmod,
    NetDriver,
    NetId,
    NetLink,
    PathId,
    Tpm2Id,
    Uaccess,
    UsbId,
}

impl UdevBuiltinCommand {
    pub const ALL: [Self; 15] = [
        Self::Blkid,
        Self::Btrfs,
        Self::DissectImage,
        Self::FactoryReset,
        Self::Hwdb,
        Self::InputId,
        Self::Keyboard,
        Self::Kmod,
        Self::NetDriver,
        Self::NetId,
        Self::NetLink,
        Self::PathId,
        Self::Tpm2Id,
        Self::Uaccess,
        Self::UsbId,
    ];

    pub fn reload_flag(self) -> UdevReloadFlags {
        UdevReloadFlags::from_bits_retain(1 << self as u32)
    }
}

bitflags! {
    /// The lowest bits stand for the builtins, see [`UdevBuiltinCommand::reload_flag`].
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct UdevReloadFlags: u32 {
        const BUILTINS = (1 << UdevBuiltinCommand::ALL.len()) - 1;
        const KILL_WORKERS = 1 << UdevBuiltinCommand::ALL.len();
        const RULES = 1 << (UdevBuiltinCommand::ALL.len() + 1);
    }
}

// Properties are close to environment variables, and validated in the same way.

pub fn udev_property_name_is_valid(name: &str) -> bool {
    env_name_is_valid(name)
}

pub fn udev_property_value_is_valid(value: &str) -> bool {
    env_value_is_valid(value)
}

pub fn udev_property_assignment_is_valid(assignment: &str) -> bool {
    env_assignment_is_valid(assignment)
}
