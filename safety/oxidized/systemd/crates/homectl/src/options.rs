//! The command line: the tables of verbs and options, and what options do to the identity.

use std::ffi::OsString;
use std::fs::File;
use std::io::BufReader;
use std::os::fd::AsFd;

use nix::fcntl::OFlag;
use sd_basic::argv_util::argv_area;
use sd_basic::capability_util::{CAP_MASK_UNSET, capability_set_to_strv, parse_capability_set};
use sd_basic::cgroup_util::cgroup_weight_is_ok;
use sd_basic::env_util::{getenv_bool, strv_env_replace_passthrough};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fileio::{LONG_LINE_MAX, read_line};
use sd_basic::fs_util::{parse_cifs_service, xopenat};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::locale_util::{locale_is_installed, locale_is_valid};
use sd_basic::memory_util::explicit_bzero_safe;
use sd_basic::parse_util::{
    parse_boolean, parse_mode, parse_nice, parse_sector_size, parse_size, safe_atou, safe_atou64,
};
use sd_basic::path_util::filename_is_valid;
use sd_basic::percent_util::{parse_permyriad, uint32_scale_from_permyriad};
use sd_basic::rlimit_util::{rlimit_from_string_harder, rlimit_parse, rlimit_to_string};
use sd_basic::stat_util::fd_verify_regular;
use sd_basic::string_util::{StringSafeFlags, string_has_cc, string_is_safe};
use sd_basic::strv::{strv_extend_strv, strv_sort_uniq, strv_uniq};
use sd_basic::time::{parse_birth_date, parse_sec, parse_timestamp, timezone_is_valid};
use sd_basic::uid_classification::{uid_is_dynamic, uid_is_greeter, uid_is_system};
use sd_basic::user_util::{
    UID_NOBODY, ValidUserFlags, parse_uid, valid_gecos, valid_home, valid_shell,
    valid_user_group_name,
};
use sd_basic::{
    Errno, Result, log_debug_errno, log_error_errno, log_error_errno_field, log_warning,
};
use sd_bus_shared::bus_util::BusTransport;
use sd_bus_shared::parse_argument::parse_machine_argument;
use sd_cryptsetup::libfido2_util::{
    COSE_ES256, Fido2EnrollFlags, fido2_find_device_auto, fido2_list_devices, parse_fido2_algorithm,
};
use sd_cryptsetup::pkcs11_util::{pkcs11_find_token_auto, pkcs11_list_tokens};
use sd_shared::dns_domain::dns_name_is_valid;
use sd_shared::log_error_synthetic;
use sd_shared::options::{
    HELP, HOST, INTROSPECT_CLI, JSON, LOWERCASE_J, MACHINE, NO_ASK_PASSWORD, NO_LEGEND, NO_PAGER,
    Opt, VERSION, option, option_group, option_help_verbatim, option_long, option_short,
};
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::{parse_boolean_argument, parse_json_argument, parse_path_argument};
use sd_shared::verbs::{
    Cli, CommandDescription, CommandFlags, VERB_ANY, VerbFlags, command, verb, verb_group,
    verb_noarg,
};
use sd_userdb::user_record::{
    AutoResizeMode, REBALANCE_WEIGHT_MAX, REBALANCE_WEIGHT_MIN, REBALANCE_WEIGHT_OFF,
    pkcs11_uri_valid, suitable_blob_filename,
};
use sd_varlink::json::{self, Builder, FormatFlags, Value};

use crate::firstboot::verb_firstboot;
use crate::signing_keys::{
    verb_add_signing_key, verb_get_signing_key, verb_list_signing_keys, verb_remove_signing_key,
};
use crate::verbs::*;
use crate::{Context, ExportFormat};

const NO_FLAGS: VerbFlags = VerbFlags::empty();

