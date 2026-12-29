//! The command line.

use crate::iso9660::{
    iso9660_publisher_name_valid, iso9660_system_name_valid, iso9660_volume_name_valid,
};
use crate::repart::config::parse_key_file;
use crate::repart::types::{
    AppendMode, EmptyMode, FilterPartitionsType, VERITY_SIG_SIZE, round_up_size,
};
use sd_basic::architecture::Architecture;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fileio::{ReadFullFileFlags, read_full_file_full};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::gpt::{
    GptPartitionType, gpt_partition_type_from_string, gpt_partition_type_override_architecture,
};
use sd_basic::hexdecoct::{unbase64mem, unhexmem};
use sd_basic::id128::{Id128, sd_id128_from_string};
use sd_basic::image_policy::{ImagePolicy, parse_image_policy_argument};
use sd_basic::initrd_util::in_initrd;
use sd_basic::memory_util::Erased;
use sd_basic::mountpoint_util::path_is_mount_point;
use sd_basic::parse_util::{parse_sector_size, parse_size, safe_atou_full};
use sd_basic::path_util::filename_is_valid;
use sd_basic::stat_util::dir_is_empty;
use sd_basic::string_util::empty_or_dash;
use sd_basic::terminal_util::isatty_safe;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field, log_notice,
    log_warning, log_warning_errno,
};
use sd_dissect::blockdev_list::{BlockDevListFlags, blockdev_list_print};
use sd_dissect::dissect_image::VeritySettings;
use sd_shared::crypto_util::{
    CertificateSource, KeySource, parse_openssl_certificate_source_argument,
    parse_openssl_key_source_argument,
};
use sd_shared::log_error_synthetic;
use sd_shared::options::{
    CERTIFICATE_SOURCE, HELP, INTROSPECT_CLI, JSON, NO_LEGEND, NO_PAGER, Opt, PRIVATE_KEY_SOURCE,
    VERSION, option, option_certificate, option_group, option_long, option_private_key,
    option_short,
};
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::{
    parse_boolean_argument, parse_json_argument, parse_path_argument,
    parse_tristate_argument_with_auto,
};
use sd_shared::verbs::{Cli, CommandDescription, command};
use sd_tpm2::tpm2_util::{
    Tpm2PCRValue, tpm2_list_devices, tpm2_parse_pcr_argument_append,
    tpm2_parse_pcr_argument_to_mask, tpm2_pcrlock_search_file,
};
use sd_varlink::json::FormatFlags;
use sd_varlink::{InvocationFlags, invocation};
use std::ffi::OsString;
use std::os::fd::AsFd;
use std::sync::OnceLock;

/// PCR 11, which systemd-stub measures the kernel into.
const TPM2_PCR_KERNEL_BOOT: u32 = 11;

