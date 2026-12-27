//! `src/shared/machine-util.c`: disks and volumes of virtual machines on the command line.

use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::parse_util::{parse_boolean, parse_size};
use sd_basic::string_util::{StringSafeFlags, split_pair, string_is_safe};
use sd_basic::{Errno, Result};
use sd_shared::parse_argument::parse_path_argument;

use crate::storage_util::{
    CreateMode, VolumeType, storage_provider_name_is_valid, storage_template_name_is_valid,
    storage_volume_name_is_valid,
};

sd_basic::string_table! {
    pub enum ImageFormat { Raw = "raw", Qcow2 = "qcow2" }
}

sd_basic::string_table! {
    pub enum DiskType {
        VirtioBlk = "virtio-blk",
        VirtioScsi = "virtio-scsi",
        Nvme = "nvme",
        VirtioScsiCdrom = "scsi-cd",
    }
}

impl DiskType {
    /// For `BlockDriver` in io.systemd.VirtualMachineInstance.
    pub fn block_driver(self) -> &'static str {
        match self {
            Self::VirtioBlk => "virtio_blk",
            Self::VirtioScsi => "scsi_hd",
            Self::Nvme => "nvme",
            Self::VirtioScsiCdrom => "scsi_cd",
        }
    }

    /// For the option -device of QEMU.
    pub fn qemu_device_driver(self) -> &'static str {
        match self {
            Self::VirtioBlk => "virtio-blk-pci",
            Self::VirtioScsi => "scsi-hd",
            Self::Nvme => "nvme",
            Self::VirtioScsiCdrom => "scsi-cd",
        }
    }
}

sd_basic::string_table! {
    pub enum ReadOnlyMode { No = "no", Yes = "yes", Auto = "auto" }
}

impl ReadOnlyMode {
    pub fn to_tristate(self) -> Option<bool> {
        match self {
            Self::No => Some(false),
            Self::Yes => Some(true),
            Self::Auto => None,
        }
    }
}

/// `[FORMAT:][DISKTYPE:]PATH`, in any order. `None` for what is not given, and for the path if it is empty.
pub fn parse_disk_spec(
    arg: &str,
) -> Result<(Option<ImageFormat>, Option<DiskType>, Option<String>)> {
    let (mut format, mut disk_type) = (None, None);
    let mut rest = arg;
    while let Some((word, next)) = rest.split_once(':') {
        if let Some(f) = ImageFormat::from_string(word) {
            format = Some(f);
        } else if let Some(t) = DiskType::from_string(word) {
            disk_type = Some(t);
        } else {
            break;
        }
        rest = next;
    }
    Ok((format, disk_type, parse_path_argument(rest, false)?))
}

/// `PROVIDER:VOLUME[:CONFIG][:K=V,K=V,...]`. What `config` means is up to the kind of machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindVolume {
    pub provider: String,
    pub volume: String,
    pub config: Option<String>,

    pub template: Option<String>,
    pub create_mode: Option<CreateMode>,
    pub read_only: Option<ReadOnlyMode>,
    /// `u64::MAX` if not given.
    pub create_size_bytes: u64,
    pub request_as: Option<VolumeType>,
}

/// `EINVAL` if there is something already.
fn set_once<T>(target: &mut Option<T>, value: Option<T>) -> Result {
    if target.is_some() || value.is_none() {
        return Err(Errno::EINVAL);
    }
    *target = value;
    Ok(())
}

fn bind_volume_apply_extra(v: &mut BindVolume, key: &str, value: &str) -> Result {
    match key {
        "template" => {
            let valid = Some(value).filter(|t| storage_template_name_is_valid(t));
            set_once(&mut v.template, valid.map(String::from))
        }
        "create" => set_once(&mut v.create_mode, CreateMode::from_string(value)),
        "read-only" | "ro" => {
            let mode = match ReadOnlyMode::from_string(value) {
                Some(mode) => mode,
                None if v.read_only.is_some() => return Err(Errno::EINVAL),
                None if parse_boolean(value)? => ReadOnlyMode::Yes,
                None => ReadOnlyMode::No,
            };
            set_once(&mut v.read_only, Some(mode))
        }
        "size" | "create-size" => {
            if v.create_size_bytes != u64::MAX {
                return Err(Errno::EINVAL);
            }
            match parse_size(value, 1024)? {
                0 => return Err(Errno::EINVAL),
                size => v.create_size_bytes = size,
            }
            Ok(())
        }
        "request-as" => set_once(&mut v.request_as, VolumeType::from_string(value)),
        _ => Err(Errno::EINVAL),
    }
}