pub static CLI: Cli<Context> = Cli {
    items: &[
        command(CommandDescription {
            names: &["homectl"],
            abstract_: "Create, manipulate or inspect home directories.",
            man_pages: &["homectl(1)"],
            // The options are very wide.
            flags: CommandFlags::HELP_SEPARATE,
            ..CommandDescription::EMPTY
        }),
        verb_group("Basic User Manipulation Commands"),
        verb(
            verb_list_homes,
            "list",
            &[],
            VERB_ANY,
            1,
            VerbFlags::DEFAULT,
            "List home areas",
        ),
        verb(
            verb_inspect_homes,
            "inspect",
            &["USER…"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Inspect a home area",
        ),
        verb(
            verb_create_home,
            "create",
            &["USER"],
            VERB_ANY,
            2,
            NO_FLAGS,
            "Create a home area",
        ),
        verb(
            verb_update_home,
            "update",
            &["USER"],
            VERB_ANY,
            2,
            NO_FLAGS,
            "Update a home area",
        ),
        verb(
            verb_passwd_home,
            "passwd",
            &["USER"],
            VERB_ANY,
            2,
            NO_FLAGS,
            "Change password of a home area",
        ),
        verb(
            verb_resize_home,
            "resize",
            &["USER SIZE"],
            2,
            3,
            NO_FLAGS,
            "Resize a home area",
        ),
        verb(
            verb_remove_home,
            "remove",
            &["USER…"],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Remove a home area",
        ),
        verb_group("Advanced User Manipulation Commands"),
        verb(
            verb_activate_home,
            "activate",
            &["USER…"],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Activate a home area",
        ),
        verb(
            verb_deactivate_home,
            "deactivate",
            &["USER…"],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Deactivate a home area",
        ),
        verb_noarg(
            verb_deactivate_all_homes,
            "deactivate-all",
            "Deactivate all active home areas",
        ),
        verb(
            verb_with_home,
            "with",
            &["USER [COMMAND…]"],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Run shell or command with access to a home area",
        ),
        verb(
            verb_authenticate_homes,
            "authenticate",
            &["USER…"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Authenticate a home area",
        ),
        verb_group("User Migration Commands"),
        verb(
            verb_adopt_home,
            "adopt",
            &["PATH…"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Add an existing home area on this system",
        ),
        verb(
            verb_register_home,
            "register",
            &["PATH…"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Register a user record locally",
        ),
        verb(
            verb_unregister_home,
            "unregister",
            &["USER…"],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Unregister a user record locally",
        ),
        verb_group("Signing Keys Commands"),
        verb_noarg(
            verb_list_signing_keys,
            "list-signing-keys",
            "List home signing keys",
        ),
        verb(
            verb_get_signing_key,
            "get-signing-key",
            &["[NAME…]"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Get a named home signing key",
        ),
        verb(
            verb_add_signing_key,
            "add-signing-key",
            &["FILE…"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Add home signing key",
        ),
        verb(
            verb_remove_signing_key,
            "remove-signing-key",
            &["NAME…"],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Remove home signing key",
        ),
        verb_group("Lock/Unlock Commands"),
        verb(
            verb_lock_home,
            "lock",
            &["USER…"],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Temporarily lock an active home area",
        ),
        verb(
            verb_unlock_home,
            "unlock",
            &["USER…"],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Unlock a temporarily locked home area",
        ),
        verb_noarg(
            verb_lock_all_homes,
            "lock-all",
            "Lock all suitable home areas",
        ),
        verb_group("Other Commands"),
        verb_noarg(
            verb_rebalance,
            "rebalance",
            "Rebalance free space between home areas",
        ),
        verb_noarg(
            verb_firstboot,
            "firstboot",
            "Run first-boot home area creation wizard",
        ),
        verb(verb_help, "help", &[], VERB_ANY, VERB_ANY, NO_FLAGS, ""),
    ],
    options: OPTIONS,
};

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long(
        "offline",
        "",
        "Don't update record embedded in home directory",
    ),
    HOST,
    MACHINE,
    option("I", "identity", "PATH", "Read JSON identity from file"),
    JSON,
    LOWERCASE_J,
    option_long(
        "export-format",
        "FORMAT",
        "Strip JSON inspection data (full, stripped, minimal)",
    ),
    option_short("E", "", "Same as -j --export-format=stripped"),
    option_help_verbatim("-EE", "Same as -j --export-format=minimal"),
    option_long("key-name", "NAME", "Key name when adding a signing key"),
    option_long(
        "seize",
        "BOOL",
        "Whether to strip existing signatures of user record when creating",
    ),
    option_long(
        "prompt-new-user",
        "",
        "firstboot: Query user interactively for user to create",
    ),
    option_long(
        "prompt-groups",
        "BOOL",
        "In first-boot mode, don't prompt for auxiliary group memberships",
    ),
    option_long(
        "prompt-shell",
        "BOOL",
        "In first-boot mode, don't prompt for shells",
    ),
    option_long(
        "chrome",
        "BOOL",
        "In first-boot mode, don't show colour bar at top and bottom of terminal",
    ),
    option_long(
        "mute-console",
        "BOOL",
        "In first-boot mode, tell kernel/PID 1 to not write to the console while running",
    ),
    NO_PAGER,
    NO_LEGEND,
    NO_ASK_PASSWORD,
    option_group("General User Record Properties"),
    option("c", "real-name", "REALNAME", "Real name for user"),
    // Some options have a second name without help, to agree with useradd(8).
    option_long("comment", "REALNAME", ""),
    option_long("realm", "REALM", "Realm to create user in"),
    option_long("alias", "ALIAS", "Define alias usernames for this account"),
    option_long("email-address", "EMAIL", "Email address for user"),
    option_long("location", "LOCATION", "Set location of user on earth"),
    option_long("birth-date", "DATE", "Set user birth date (YYYY-MM-DD)").optional_arg(),
    option_long("icon-name", "NAME", "Icon name for user"),
    option("d", "home-dir", "PATH", "Home directory"),
    option("u", "uid", "UID", "Numeric UID for user"),
    option("G", "member-of", "GROUP", "Add user to group"),
    option_long("groups", "GROUP", ""),
    option_long(
        "capability-bounding-set",
        "CAPS",
        "Bounding POSIX capability set",
    ),
    option_long(
        "capability-ambient-set",
        "CAPS",
        "Ambient POSIX capability set",
    ),
    option_long("access-mode", "MODE", "User home directory access mode"),
    option_long("umask", "MODE", "Umask for user when logging in"),
    option("k", "skel", "PATH", "Skeleton directory to use"),
    option("s", "shell", "PATH", "Shell for account"),
    option_long(
        "setenv",
        "VARIABLE[=VALUE]",
        "Set an environment variable at log-in",
    ),
    option_long("timezone", "TIMEZONE", "Set a time-zone"),
    option_long("language", "LOCALE", "Set preferred languages"),
    option_long("default-area", "AREA", "Select default area"),
    option_group("Authentication User Record Properties"),
    option_long("ssh-authorized-keys", "KEYS", "Specify SSH public keys"),
    option_long(
        "pkcs11-token-uri",
        "URI",
        "URI to PKCS#11 security token containing private key and matching X.509 certificate",
    ),
    option_long(
        "fido2-device",
        "PATH",
        "Path to FIDO2 hidraw device with hmac-secret extension",
    ),
    option_long(
        "fido2-with-client-pin",
        "BOOL",
        "Whether to require entering a PIN to unlock the account",
    ),
    option_long(
        "fido2-with-user-presence",
        "BOOL",
        "Whether to require user presence to unlock the account",
    ),
    option_long(
        "fido2-with-user-verification",
        "BOOL",
        "Whether to require user verification to unlock the account",
    ),
    option_long("recovery-key", "BOOL", "Add a recovery key"),
    option_long(
        "recovery-key-file",
        "PATH",
        "Write the generated recovery key to a file",
    ),
    option_group("Blob Directory User Record Properties"),
    option(
        "b",
        "blob",
        "[FILENAME=]PATH",
        "Path to a replacement blob directory, or replace an individual files in the blob directory",
    ),
    option_long("avatar", "PATH", "Path to user avatar picture"),
    option_long(
        "login-background",
        "PATH",
        "Path to user login background picture",
    ),
    option_group("Account Management User Record Properties"),
    option_long("locked", "BOOL", "Set locked account state"),
    option_long("not-before", "TIMESTAMP", "Do not allow logins before"),
    option_long("not-after", "TIMESTAMP", "Do not allow logins after"),
    option_long("expiredate", "TIMESTAMP", ""),
    option_short("e", "TIMESTAMP", ""),
    option_long(
        "rate-limit-interval",
        "SECS",
        "Login rate-limit interval in seconds",
    ),
    option_long(
        "rate-limit-burst",
        "NUMBER",
        "Login rate-limit attempts per interval",
    ),
    option_group("Password Policy User Record Properties"),
    option_long("password-hint", "HINT", "Set Password hint"),
    option_long(
        "enforce-password-policy",
        "BOOL",
        "Control whether to enforce system's password policy for this user",
    ),
    option_short("P", "", "Same as --enforce-password-policy=no"),
    option_long(
        "password-change-now",
        "BOOL",
        "Require the password to be changed on next login",
    ),
    option_long(
        "password-change-min",
        "TIME",
        "Require minimum time between password changes",
    ),
    option_long(
        "password-change-max",
        "TIME",
        "Require maximum time between password changes",
    ),
    option_long(
        "password-change-warn",
        "TIME",
        "How much time to warn before password expiry",
    ),
    option_long(
        "password-change-inactive",
        "TIME",
        "How much time to block password after expiry",
    ),
    option_group("Resource Management User Record Properties"),
    option_long("disk-size", "BYTES", "Size to assign the user on disk"),
    option_long("nice", "NICE", "Nice level for user"),
    option_long("rlimit", "LIMIT=VALUE[:VALUE]", "Set resource limits"),
    option_long("tasks-max", "MAX", "Set maximum number of per-user tasks"),
    option_long("memory-high", "BYTES", "Set high memory threshold in bytes"),
    option_long("memory-max", "BYTES", "Set maximum memory limit"),
    option_long("cpu-weight", "WEIGHT", "Set CPU weight"),
    option_long("io-weight", "WEIGHT", "Set IO weight"),
    option_long("tmp-limit", "BYTES|PERCENT", "Set limit on /tmp/"),
    option_long("dev-shm-limit", "BYTES|PERCENT", "Set limit on /dev/shm/"),
    option_group("Storage User Record Properties"),
    option_long(
        "storage",
        "STORAGE",
        "Storage type to use (luks, fscrypt, directory, subvolume, cifs)",
    ),
    option_long("image-path", "PATH", "Path to image file/directory"),
    option_long(
        "drop-caches",
        "BOOL",
        "Whether to automatically drop caches on logout",
    ),
    option_group("LUKS Storage User Record Properties"),
    option_long(
        "fs-type",
        "TYPE",
        "File system type to use in case of luks storage (btrfs, ext4, xfs)",
    ),
    option_long(
        "luks-discard",
        "BOOL",
        "Whether to use 'discard' feature of file system when activated (mounted)",
    ),
    option_long(
        "luks-offline-discard",
        "BOOL",
        "Whether to trim file on logout",
    ),
    option_long("luks-cipher", "CIPHER", "Cipher to use for LUKS encryption"),
    option_long(
        "luks-cipher-mode",
        "MODE",
        "Cipher mode to use for LUKS encryption",
    ),
    option_long(
        "luks-volume-key-size",
        "BITS",
        "Volume key size to use for LUKS encryption",
    ),
    option_long(
        "luks-pbkdf-type",
        "TYPE",
        "Password-based Key Derivation Function to use",
    ),
    option_long(
        "luks-pbkdf-hash-algorithm",
        "ALG",
        "PBKDF hash algorithm to use",
    ),
    option_long(
        "luks-pbkdf-time-cost",
        "SECS",
        "Time cost for PBKDF in seconds",
    ),
    option_long(
        "luks-pbkdf-memory-cost",
        "BYTES",
        "Memory cost for PBKDF in bytes",
    ),
    option_long(
        "luks-pbkdf-parallel-threads",
        "N",
        "Number of parallel threads for PKBDF",
    ),
    option_long(
        "luks-sector-size",
        "BYTES",
        "Sector size for LUKS encryption in bytes",
    ),
    option_long("luks-extra-mount-options", "…", "LUKS extra mount options"),
    option_long("luks-pbkdf-force-iterations", "NUMBER", ""),
    option_long(
        "auto-resize-mode",
        "MODE",
        "Automatically grow/shrink home on login/logout",
    ),
    option_long("rebalance-weight", "WEIGHT", "Weight while rebalancing"),
    option_group("Mounting User Record Properties"),
    option_long(
        "nosuid",
        "BOOL",
        "Control the 'nosuid' flag of the home mount",
    ),
    option_long(
        "nodev",
        "BOOL",
        "Control the 'nodev' flag of the home mount",
    ),
    option_long(
        "noexec",
        "BOOL",
        "Control the 'noexec' flag of the home mount",
    ),
    option_group("CIFS User Record Properties"),
    option_long("cifs-domain", "DOMAIN", "CIFS (Windows) domain"),
    option_long("cifs-user-name", "USER", "CIFS (Windows) user name"),
    option_long(
        "cifs-service",
        "SERVICE",
        "CIFS (Windows) service to mount as home area",
    ),
    option_long(
        "cifs-extra-mount-options",
        "…",
        "CIFS (Windows) extra mount options",
    ),
    option_group("Login Behaviour User Record Properties"),
    option_long(
        "stop-delay",
        "SECS",
        "How long to leave user services running after logout",
    ),
    option_long(
        "kill-processes",
        "BOOL",
        "Whether to kill user processes when sessions terminate",
    ),
    option_long(
        "auto-login",
        "BOOL",
        "Try to log this user in automatically",
    ),
    option_long(
        "session-launcher",
        "LAUNCHER",
        "Preferred session launcher file",
    ),
    option_long("session-type", "TYPE", "Preferred session type"),
    option_long("fido2-credential-algorithm", "ALG", ""),
    option_long("match", "any|this|other|auto", ""),
    option_short("A", "", ""),
    option_short("T", "", ""),
    option_short("N", "", ""),
    INTROSPECT_CLI,
];

fn verb_help(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    CLI.command_print_help(Some(c.pager_flags))
}

/// The parts of the identity that options go to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Extra,
    Privileged,
    ThisMachine,
    OtherMachines,
}

/// The largest size that does not mean "do not change".
const DISK_SIZE_MAX: u64 = u64::MAX - 1;

pub fn parse_disk_size(t: &str) -> Result<u64> {
    match t {
        "min" => Ok(0),
        "max" => Ok(DISK_SIZE_MAX),
        _ => {
            let ds = parse_size(t, 1024).inspect_err(|e| {
                log_error_errno_field!(e, "Failed to parse disk size parameter: {t}");
            })?;
            if ds > DISK_SIZE_MAX {
                return Err(log_error_synthetic!(
                    Errno::ERANGE,
                    "Disk size out of range: {t}"
                ));
            }
            Ok(ds)
        }
    }
}

/// Overwrites the argument where other processes see it.
fn erase_argument(arg: &str) {
    let Some((address, size)) = argv_area() else {
        return;
    };
    // SAFETY: this is the memory of our own arguments, which are only read when the program starts.
    let area = unsafe { std::slice::from_raw_parts_mut(address as *mut u8, size) };
    if !arg.is_empty()
        && let Some(i) = area.windows(arg.len()).position(|w| w == arg.as_bytes())
    {
        explicit_bzero_safe(&mut area[i..i + arg.len()]);
    }
}

fn failed_to_set(field: &str) -> impl Fn(Errno) -> Errno + '_ {
    move |e| log_error_errno!(e, "Failed to set {field} field")
}

fn failed_to_parse(field: &str, arg: &str) -> impl Fn(Errno) -> Errno {
    move |e| log_error_errno_field!(e, "Failed to parse {field} parameter: {arg}")
}

impl Context {
    fn new(destination: String) -> Self {
        Self {
            pager_flags: PagerFlags::empty(),
            legend: true,
            ask_password: true,
            transport: BusTransport::Local,
            host: None,
            destination,
            offline: false,
            identity: None,
            identity_extra: Value::NULL,
            identity_extra_privileged: Value::NULL,
            identity_extra_this_machine: Value::NULL,
            identity_extra_other_machines: Value::NULL,
            identity_extra_rlimits: Value::NULL,
            identity_filter: Vec::new(),
            identity_filter_rlimits: Vec::new(),
            disk_size: u64::MAX,
            disk_size_relative: u64::MAX,
            pkcs11_token_uri: Vec::new(),
            fido2_device: Vec::new(),
            fido2_lock_with: Fido2EnrollFlags::PIN | Fido2EnrollFlags::UP,
            fido2_cred_alg: COSE_ES256,
            recovery_key: false,
            recovery_key_file: None,
            json_format_flags: FormatFlags::OFF,
            export_format: ExportFormat::Full,
            capability_bounding_set: CAP_MASK_UNSET,
            capability_ambient_set: CAP_MASK_UNSET,
            blob_dir: None,
            blob_clear: false,
            blob_files: Default::default(),
            key_name: None,
            dry_run: false,
            seize: true,
            prompt_new_user: false,
            prompt_shell: true,
            prompt_groups: true,
            chrome: true,
            mute_console: false,
        }
    }

    /// For the shell, which has no options.
    pub fn without_options(destination: String) -> Self {
        Self::new(destination)
    }

    fn part(&mut self, part: Part) -> &mut Value {
        match part {
            Part::Extra => &mut self.identity_extra,
            Part::Privileged => &mut self.identity_extra_privileged,
            Part::ThisMachine => &mut self.identity_extra_this_machine,
            Part::OtherMachines => &mut self.identity_extra_other_machines,
        }
    }

    fn set(&mut self, part: Part, field: &str, value: impl Into<Value>) -> Result {
        json::set_field(self.part(part), field, value.into()).map_err(failed_to_set(field))
    }

    /// Has the fields removed from the old record, and forgets what options further left set them to.
    fn drop_from_identity(&mut self, fields: &[&str]) -> Result {
        strv_extend_strv(&mut self.identity_filter, fields, true);
        for part in [Part::Extra, Part::ThisMachine, Part::Privileged] {
            json::filter(self.part(part), fields)
                .map_err(|e| log_error_errno!(e, "Failed to filter JSON identity data"))?;
        }
        Ok(())
    }

    fn strv_field(&mut self, part: Part, field: &str) -> Result<Vec<String>> {
        self.part(part)
            .get(field)
            .map_or(Ok(Vec::new()), json::variant_strv)
    }

    /// For all fields that a value is parsed for: an empty argument drops the field.
    fn parse_field<T: Into<Value>>(
        &mut self,
        part: Part,
        field: &str,
        arg: &str,
        parse: impl FnOnce(&str) -> Result<T>,
    ) -> Result {
        if arg.is_empty() {
            return self.drop_from_identity(&[field]);
        }
        let value = parse(arg)?;
        self.set(part, field, value)
    }

    fn parse_ssh_authorized_keys(&mut self, part: Part, field: &str, arg: &str) -> Result {
        if arg.is_empty() {
            return self.drop_from_identity(&[field]);
        }

        let mut add = Vec::new();
        if let Some(path) = arg.strip_prefix('@') {
            let mut f = BufReader::new(
                File::open(path).map_err(|e| log_error_errno!(e, "Failed to open '{path}'"))?,
            );
            while let Some(line) = read_line(&mut f, LONG_LINE_MAX)
                .map_err(|e| log_error_errno!(e, "Failed to read from '{path}'"))?
            {
                if !line.is_empty() && !line.starts_with('#') {
                    add.push(line);
                }
            }
        } else {
            if string_has_cc(arg, "") {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Authorized key contains control characters, refusing."
                ));
            }
            if arg.starts_with('#') {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Specified key is a comment?"
                ));
            }
            add.push(arg.to_owned());
        }

        let mut l = self
            .strv_field(part, field)
            .map_err(|e| log_error_errno!(e, "Failed to parse {field} list"))?;
        strv_extend_strv(&mut l, &add, true);
        self.set(part, field, json::strv(&l))
    }

    fn parse_string_field(&mut self, part: Part, field: &str, arg: &str) -> Result {
        self.parse_field(part, field, arg, |arg| Ok(arg.to_owned()))
    }

    fn parse_home_directory_field(&mut self, part: Part, field: &str, arg: &str) -> Result {
        let hd = parse_path_argument(arg, false)?.unwrap_or_default();
        if !hd.is_empty() && !valid_home(&hd) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Home directory '{hd}' not valid."
            ));
        }
        self.parse_string_field(part, field, &hd)
    }

    fn parse_realm_field(&mut self, part: Part, field: &str, arg: &str) -> Result {
        if !arg.is_empty() && !dns_name_is_valid(arg) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Realm '{arg}' is not a valid DNS domain."
            ));
        }
        self.parse_string_field(part, field, arg)
    }

    fn parse_path_field(&mut self, part: Part, field: &str, arg: &str) -> Result {
        let v = parse_path_argument(arg, false)?.unwrap_or_default();
        self.parse_string_field(part, field, &v)
    }

    fn parse_filename_field(&mut self, part: Part, field: &str, arg: &str) -> Result {
        if !arg.is_empty() && !filename_is_valid(arg) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Parameter for {field} field not a valid filename: {arg}"
            ));
        }
        self.parse_string_field(part, field, arg)
    }

    /// `string_is_safe()` refuses the empty string as well, so these fields cannot be dropped again. That is upstream's
    /// behaviour.
    fn parse_safe_string_field(&mut self, part: Part, field: &str, arg: &str) -> Result {
        if !string_is_safe(arg, StringSafeFlags::ALLOW_GLOBS) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Parameter for field {field} not valid: {arg}"
            ));
        }
        self.parse_string_field(part, field, arg)
    }

    fn parse_unsigned_field(&mut self, part: Part, field: &str, arg: &str) -> Result {
        self.parse_field(part, field, arg, |arg| {
            safe_atou(arg).map_err(failed_to_parse(field, arg))
        })
    }

    fn parse_u64_field(&mut self, part: Part, field: &str, arg: &str) -> Result {
        self.parse_field(part, field, arg, |arg| {
            safe_atou64(arg).map_err(failed_to_parse(field, arg))
        })
    }

    fn parse_size_field(&mut self, part: Part, field: &str, arg: &str) -> Result {
        self.parse_field(part, field, arg, |arg| {
            parse_size(arg, 1024).map_err(failed_to_parse(field, arg))
        })
    }

    fn parse_boolean_field(&mut self, part: Part, field: &str, arg: &str) -> Result {
        self.parse_field(part, field, arg, |arg| {
            parse_boolean(arg).map_err(|e| {
                log_error_errno_field!(e, "Failed to parse boolean parameter {field}: {arg}")
            })
        })
    }

    fn parse_mode_field(&mut self, part: Part, field: &str, arg: &str) -> Result {
        self.parse_field(part, field, arg, |arg| {
            let Ok(mode) = parse_mode(arg) else {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Access mode '{arg}' not valid."
                ));
            };
            Ok(mode)
        })
    }

    fn parse_timestamp_field(&mut self, part: Part, field: &str, arg: &str) -> Result {
        self.parse_field(part, field, arg, |arg| {
            parse_timestamp(arg).map_err(failed_to_parse(field, arg))
        })
    }

    fn parse_time_field(&mut self, part: Part, field: &str, arg: &str) -> Result {
        self.parse_field(part, field, arg, |arg| {
            parse_sec(arg).map_err(failed_to_parse(field, arg))
        })
    }

    fn parse_uid_field(&mut self, part: Part, field: &str, arg: &str) -> Result {
        self.parse_field(part, field, arg, |arg| {
            let uid = parse_uid(arg).inspect_err(|e| {
                log_error_errno_field!(e, "Failed to parse UID '{arg}'.");
            })?;
            let bad_range = if uid_is_system(uid) {
                "in system range"
            } else if uid_is_greeter(uid) {
                "in greeter range"
            } else if uid_is_dynamic(uid) {
                "in dynamic ragne"
            } else if uid == UID_NOBODY {
                "nobody UID"
            } else {
                return Ok(uid);
            };
            Err(log_error_synthetic!(
                Errno::EINVAL,
                "UID {uid} is {bad_range}, refusing."
            ))
        })
    }

    fn parse_nice_field(&mut self, part: Part, field: &str, arg: &str) -> Result {
        self.parse_field(part, field, arg, |arg| {
            parse_nice(arg).map_err(|e| log_error_errno!(e, "Failed to parse nice level '{arg}'"))
        })
    }

    fn parse_auto_resize_mode_field(&mut self, part: Part, field: &str, arg: &str) -> Result {
        self.parse_field(part, field, arg, |arg| {
            AutoResizeMode::from_string(arg)
                .map(AutoResizeMode::as_str)
                .ok_or_else(|| failed_to_parse(field, arg)(Errno::EINVAL))
        })
    }

    fn parse_rebalance_weight(&mut self, part: Part, field: &str, arg: &str) -> Result {
        if arg.is_empty() {
            return self.drop_from_identity(&[field]);
        }
        let u = if arg == "off" {
            REBALANCE_WEIGHT_OFF
        } else {
            let u = safe_atou64(arg).map_err(|e| {
                log_error_errno_field!(e, "Failed to parse rebalance weight parameter: {arg}")
            })?;
            if !(REBALANCE_WEIGHT_MIN..=REBALANCE_WEIGHT_MAX).contains(&u) {
                return Err(log_error_synthetic!(
                    Errno::ERANGE,
                    "Rebalancing weight out of valid range {REBALANCE_WEIGHT_MIN}{}{REBALANCE_WEIGHT_MAX}: {arg}",
                    glyph(Glyph::Ellipsis)
                ));
            }
            u
        };
        // It may also be in the section for this machine, which comes from --disk-size=.
        self.drop_from_identity(&[field])?;
        self.set(part, field, u)
    }

    fn parse_rlimit_field(&mut self, field: &str, arg: &str) -> Result {
        if arg.is_empty() {
            self.drop_from_identity(&[field])?;
            self.identity_filter_rlimits.clear();
            self.identity_extra_rlimits = Value::NULL;
            return Ok(());
        }

        let (s, value) = arg.split_once('=').ok_or_else(|| {
            log_error_synthetic!(
                Errno::EINVAL,
                "Can't parse resource limit assignment: {arg}"
            )
        })?;
        let limit = rlimit_from_string_harder(s).ok_or_else(|| {
            log_error_errno_field!(Errno::EINVAL, "Unknown resource limit type: {s}")
        })?;
        let rlimit_field = format!("RLIMIT_{}", rlimit_to_string(limit).unwrap_or(s));

        if value.is_empty() {
            json::filter(&mut self.identity_extra_rlimits, &[&rlimit_field])
                .map_err(|e| log_error_errno!(e, "Failed to filter JSON identity data"))?;
            self.identity_filter_rlimits.push(rlimit_field);
            return Ok(());
        }

        let rl = rlimit_parse(limit, value).map_err(|e| {
            log_error_errno_field!(e, "Failed to parse resource limit value: {value}")
        })?;
        let v = |l: libc::rlim_t| {
            if l == libc::RLIM_INFINITY {
                Value::NULL
            } else {
                l.into()
            }
        };
        let pair = Builder::new()
            .pair("cur", v(rl.rlim_cur))
            .pair("max", v(rl.rlim_max))
            .build();
        json::set_field(&mut self.identity_extra_rlimits, &rlimit_field, pair)
            .map_err(failed_to_set(&rlimit_field))
    }

    fn parse_disk_size_field(&mut self, part: Part, arg: &str) -> Result {
        self.disk_size = u64::MAX;
        self.disk_size_relative = u64::MAX;
        if arg.is_empty() {
            return self.drop_from_identity(&["diskSize", "diskSizeRelative", "rebalanceWeight"]);
        }

        if let Ok(permyriad) = parse_permyriad(arg) {
            // 100% is UINT32_MAX.
            self.disk_size_relative = uint32_scale_from_permyriad(permyriad).into();
            self.drop_from_identity(&["diskSize"])?;
            self.set(part, "diskSizeRelative", self.disk_size_relative)?;
        } else {
            self.disk_size = parse_disk_size(arg)?;
            self.drop_from_identity(&["diskSizeRelative"])?;
            self.set(part, "diskSize", self.disk_size)?;
        }
        // Whoever wants a certain size does not want it to be rebalanced.
        self.set(part, "rebalanceWeight", REBALANCE_WEIGHT_OFF)
    }

    fn parse_weight_field(&mut self, part: Part, field: &str, arg: &str) -> Result {
        self.parse_field(part, field, arg, |arg| {
            let u = safe_atou64(arg).map_err(failed_to_parse(field, arg))?;
            if !cgroup_weight_is_ok(u) {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Weight {u} is out of valid range for field {field}."
                ));
            }
            Ok(u)
        })
    }

    fn parse_environment_field(&mut self, part: Part, field: &str, arg: &str) -> Result {
        if arg.is_empty() {
            return self.drop_from_identity(&[field]);
        }
        let mut l = self
            .strv_field(part, field)
            .map_err(|e| log_error_errno!(e, "Failed to parse JSON environment field"))?;
        strv_env_replace_passthrough(&mut l, arg)
            .map_err(|e| log_error_errno!(e, "Cannot assign environment variable {arg}"))?;
        l.sort();
        self.set(part, field, json::strv(&l))
    }

    fn parse_language_field(&mut self, languages: &mut Vec<String>, arg: &str) -> Result {
        if arg.is_empty() {
            self.drop_from_identity(&["preferredLanguage", "additionalLanguages"])?;
            languages.clear();
            return Ok(());
        }
        let mut p = Some(arg);
        while let Some(word) = extract_first_word(&mut p, Some(",:"), ExtractFlags::empty())
            .map_err(|e| log_error_errno!(e, "Failed to parse locale list"))?
        {
            if !locale_is_valid(&word) {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Locale '{word}' is not valid."
                ));
            }
            if !locale_is_installed(&word).unwrap_or(false) {
                log_warning!("Locale '{word}' is not installed, accepting anyway.");
            }
            languages.push(word);
            strv_uniq(languages);
        }
        Ok(())
    }

    fn parse_group_field(&mut self, part: Part, field: &str, arg: &str) -> Result {
        if arg.is_empty() {
            return self.drop_from_identity(&[field]);
        }
        let mut p = Some(arg);
        while let Some(word) = extract_first_word(&mut p, Some(","), ExtractFlags::empty())
            .map_err(|e| log_error_errno!(e, "Failed to parse group list"))?
        {
            if !valid_user_group_name(&word, ValidUserFlags::empty()) {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Invalid group name {word}."
                ));
            }
            let mut list = self
                .strv_field(part, field)
                .map_err(|e| log_error_errno!(e, "Failed to parse group list"))?;
            list.push(word);
            strv_sort_uniq(&mut list);
            self.set(part, field, json::strv(&list))?;
        }
        Ok(())
    }

    fn parse_capability_set_field(
        &mut self,
        part: Part,
        set: fn(&mut Self) -> &mut u64,
        field: &str,
        arg: &str,
    ) -> Result {
        let complete = parse_capability_set(arg, CAP_MASK_UNSET, set(self))
            .map_err(|e| log_error_errno!(e, "Failed to parse capability string '{arg}'"))?;
        if !complete {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Invalid capabilities in capability string '{arg}'."
            ));
        }
        match *set(self) {
            CAP_MASK_UNSET => self.drop_from_identity(&[field]),
            set => self.set(part, field, json::strv(capability_set_to_strv(set))),
        }
    }

    fn parse_tmpfs_limit_field(
        &mut self,
        part: Part,
        field: &str,
        field_scale: &str,
        arg: &str,
    ) -> Result {
        if arg.is_empty() {
            return self.drop_from_identity(&[field, field_scale]);
        }
        if let Ok(permyriad) = parse_permyriad(arg) {
            self.set(part, field_scale, uint32_scale_from_permyriad(permyriad))?;
            return self.drop_from_identity(&[field]);
        }
        let u = parse_size(arg, 1024).map_err(|e| {
            log_error_errno_field!(e, "Failed to parse {field}/{field_scale} parameter: {arg}")
        })?;
        self.set(part, field, u)?;
        self.drop_from_identity(&[field_scale])
    }

    /// Returns false if the tokens were listed instead.
    fn parse_pkcs11_token_uri_field(&mut self, arg: &str) -> Result<bool> {
        if arg == "list" {
            return pkcs11_list_tokens().map(|()| false);
        }
        self.drop_from_identity(&["pkcs11TokenUri", "pkcs11EncryptedKey"])?;
        match arg {
            "" => self.pkcs11_token_uri.clear(),
            "auto" => self.pkcs11_token_uri.push(pkcs11_find_token_auto()?),
            _ if !pkcs11_uri_valid(arg) => {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Not a valid PKCS#11 URI: {arg}"
                ));
            }
            _ => self.pkcs11_token_uri.push(arg.into()),
        }
        strv_uniq(&mut self.pkcs11_token_uri);
        Ok(true)
    }

    /// Returns false if the devices were listed instead.
    fn parse_fido2_device_field(&mut self, arg: &str) -> Result<bool> {
        if arg == "list" {
            return fido2_list_devices().map(|()| false);
        }
        self.drop_from_identity(&["fido2HmacCredential", "fido2HmacSalt"])?;
        match arg {
            "" => self.fido2_device.clear(),
            "auto" => self.fido2_device.push(fido2_find_device_auto()?),
            _ => self.fido2_device.push(arg.into()),
        }
        strv_uniq(&mut self.fido2_device);
        Ok(true)
    }

    /// `[FILENAME=]PATH` for --blob=, or the path for the well-known file `name`.
    fn parse_blob(&mut self, name: &str, arg: &str) -> Result {
        let (filename, path) = if name != "blob" {
            (name, parse_path_argument(arg, false)?)
        } else if arg.is_empty() {
            // This gets rid of everything, including the blob directory that exists.
            self.blob_files.clear();
            self.blob_dir = None;
            self.blob_clear = true;
            return Ok(());
        } else if let Some((filename, path)) = arg.rsplit_once('=') {
            if filename.is_empty() {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Can't parse blob file assignment: {arg}"
                ));
            }
            if !suitable_blob_filename(filename) {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Invalid blob filename: {filename}"
                ));
            }
            (filename, parse_path_argument(path, false)?)
        } else {
            self.blob_dir = parse_path_argument(arg, false)?;
            return Ok(());
        };

        let fd = match &path {
            Some(path) => {
                let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
                let fd = xopenat(AT_FDCWD, path, flags)
                    .map_err(|e| log_error_errno!(e, "Failed to open {path}"))?;
                if fd_verify_regular(fd.as_fd()).is_err() {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Provided blob is not a regular file: {path}"
                    ));
                }
                Some(fd)
            }
            // The file is to be deleted.
            None => None,
        };
        if let Some(old) = self.blob_files.get(filename) {
            if old.is_none() && fd.is_none() {
                return Ok(());
            }
            return Err(log_error_errno!(
                Errno::EEXIST,
                "Failed to map {} to {filename} in blob directory",
                path.as_deref().unwrap_or("(null)")
            ));
        }
        self.blob_files.insert(filename.into(), fd);
        Ok(())
    }
}