/// `u64::MAX` is "not set" for the size, 0 for sector and grain size.
#[derive(Clone, Debug)]
pub struct Arg {
    pub empty: EmptyMode,
    pub dry_run: bool,
    pub node: Option<String>,
    pub node_none: bool,
    pub root: Option<String>,
    pub image: Option<String>,
    pub definitions: Vec<String>,
    pub discard: bool,
    pub can_factory_reset: bool,
    pub factory_reset: Option<bool>,
    pub seed: Id128,
    pub randomize: bool,
    pub pretty: Option<bool>,
    pub size: u64,
    pub size_auto: bool,
    pub json_format_flags: FormatFlags,
    pub pager_flags: PagerFlags,
    pub legend: bool,
    pub key: Option<SharedKey>,
    pub private_key: Option<String>,
    pub private_key_source: KeySource,
    pub certificate: Option<String>,
    pub certificate_source: CertificateSource,
    pub tpm2_device: Option<String>,
    pub tpm2_seal_key_handle: u32,
    pub tpm2_device_key: Option<String>,
    pub tpm2_hash_pcr_values: Vec<Tpm2PCRValue>,
    pub tpm2_public_key: Option<String>,
    pub tpm2_public_key_policyref: Option<String>,
    pub tpm2_public_key_pcr_mask: u32,
    pub tpm2_pcrlock: Option<String>,
    pub split: bool,
    pub filter_partitions: Vec<GptPartitionType>,
    pub filter_partitions_type: FilterPartitionsType,
    pub defer_partitions: Vec<GptPartitionType>,
    pub defer_partitions_empty: bool,
    pub defer_partitions_factory_reset: bool,
    pub sector_size: u64,
    pub grain_size: u64,
    pub image_policy: Option<ImagePolicy>,
    pub architecture: Option<Architecture>,
    pub offline: Option<bool>,
    pub copy_from: Vec<String>,
    pub copy_source: Option<String>,
    pub make_ddi: Option<String>,
    pub append_fstab: AppendMode,
    pub generate_fstab: Option<String>,
    pub generate_crypttab: Option<String>,
    pub verity_settings: Vec<VeritySettings>,
    pub relax_copy_block_security: bool,
    pub varlink: bool,
    pub cow: Option<bool>,
    pub eltorito: bool,
    pub eltorito_system: Option<String>,
    pub eltorito_volume: Option<String>,
    pub eltorito_publisher: Option<String>,
}

/// A key that can be shared.
pub type SharedKey = std::sync::Arc<Erased>;

impl Arg {
    fn new() -> Self {
        Self {
            empty: EmptyMode::Unset,
            dry_run: true,
            node: None,
            node_none: false,
            root: None,
            image: None,
            definitions: Vec::new(),
            discard: true,
            can_factory_reset: false,
            factory_reset: None,
            seed: Id128::NULL,
            randomize: false,
            pretty: None,
            size: u64::MAX,
            size_auto: false,
            json_format_flags: FormatFlags::OFF,
            pager_flags: PagerFlags::empty(),
            legend: true,
            key: None,
            private_key: None,
            private_key_source: KeySource::default(),
            certificate: None,
            certificate_source: CertificateSource::default(),
            tpm2_device: None,
            tpm2_seal_key_handle: 0,
            tpm2_device_key: None,
            tpm2_hash_pcr_values: Vec::new(),
            tpm2_public_key: None,
            tpm2_public_key_policyref: None,
            tpm2_public_key_pcr_mask: 0,
            tpm2_pcrlock: None,
            split: false,
            filter_partitions: Vec::new(),
            filter_partitions_type: FilterPartitionsType::None,
            defer_partitions: Vec::new(),
            defer_partitions_empty: false,
            defer_partitions_factory_reset: false,
            sector_size: 0,
            grain_size: 0,
            image_policy: None,
            architecture: None,
            offline: None,
            copy_from: Vec::new(),
            copy_source: None,
            make_ddi: None,
            append_fstab: AppendMode::No,
            generate_fstab: None,
            generate_crypttab: None,
            verity_settings: Vec::new(),
            relax_copy_block_security: false,
            varlink: false,
            cow: None,
            eltorito: false,
            eltorito_system: None,
            eltorito_volume: None,
            eltorito_publisher: None,
        }
    }
}

static ARG: OnceLock<Arg> = OnceLock::new();

/// What upstream has in `arg_*`. Fixed once [`set_arg`] was called, before anything is read.
pub fn arg() -> &'static Arg {
    ARG.get_or_init(Arg::new)
}

pub fn set_arg(a: Arg) {
    assert!(ARG.set(a).is_ok(), "arguments are set only once");
}