pub fn bind_volume_parse(arg: &str) -> Result<BindVolume> {
    let mut p = Some(arg);
    let mut next = || extract_first_word(&mut p, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS);

    let provider = next()?
        .filter(|s| !s.is_empty() && storage_provider_name_is_valid(s))
        .ok_or(Errno::EINVAL)?;
    let volume = next()?
        .filter(|s| !s.is_empty() && storage_volume_name_is_valid(s))
        .ok_or(Errno::EINVAL)?;
    let config = next()?.filter(|s| !s.is_empty());
    if config
        .as_deref()
        .is_some_and(|c| !string_is_safe(c, StringSafeFlags::empty()))
    {
        return Err(Errno::EINVAL);
    }

    let mut v = BindVolume {
        provider,
        volume,
        config,
        template: None,
        create_mode: None,
        read_only: None,
        create_size_bytes: u64::MAX,
        request_as: None,
    };
    while let Some(kv) = extract_first_word(&mut p, Some(","), ExtractFlags::empty())? {
        let (key, value) = split_pair(&kv, "=")?;
        if key.is_empty() {
            return Err(Errno::EINVAL);
        }
        bind_volume_apply_extra(&mut v, key, value)?;
    }
    Ok(v)
}

/// `PROVIDER:VOLUME`
pub fn machine_storage_name_split(s: &str) -> Result<(&str, &str)> {
    if s.is_empty() {
        return Err(Errno::EINVAL);
    }
    let (p, v) = split_pair(s, ":")?;
    if !storage_provider_name_is_valid(p) || !storage_volume_name_is_valid(v) {
        return Err(Errno::EINVAL);
    }
    Ok((p, v))
}

#[cfg(test)]
mod tests {
    use super::*;

    // test-machine-util.c

    fn volume(provider: &str, volume: &str, config: Option<&str>) -> BindVolume {
        BindVolume {
            provider: provider.into(),
            volume: volume.into(),
            config: config.map(String::from),
            template: None,
            create_mode: None,
            read_only: None,
            create_size_bytes: u64::MAX,
            request_as: None,
        }
    }

    #[test]
    fn bind_volume_valid() {
        assert_eq!(
            bind_volume_parse("block:/dev/sda").unwrap(),
            volume("block", "/dev/sda", None)
        );
        assert_eq!(
            bind_volume_parse("block:/dev/sda:virtio-scsi").unwrap(),
            volume("block", "/dev/sda", Some("virtio-scsi"))
        );
        assert_eq!(
            bind_volume_parse("fs:vol-1::create=new,size=64M,template=sparse-file").unwrap(),
            BindVolume {
                create_mode: Some(CreateMode::New),
                template: Some("sparse-file".into()),
                create_size_bytes: 64 * 1024 * 1024,
                ..volume("fs", "vol-1", None)
            }
        );
        assert_eq!(
            bind_volume_parse(
                "fs:vol-2:nvme:create=any,template=allocated-file,size=128M,ro=auto,request-as=blk"
            )
            .unwrap(),
            BindVolume {
                create_mode: Some(CreateMode::Any),
                template: Some("allocated-file".into()),
                request_as: Some(VolumeType::Blk),
                create_size_bytes: 128 * 1024 * 1024,
                read_only: Some(ReadOnlyMode::Auto),
                ..volume("fs", "vol-2", Some("nvme"))
            }
        );
        let read_only = |s| bind_volume_parse(s).unwrap().read_only;
        assert_eq!(
            read_only("block:/dev/sdb:scsi-cd:read-only=yes"),
            Some(ReadOnlyMode::Yes)
        );
        assert_eq!(
            read_only("block:/dev/sdb:scsi-cd:ro=no"),
            Some(ReadOnlyMode::No)
        );
    }

    #[test]
    fn bind_volume_invalid() {
        for bad in [
            ":vol",
            "block:",
            "bl\u{1}ock:vol",
            "block:vol:nv\u{1}me",
            "block:vol::bogus=foo",
            "block:vol::create=bogus",
            "block:vol::request-as=bogus",
            "block:vol::nokey",
            "block:vol::=value",
            "block:vol::create=new,create=any",
            "block:vol::size=64M,create-size=128M",
            "block:vol::size=0",
            "block:vol::read-only=yes,read-only=no",
            "block:vol::read-only=yes,ro=auto",
        ] {
            assert_eq!(bind_volume_parse(bad), Err(Errno::EINVAL), "{bad:?}");
        }
    }

    #[test]
    fn storage_names() {
        assert_eq!(
            machine_storage_name_split("block:/dev/sda"),
            Ok(("block", "/dev/sda"))
        );
        assert!(machine_storage_name_split("fs:vol-1").is_ok());
        for bad in ["", "no-colon", ":vol", "block:", "bl\u{1}ock:vol"] {
            assert_eq!(
                machine_storage_name_split(bad),
                Err(Errno::EINVAL),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn disk_specs() {
        let p = |s: &str| Some(s.to_owned());
        assert_eq!(parse_disk_spec("/a:b"), Ok((None, None, p("/a:b"))));
        assert_eq!(
            parse_disk_spec("nvme:qcow2:/x"),
            Ok((Some(ImageFormat::Qcow2), Some(DiskType::Nvme), p("/x")))
        );
    }
}