/// `None` if there is nothing left to do.
#[expect(
    clippy::too_many_lines,
    reason = "one arm per option, as in upstream's function"
)]
pub fn parse_argv(
    argv: Vec<OsString>,
    destination: String,
) -> Result<Option<(Context, Vec<String>)>> {
    use Part::{Extra, Privileged, ThisMachine};

    let mut c = Context::new(destination);
    let mut languages = Vec::new();
    // Where the properties that follow go, instead of where each belongs.
    let mut match_identity: Option<Part> = None;

    // One day this may become an option, but not everything knows about it yet.
    match getenv_bool("SYSTEMD_HOME_DRY_RUN") {
        Ok(b) => c.dry_run = b,
        Err(Errno::ENXIO) => {}
        Err(e) => {
            log_debug_errno!(e, "Unable to parse $SYSTEMD_HOME_DRY_RUN, ignoring");
        }
    }

    let mut opts = CLI.option_parser(argv);
    while let Some(name) = opts.option_parse()? {
        let arg = opts.optional_arg().unwrap_or("");
        let extra = match_identity.unwrap_or(Extra);
        let this_machine = match_identity.unwrap_or(ThisMachine);
        let boolean = |optname: &str| parse_boolean_argument(optname, Some(arg));

        match name {
            "help" => return CLI.command_print_help(Some(c.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "offline" => c.offline = true,
            "host" => {
                c.transport = BusTransport::Remote;
                c.host = Some(arg.into());
            }
            "machine" => {
                c.host = Some(parse_machine_argument(arg)?);
                c.transport = BusTransport::Machine;
            }
            "identity" => c.identity = Some(arg.into()),
            "json" => match parse_json_argument(arg)? {
                Some(flags) => c.json_format_flags = flags,
                None => return Ok(None),
            },
            "j" => c.json_format_flags = FormatFlags::PRETTY_AUTO | FormatFlags::COLOR_AUTO,
            "export-format" => {
                if arg == "help" {
                    for f in ExportFormat::ALL {
                        println!("{f}");
                    }
                    return Ok(None);
                }
                c.export_format = ExportFormat::from_string(arg).ok_or_else(|| {
                    log_error_errno_field!(Errno::EINVAL, "Invalid export format: {arg}")
                })?;
            }
            "E" => {
                c.export_format = match c.export_format {
                    ExportFormat::Full => ExportFormat::Stripped,
                    ExportFormat::Stripped => ExportFormat::Minimal,
                    ExportFormat::Minimal => {
                        return Err(log_error_synthetic!(
                            Errno::EINVAL,
                            "Specifying -E more than twice is not supported."
                        ));
                    }
                };
                c.json_format_flags -= FormatFlags::OFF;
                if c.json_format_flags.is_empty() {
                    c.json_format_flags = FormatFlags::PRETTY_AUTO | FormatFlags::COLOR_AUTO;
                }
            }
            "key-name" => {
                if !arg.is_empty() && !filename_is_valid(arg) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Parameter for --key-name= not a valid filename: {arg}"
                    ));
                }
                c.key_name = (!arg.is_empty()).then(|| arg.into());
            }
            "seize" => c.seize = boolean("--seize=")?,
            "prompt-new-user" => c.prompt_new_user = true,
            "prompt-groups" => c.prompt_groups = boolean("--prompt-groups=")?,
            "prompt-shell" => c.prompt_shell = boolean("--prompt-shell=")?,
            "chrome" => c.chrome = boolean("--chrome=")?,
            "mute-console" => c.mute_console = boolean("--mute-console=")?,
            "no-pager" => c.pager_flags |= PagerFlags::DISABLE,
            "no-legend" => c.legend = false,
            "no-ask-password" => c.ask_password = false,

            "real-name" | "comment" => {
                if !arg.is_empty() && !valid_gecos(arg) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Invalid GECOS field '{arg}'."
                    ));
                }
                c.parse_string_field(extra, "realName", arg)?;
            }
            "realm" => c.parse_realm_field(Extra, "realm", arg)?,
            "alias" => c.parse_group_field(Extra, "aliases", arg)?,
            "email-address" => c.parse_string_field(extra, "emailAddress", arg)?,
            "location" => c.parse_string_field(extra, "location", arg)?,
            "birth-date" => {
                if !arg.is_empty() {
                    parse_birth_date(arg).map_err(|e| {
                        log_error_errno_field!(e, "Invalid birth date (expected YYYY-MM-DD): {arg}")
                    })?;
                }
                c.parse_string_field(Extra, "birthDate", arg)?;
            }
            "icon-name" => c.parse_string_field(extra, "iconName", arg)?,
            "home-dir" => c.parse_home_directory_field(Extra, "homeDirectory", arg)?,
            "uid" => c.parse_uid_field(Extra, "uid", arg)?,
            "member-of" | "groups" => c.parse_group_field(extra, "memberOf", arg)?,
            "capability-bounding-set" => c.parse_capability_set_field(
                extra,
                |c| &mut c.capability_bounding_set,
                "capabilityBoundingSet",
                arg,
            )?,
            "capability-ambient-set" => c.parse_capability_set_field(
                extra,
                |c| &mut c.capability_ambient_set,
                "capabilityAmbientSet",
                arg,
            )?,
            "access-mode" => c.parse_mode_field(Extra, "accessMode", arg)?,
            "umask" => c.parse_mode_field(extra, "umask", arg)?,
            "skel" => c.parse_path_field(this_machine, "skeletonDirectory", arg)?,
            "shell" => {
                if !arg.is_empty() && !valid_shell(arg) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Shell '{arg}' not valid."
                    ));
                }
                c.parse_string_field(extra, "shell", arg)?;
            }
            "setenv" => c.parse_environment_field(extra, "environment", arg)?,
            "timezone" => {
                if !arg.is_empty() && !timezone_is_valid(arg) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Timezone '{arg}' is not valid."
                    ));
                }
                c.parse_string_field(extra, "timeZone", arg)?;
            }
            "language" => c.parse_language_field(&mut languages, arg)?,
            "default-area" => c.parse_filename_field(extra, "defaultArea", arg)?,

            "ssh-authorized-keys" => {
                c.parse_ssh_authorized_keys(Privileged, "sshAuthorizedKeys", arg)?;
            }
            "pkcs11-token-uri" => {
                if !c.parse_pkcs11_token_uri_field(arg)? {
                    return Ok(None);
                }
            }
            "fido2-device" => {
                if !c.parse_fido2_device_field(arg)? {
                    return Ok(None);
                }
            }
            "fido2-with-client-pin" => {
                let b = boolean("--fido2-with-client-pin=")?;
                c.fido2_lock_with.set(Fido2EnrollFlags::PIN, b);
            }
            "fido2-with-user-presence" => {
                let b = boolean("--fido2-with-user-presence=")?;
                c.fido2_lock_with.set(Fido2EnrollFlags::UP, b);
            }
            "fido2-with-user-verification" => {
                let b = boolean("--fido2-with-user-verification=")?;
                c.fido2_lock_with.set(Fido2EnrollFlags::UV, b);
            }
            "recovery-key" => {
                c.recovery_key = parse_boolean(arg).map_err(|e| {
                    log_error_errno_field!(e, "Failed to parse --recovery-key= argument: {arg}")
                })?;
                c.drop_from_identity(&["recoveryKey", "recoveryKeyType"])?;
            }
            "recovery-key-file" => c.recovery_key_file = parse_path_argument(arg, false)?,

            "blob" | "avatar" | "login-background" => c.parse_blob(name, arg)?,

            "locked" => c.parse_boolean_field(extra, "locked", arg)?,
            "not-before" => c.parse_timestamp_field(extra, "notBeforeUSec", arg)?,
            "not-after" | "expiredate" | "e" => {
                c.parse_timestamp_field(extra, "notAfterUSec", arg)?;
            }
            "rate-limit-interval" => c.parse_time_field(extra, "rateLimitIntervalUSec", arg)?,
            "rate-limit-burst" => c.parse_unsigned_field(extra, "rateLimitBurst", arg)?,

            "password-hint" => {
                c.parse_string_field(Privileged, "passwordHint", arg)?;
                erase_argument(arg);
            }
            "enforce-password-policy" => {
                c.parse_boolean_field(extra, "enforcePasswordPolicy", arg)?;
            }
            "P" => c.set(Extra, "enforcePasswordPolicy", false)?,
            "password-change-now" => c.parse_boolean_field(extra, "passwordChangeNow", arg)?,
            "password-change-min" => c.parse_time_field(extra, "passwordChangeMinUSec", arg)?,
            "password-change-max" => c.parse_time_field(extra, "passwordChangeMaxUSec", arg)?,
            "password-change-warn" => c.parse_time_field(extra, "passwordChangeWarnUSec", arg)?,
            "password-change-inactive" => {
                c.parse_time_field(extra, "passwordChangeInactiveUSec", arg)?;
            }

            "disk-size" => c.parse_disk_size_field(this_machine, arg)?,
            "nice" => c.parse_nice_field(extra, "niceLevel", arg)?,
            "rlimit" => c.parse_rlimit_field("resourceLimits", arg)?,
            "tasks-max" => c.parse_u64_field(extra, "tasksMax", arg)?,
            "memory-high" => c.parse_size_field(this_machine, "memoryHigh", arg)?,
            "memory-max" => c.parse_size_field(this_machine, "memoryMax", arg)?,
            "cpu-weight" => c.parse_weight_field(extra, "cpuWeight", arg)?,
            "io-weight" => c.parse_weight_field(extra, "ioWeight", arg)?,
            "tmp-limit" => c.parse_tmpfs_limit_field(extra, "tmpLimit", "tmpLimitScale", arg)?,
            "dev-shm-limit" => {
                c.parse_tmpfs_limit_field(extra, "devShmLimit", "devShmLimitScale", arg)?;
            }

            "storage" => c.parse_safe_string_field(this_machine, "storage", arg)?,
            "image-path" => c.parse_path_field(this_machine, "imagePath", arg)?,
            "drop-caches" => c.parse_boolean_field(extra, "dropCaches", arg)?,

            "fs-type" => c.parse_safe_string_field(this_machine, "fileSystemType", arg)?,
            "luks-discard" => c.parse_boolean_field(extra, "luksDiscard", arg)?,
            "luks-offline-discard" => c.parse_boolean_field(extra, "luksOfflineDiscard", arg)?,
            "luks-cipher" => c.parse_safe_string_field(extra, "luksCipher", arg)?,
            "luks-cipher-mode" => c.parse_safe_string_field(extra, "luksCipherMode", arg)?,
            "luks-volume-key-size" => c.parse_unsigned_field(extra, "luksVolumeKeySize", arg)?,
            "luks-pbkdf-type" => c.parse_safe_string_field(extra, "luksPbkdfType", arg)?,
            "luks-pbkdf-hash-algorithm" => {
                c.parse_safe_string_field(extra, "luksPbkdfHashAlgorithm", arg)?;
            }
            "luks-pbkdf-time-cost" => c.parse_time_field(extra, "luksPbkdfTimeCostUSec", arg)?,
            "luks-pbkdf-memory-cost" => {
                c.parse_size_field(this_machine, "luksPbkdfMemoryCost", arg)?;
            }
            "luks-pbkdf-parallel-threads" => {
                c.parse_unsigned_field(extra, "luksPbkdfParallelThreads", arg)?;
            }
            "luks-sector-size" => {
                c.parse_field(extra, "luksSectorSize", arg, parse_sector_size)?;
            }
            "luks-extra-mount-options" => {
                c.parse_string_field(extra, "luksExtraMountOptions", arg)?;
            }
            "luks-pbkdf-force-iterations" => {
                c.parse_unsigned_field(extra, "luksPbkdfForceIterations", arg)?;
            }
            "auto-resize-mode" => c.parse_auto_resize_mode_field(extra, "autoResizeMode", arg)?,
            "rebalance-weight" => c.parse_rebalance_weight(extra, "rebalanceWeight", arg)?,

            "nosuid" => c.parse_boolean_field(extra, "mountNoSuid", arg)?,
            "nodev" => c.parse_boolean_field(extra, "mountNoDevices", arg)?,
            "noexec" => c.parse_boolean_field(extra, "mountNoExecute", arg)?,

            "cifs-domain" => c.parse_string_field(extra, "cifsDomain", arg)?,
            "cifs-user-name" => c.parse_string_field(extra, "cifsUserName", arg)?,
            "cifs-service" => {
                if !arg.is_empty() {
                    parse_cifs_service(arg).map_err(|e| {
                        log_error_errno_field!(e, "Failed to validate CIFS service name: {arg}")
                    })?;
                }
                c.parse_string_field(extra, "cifsService", arg)?;
            }
            "cifs-extra-mount-options" => {
                c.parse_string_field(extra, "cifsExtraMountOptions", arg)?;
            }

            "stop-delay" => c.parse_time_field(extra, "stopDelayUSec", arg)?,
            "kill-processes" => c.parse_boolean_field(extra, "killProcesses", arg)?,
            "auto-login" => c.parse_boolean_field(extra, "autoLogin", arg)?,
            "session-launcher" => c.parse_string_field(extra, "preferredSessionLauncher", arg)?,
            "session-type" => c.parse_string_field(extra, "preferredSessionType", arg)?,

            "fido2-credential-algorithm" => {
                c.fido2_cred_alg = parse_fido2_algorithm(arg).map_err(|e| {
                    log_error_errno_field!(e, "Failed to parse COSE algorithm: {arg}")
                })?;
            }
            "match" => {
                match_identity = match arg {
                    "any" => Some(Extra),
                    "this" => Some(ThisMachine),
                    "other" => Some(Part::OtherMachines),
                    "auto" => None,
                    _ => {
                        return Err(log_error_synthetic!(
                            Errno::EINVAL,
                            "--machine= argument not understood. Refusing."
                        ));
                    }
                };
            }
            "A" => match_identity = Some(Extra),
            "T" => match_identity = Some(ThisMachine),
            "N" => match_identity = Some(Part::OtherMachines),
            "introspect-cli" => return CLI.introspect_cli(c.json_format_flags).map(|_| None),
            _ => {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Unhandled option '{name}'."
                ));
            }
        }
    }

    if let Some((preferred, additional)) = languages.split_first() {
        json::set_field(
            &mut c.identity_extra,
            "preferredLanguage",
            preferred.as_str().into(),
        )
        .map_err(|e| log_error_errno!(e, "Failed to update preferred language"))?;
        if additional.is_empty() {
            c.drop_from_identity(&["additionalLanguages"])?;
        } else {
            json::set_field(
                &mut c.identity_extra,
                "additionalLanguages",
                json::strv(additional),
            )
            .map_err(|e| log_error_errno!(e, "Failed to update additional language list"))?;
        }
    }

    if c.recovery_key_file.is_some() && !c.recovery_key {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--recovery-key-file= requires --recovery-key=yes."
        ));
    }
    Ok(Some((c, opts.args())))
}