const OPTIONS: &[Opt] = &[
    option_group("Options"),
    HELP,
    VERSION,
    NO_PAGER,
    NO_LEGEND,
    option_group("Operation"),
    option_short("n", "", "Run dry-run operation"),
    option_long("dry-run", "BOOL", "Whether to run dry-run operation"),
    option_long(
        "empty",
        "MODE",
        "How to handle empty disks lacking partition tables (refuse, allow, require, force, create)",
    ),
    option_long("offline", "BOOL", "Whether to build the image offline"),
    option_long(
        "discard",
        "BOOL",
        "Whether to discard backing blocks for new partitions",
    ),
    option_long(
        "cow",
        "BOOL|auto",
        "Whether to enable copy-on-write for newly created image files",
    ),
    option_long(
        "sector-size",
        "SIZE",
        "Set the logical sector size for the image",
    ),
    option_long(
        "grain-size",
        "BYTES",
        "Set the grain size for partition alignment",
    ),
    option_long(
        "architecture",
        "ARCH",
        "Set the generic architecture for the image",
    ),
    option_long("size", "BYTES", "Grow loopback file to specified size"),
    option_long("seed", "UUID", "128-bit seed UUID to derive all UUIDs from"),
    option_long("split", "BOOL", "Whether to generate split artifacts"),
    option_group("Output"),
    option_long(
        "pretty",
        "BOOL",
        "Whether to show pretty summary before doing changes",
    ),
    JSON,
    option_group("Factory Reset"),
    option_long(
        "factory-reset",
        "BOOL",
        "Whether to remove data partitions before recreating them",
    ),
    option_long(
        "can-factory-reset",
        "",
        "Test whether factory reset is defined",
    ),
    option_group("Configuration & Image Control"),
    option_long("root", "PATH", "Operate relative to root path"),
    option_long("image", "PATH", "Operate relative to image file"),
    option_long(
        "image-policy",
        "POLICY",
        "Specify disk image dissection policy",
    ),
    option_long(
        "definitions",
        "DIR",
        "Find partition definitions in specified directory",
    ),
    option_long(
        "list-devices",
        "",
        "List candidate block devices to operate on",
    ),
    option_group("Verity"),
    option_private_key("Private key to use when generating verity roothash signatures"),
    PRIVATE_KEY_SOURCE,
    option_certificate(
        "PEM certificate to use when generating verity roothash signatures, or a provider-specific designation if \
         --certificate-source= is used",
    ),
    CERTIFICATE_SOURCE,
    option_long(
        "join-signature",
        "HASH:SIG",
        "Specify root hash and pkcs7 signature of root hash for verity as a tuple of \
         hex-encoded hash and a DER-encoded PKCS7, either as a path to a file or as an \
         ASCII base64-encoded string prefixed by 'base64:'",
    ),
    option_group("Encryption"),
    option_long("key-file", "PATH", "Key to use when encrypting partitions"),
    option_long("tpm2-device", "PATH", "Path to TPM2 device node to use"),
    option_long(
        "tpm2-device-key",
        "PATH",
        "Enroll a TPM2 device using its public key",
    ),
    option_long(
        "tpm2-seal-key-handle",
        "HANDLE",
        "Specify handle of key to use for sealing",
    ),
    option_long(
        "tpm2-pcrs",
        "PCR1+PCR2+…",
        "TPM2 PCR indexes to use for TPM2 enrollment",
    ),
    option_long(
        "tpm2-public-key",
        "PATH",
        "Enroll signed TPM2 PCR policy against PEM public key",
    ),
    option_long(
        "tpm2-public-key-policyref",
        "STRING",
        "Enroll signed TPM2 PCR policy with the specified policy reference",
    ),
    option_long(
        "tpm2-public-key-pcrs",
        "PCR1+PCR2+…",
        "Enroll signed TPM2 PCR policy for specified TPM2 PCRs",
    ),
    option_long(
        "tpm2-pcrlock",
        "PATH",
        "Specify pcrlock policy to lock against",
    ),
    option_group("Partition Control"),
    option_long(
        "include-partitions",
        "PART1,PART2…",
        "Ignore partitions not of the specified types",
    ),
    option_long(
        "exclude-partitions",
        "PART1,PART2…",
        "Ignore partitions of the specified types",
    ),
    option_long(
        "defer-partitions",
        "PART1,PART2…",
        "Take partitions of the specified types into account but don't populate them yet",
    ),
    option_long(
        "defer-partitions-empty",
        "BOOL",
        "Defer all partitions marked for formatting as empty",
    ),
    option_long(
        "defer-partitions-factory-reset",
        "BOOL",
        "Defer all partitions marked for factory reset",
    ),
    option_group("Copying"),
    option(
        "s",
        "copy-source",
        "PATH",
        "Specify the primary source tree to copy files from",
    ),
    option_long("copy-from", "IMAGE", "Copy partitions from the given image"),
    option_group("DDI Profile"),
    option_long("make-ddi", "TYPE", "Create a DDI of the given type"),
    option_short(
        "S",
        "",
        "Same as --make-ddi=sysext, make a system extension",
    ),
    option_short(
        "C",
        "",
        "Same as --make-ddi=confext, make a configuration extension",
    ),
    option_short(
        "P",
        "",
        "Same as --make-ddi=portable, make a portable service",
    ),
    option_group("Auxiliary Resource Generation"),
    option_long(
        "append-fstab",
        "MODE",
        "How to join the content of a pre-existing fstab with the generated one \
         (no, auto, replace)",
    ),
    option_long(
        "generate-fstab",
        "PATH",
        "Write fstab configuration to the given path",
    ),
    option_long(
        "generate-crypttab",
        "PATH",
        "Write crypttab configuration to the given path",
    ),
    option_group("El Torito boot catalog"),
    option_long(
        "el-torito",
        "BOOL",
        "Whether to add a boot catalog to boot the ESP",
    ),
    option_long(
        "el-torito-system",
        "STRING",
        "Set the system identifier in the ISO9660 descriptor",
    ),
    option_long(
        "el-torito-volume",
        "STRING",
        "Set the volume identifier in the ISO9660 descriptor",
    ),
    option_long(
        "el-torito-publisher",
        "STRING",
        "Set the publisher identifier in the ISO9660 descriptor",
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: &[command(CommandDescription {
        names: &["systemd-repart"],
        abstract_: "Grow and add partitions to a partition table, and generate disk images (DDIs).",
        argspec: &["[DEVICE]"],
        man_pages: &["systemd-repart(8)"],
        ..CommandDescription::EMPTY
    })],
    options: OPTIONS,
};

fn parse_partition_types(s: &str, partitions: &mut Vec<GptPartitionType>) -> Result {
    let flags = ExtractFlags::CUNESCAPE | ExtractFlags::DONT_COALESCE_SEPARATORS;
    let mut p = Some(s);
    loop {
        let name = extract_first_word(&mut p, Some(","), flags).map_err(|e| {
            log_error_errno_field!(
                e,
                "Failed to extract partition type identifier or GUID: {}",
                p.unwrap_or("(null)")
            )
        })?;
        let Some(name) = name else { return Ok(()) };
        partitions.push(gpt_partition_type_from_string(&name).map_err(|e| {
            log_error_errno_field!(
                e,
                "'{name}' is not a valid partition type identifier or GUID"
            )
        })?);
    }
}

fn parse_join_signature(s: &str) -> Result<VeritySettings> {
    let mut p = Some(s);
    let root_hash = extract_first_word(&mut p, Some(":"), ExtractFlags::empty())
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to parse signature parameter '{}'",
                p.unwrap_or("(null)")
            )
        })?
        .unwrap_or_default();
    let Some(p) = p else {
        return Err(log_error_synthetic!(Errno::EINVAL, "Expected hash:sig"));
    };

    let root_hash_sig = match p.strip_prefix("base64:") {
        Some(signature) => unbase64mem(signature).map_err(|e| {
            log_error_errno!(e, "Failed to parse root hash signature '{signature}'")
        })?,
        None => read_full_file_full(
            sd_basic::fd_util::AT_FDCWD,
            p,
            None,
            None,
            ReadFullFileFlags::empty(),
            None,
        )
        .map_err(|e| log_error_errno!(e, "Failed to read root hash signature file '{p}'"))?,
    };
    if root_hash_sig.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Empty verity signature specified."
        ));
    }
    if root_hash_sig.len() as u64 > VERITY_SIG_SIZE {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Verity signatures larger than {VERITY_SIG_SIZE} are not allowed."
        ));
    }

    let hash = unhexmem(&root_hash)
        .map_err(|e| log_error_errno!(e, "Failed to parse root hash '{root_hash}'"))?;
    if hash.len() < 16 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Root hash must be at least 128-bit long: {root_hash}"
        ));
    }
    Ok(VeritySettings {
        root_hash: hash,
        root_hash_sig,
        ..Default::default()
    })
}

/// `None` if there is nothing left to do.
#[expect(
    clippy::too_many_lines,
    clippy::unreachable,
    reason = "one arm for each option in the table above, and there are no others"
)]
pub fn parse_argv(argv: Vec<OsString>) -> Result<Option<Arg>> {
    let mut a = Arg::new();
    let mut public_key_pcr_mask = None;
    let mut auto_public_key_pcr_mask = true;
    let mut auto_pcrlock = true;

    let mut opts = CLI.option_parser(argv);
    while let Some(name) = opts.option_parse()? {
        let arg = || opts.arg();
        let text = || Some(arg().to_owned());
        let path = || parse_path_argument(arg(), false);
        let boolean = || parse_boolean_argument(&format!("--{name}="), Some(arg()));
        let tristate = || parse_tristate_argument_with_auto(&format!("--{name}="), arg());
        // Messages without the text of the error
        macro_rules! refuse {
            ($($arg:tt)+) => { return Err(log_error_synthetic!(Errno::EINVAL, $($arg)+)) };
        }
        match name {
            "help" => return CLI.command_print_help(Some(a.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "no-pager" => a.pager_flags |= PagerFlags::DISABLE,
            "no-legend" => a.legend = false,
            "n" => a.dry_run = true,
            "dry-run" => a.dry_run = boolean()?,
            "empty" => {
                a.empty = if arg().is_empty() {
                    EmptyMode::Unset
                } else {
                    match EmptyMode::from_string(arg()) {
                        Some(mode) => mode,
                        None => {
                            return Err(log_error_errno_field!(
                                Errno::EINVAL,
                                "Failed to parse --empty= parameter: {}",
                                arg()
                            ));
                        }
                    }
                };
            }
            "offline" => a.offline = tristate()?,
            "discard" => a.discard = boolean()?,
            "cow" => a.cow = tristate()?,
            "sector-size" => a.sector_size = parse_sector_size(arg())?,
            "grain-size" => {
                a.grain_size = parse_size(arg(), 1024).map_err(|e| {
                    log_error_errno_field!(e, "Failed to parse --grain-size= parameter: {}", arg())
                })?;
                if a.grain_size < 512 || !a.grain_size.is_power_of_two() {
                    refuse!("Grain size must be a power of 2 >= 512.");
                }
            }
            "architecture" => {
                a.architecture = match Architecture::from_string(arg()) {
                    Some(architecture) => Some(architecture),
                    None => refuse!("Invalid architecture '{}'.", arg()),
                };
            }
            "size" if arg() == "auto" => {
                a.size = u64::MAX;
                a.size_auto = true;
            }
            "size" => {
                let parsed = parse_size(arg(), 1024).map_err(|e| {
                    log_error_errno_field!(e, "Failed to parse --size= parameter: {}", arg())
                })?;
                let rounded = round_up_size(parsed, 4096);
                if rounded == 0 {
                    return Err(log_error_synthetic!(
                        Errno::ERANGE,
                        "Specified image size too small, refusing."
                    ));
                }
                if rounded == u64::MAX {
                    return Err(log_error_synthetic!(
                        Errno::ERANGE,
                        "Specified image size too large, refusing."
                    ));
                }
                if rounded != parsed {
                    log_warning!(
                        "Specified size is not a multiple of 4096, rounding up automatically. ({parsed} {} {rounded})",
                        glyph(Glyph::ArrowRight)
                    );
                }
                a.size = rounded;
                a.size_auto = false;
            }
            "seed" => match arg() {
                "" => {
                    a.seed = Id128::NULL;
                    a.randomize = false;
                }
                "random" => a.randomize = true,
                seed => {
                    a.seed = sd_id128_from_string(seed).inspect_err(|e| {
                        log_error_errno_field!(e, "Failed to parse seed: {seed}");
                    })?;
                    a.randomize = false;
                }
            },
            "split" => a.split = boolean()?,
            "pretty" => a.pretty = Some(boolean()?),
            "json" => match parse_json_argument(arg())? {
                Some(flags) => a.json_format_flags = flags,
                None => return Ok(None),
            },
            "factory-reset" => a.factory_reset = Some(boolean()?),
            "can-factory-reset" => a.can_factory_reset = true,
            "root" => a.root = path()?,
            "image" => {
                a.image = path()?;
                a.relax_copy_block_security = false;
            }
            "image-policy" => a.image_policy = Some(parse_image_policy_argument(arg())?),
            "definitions" => a.definitions.extend(path()?),
            "list-devices" => {
                blockdev_list_print(
                    BlockDevListFlags::SHOW_SYMLINKS
                        | BlockDevListFlags::REQUIRE_PARTITION_SCANNING
                        | BlockDevListFlags::IGNORE_RAMDISK
                        | BlockDevListFlags::IGNORE_READ_ONLY,
                )?;
                return Ok(None);
            }
            "private-key" => a.private_key = text(),
            "private-key-source" => {
                a.private_key_source = parse_openssl_key_source_argument(arg())?;
            }
            "certificate" => a.certificate = text(),
            "certificate-source" => {
                a.certificate_source = parse_openssl_certificate_source_argument(arg())?;
            }
            "join-signature" => {
                let settings = parse_join_signature(arg())?;
                if a.verity_settings
                    .iter()
                    .any(|v| v.root_hash == settings.root_hash)
                {
                    return Err(log_error_errno!(
                        Errno::EEXIST,
                        "Failed to add entry to hashmap"
                    ));
                }
                a.verity_settings.push(settings);
            }
            "key-file" => a.key = Some(parse_key_file(arg())?.into()),
            "tpm2-device" => match arg() {
                "list" => return tpm2_list_devices(true, false).map(|()| None),
                "auto" => a.tpm2_device = None,
                _ => a.tpm2_device = text(),
            },
            "tpm2-device-key" => a.tpm2_device_key = path()?,
            "tpm2-seal-key-handle" => {
                a.tpm2_seal_key_handle = safe_atou_full(arg(), 16).map_err(|e| {
                    log_error_errno!(e, "Could not parse TPM2 seal key handle index '{}'", arg())
                })?;
            }
            "tpm2-pcrs" => tpm2_parse_pcr_argument_append(arg(), &mut a.tpm2_hash_pcr_values)?,
            "tpm2-public-key" => a.tpm2_public_key = path()?,
            "tpm2-public-key-policyref" => a.tpm2_public_key_policyref = text(),
            "tpm2-public-key-pcrs" => {
                auto_public_key_pcr_mask = false;
                tpm2_parse_pcr_argument_to_mask(arg(), &mut public_key_pcr_mask)?;
            }
            "tpm2-pcrlock" => {
                a.tpm2_pcrlock = path()?;
                auto_pcrlock = false;
            }
            "include-partitions" | "exclude-partitions" => {
                let type_ = if name == "include-partitions" {
                    FilterPartitionsType::Include
                } else {
                    FilterPartitionsType::Exclude
                };
                if a.filter_partitions_type != FilterPartitionsType::None
                    && a.filter_partitions_type != type_
                {
                    refuse!(
                        "Combination of --include-partitions= and --exclude-partitions= is invalid."
                    );
                }
                parse_partition_types(arg(), &mut a.filter_partitions)?;
                a.filter_partitions_type = type_;
            }
            "defer-partitions" => parse_partition_types(arg(), &mut a.defer_partitions)?,
            "defer-partitions-empty" => a.defer_partitions_empty = boolean()?,
            "defer-partitions-factory-reset" => a.defer_partitions_factory_reset = boolean()?,
            "copy-source" => a.copy_source = path()?,
            "copy-from" => a.copy_from.extend(path()?),
            "make-ddi" => {
                if !filename_is_valid(arg()) {
                    refuse!("Invalid DDI type: {}", arg());
                }
                a.make_ddi = text();
            }
            "S" => a.make_ddi = Some("sysext".into()),
            "C" => a.make_ddi = Some("confext".into()),
            "P" => a.make_ddi = Some("portable".into()),
            "append-fstab" => {
                a.append_fstab = if arg().is_empty() {
                    AppendMode::Auto
                } else {
                    match AppendMode::from_string(arg()) {
                        Some(mode) => mode,
                        None => {
                            return Err(log_error_errno_field!(
                                Errno::EINVAL,
                                "Failed to parse --append-fstab= parameter: {}",
                                arg()
                            ));
                        }
                    }
                };
            }
            "generate-fstab" => a.generate_fstab = path()?,
            "generate-crypttab" => a.generate_crypttab = path()?,
            "el-torito" => a.eltorito = boolean()?,
            "el-torito-system" => {
                if !iso9660_system_name_valid(arg()) {
                    refuse!("Invalid value '{}' for --el-torito-system=.", arg());
                }
                a.eltorito_system = text();
            }
            "el-torito-volume" => {
                if !iso9660_volume_name_valid(arg()) {
                    refuse!("Invalid value '{}' for --el-torito-volume=.", arg());
                }
                a.eltorito_volume = text();
            }
            "el-torito-publisher" => {
                if !iso9660_publisher_name_valid(arg()) {
                    refuse!("Invalid value '{}' for --el-torito-publisher=.", arg());
                }
                a.eltorito_publisher = text();
            }
            "introspect-cli" => {
                return CLI.introspect_cli(a.json_format_flags).map(|_| None);
            }
            _ => unreachable!("every option in the table is handled"),
        }
    }
    a.tpm2_public_key_pcr_mask = if auto_public_key_pcr_mask {
        1 << TPM2_PCR_KERNEL_BOOT
    } else {
        public_key_pcr_mask.unwrap_or(0)
    };
    check_arguments(a, &opts.args(), auto_pcrlock).map(Some)
}

/// Combinations that are refused, and what follows from the other arguments.
fn check_arguments(mut a: Arg, args: &[String], auto_pcrlock: bool) -> Result<Arg> {
    macro_rules! refuse {
        ($($arg:tt)+) => { return Err(log_error_synthetic!(Errno::EINVAL, $($arg)+)) };
    }

    if args.len() > 1 {
        refuse!("Expected at most one argument, the path to the block device or image file.");
    }

    if a.make_ddi.is_some() {
        if !a.definitions.is_empty() {
            refuse!("Combination of --make-ddi= and --definitions= is not supported.");
        }
        if !matches!(a.empty, EmptyMode::Unset | EmptyMode::Create) {
            refuse!(
                "Combination of --make-ddi= and --empty={} is not supported.",
                a.empty
            );
        }
        if a.size == u64::MAX {
            a.size_auto = true;
        }
        let Some(copy_source) = &a.copy_source else {
            refuse!("No --copy-source= specified, refusing.");
        };
        if dir_is_empty(copy_source, false)
            .map_err(|e| log_error_errno!(e, "Failed to determine if '{copy_source}' is empty"))?
        {
            return Err(log_error_synthetic!(
                Errno::ENOENT,
                "Source directory '{copy_source}' is empty, refusing to create empty image."
            ));
        }
        if a.seed.is_null() && !a.randomize {
            // /etc/machine-id must not leak into images built this way.
            log_notice!(
                "No seed value specified, randomizing generated UUIDs, resulting image will not be reproducible."
            );
            a.randomize = true;
        }
        a.empty = EmptyMode::Create;
    }

    if a.empty == EmptyMode::Unset {
        a.empty = EmptyMode::Refuse;
    }
    let from_empty = matches!(
        a.empty,
        EmptyMode::Force | EmptyMode::Require | EmptyMode::Create
    );
    if !a.verity_settings.is_empty() && a.certificate.is_none() {
        refuse!("Verity signature specified without --certificate=.");
    }
    if a.factory_reset == Some(true) && from_empty {
        refuse!(
            "Combination of --factory-reset=yes and --empty=force/--empty=require/--empty=create is invalid."
        );
    }

    if a.can_factory_reset {
        a.dry_run = true; // So that things are opened strictly read-only
    } else if a.empty == EmptyMode::Create {
        a.dry_run = false; // We cannot break anyone's partition table that way.
    }
    // Only if we are just reviewing
    if !a.dry_run {
        a.pager_flags |= PagerFlags::DISABLE;
    }
    if a.empty == EmptyMode::Create && a.size == u64::MAX && !a.size_auto {
        refuse!("If --empty=create is specified, --size= must be specified, too.");
    }

    if a.image.is_some() && a.root.is_some() {
        refuse!(
            "Please specify either --root= or --image=, the combination of both is not supported."
        );
    } else if a.image.is_none() && a.root.is_none() && in_initrd() {
        // The former is preferred if it is mounted, so that the behaviour is deterministic on systems
        // where /usr/ is supplied by the vendor but the root file system formatted on first boot.
        let sysusr = path_is_mount_point("/sysusr/usr").unwrap_or_else(|e| {
            if e != Errno::ENOENT {
                log_debug_errno!(
                    e,
                    "Unable to determine whether /sysusr/usr is a mount point, assuming it is not"
                );
            }
            false
        });
        a.root = Some(if sysusr { "/sysusr" } else { "/sysroot" }.into());
        a.relax_copy_block_security = true;
    }

    if let Some(node) = args.first() {
        if empty_or_dash(node) {
            a.node_none = true;
        } else {
            a.node = Some(node.clone());
        }
    }
    // With "-" there is no node either, as in C.
    if from_empty && a.node.is_none() && a.image.is_none() {
        refuse!(
            "A path to a device node or image file must be specified when --make-ddi=, --empty=force, --empty=require or --empty=create are used."
        );
    }
    if a.split && a.node.is_none() {
        refuse!("A path to an image file must be specified when --split is used.");
    }

    if auto_pcrlock {
        match tpm2_pcrlock_search_file(None) {
            Ok((_, path)) => {
                log_debug!("Automatically using pcrlock policy '{path}'.");
                a.tpm2_pcrlock = Some(path);
            }
            Err(Errno::ENOENT) => {}
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Search for pcrlock.json failed, assuming it does not exist"
                );
            }
        }
    }

    if a.pretty.is_none() && isatty_safe(sd_basic::stdio::stdout().as_fd()) {
        a.pretty = Some(true);
    }

    if let Some(architecture) = a.architecture {
        for t in a
            .filter_partitions
            .iter_mut()
            .chain(&mut a.defer_partitions)
        {
            *t = gpt_partition_type_override_architecture(*t, architecture);
        }
    }

    if a.append_fstab != AppendMode::No && a.generate_fstab.is_none() {
        refuse!(
            "No --generate-fstab= specified for --append-fstab={}.",
            a.append_fstab
        );
    }

    a.varlink = invocation(InvocationFlags::ALLOW_ACCEPT)
        .map_err(|e| log_error_errno!(e, "Failed to check if invoked in Varlink mode"))?;
    if a.varlink {
        a.pager_flags |= PagerFlags::DISABLE;
    }
    Ok(a)
}
