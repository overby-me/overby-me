//! systemd-import-generator: `src/import/import-generator.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::io::Write;
use std::process::ExitCode;

use sd_basic::creds_util::read_credential_with_decryption;
use sd_basic::efivars::{efi_get_variable_string, efi_loader_variable};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fileio::read_stripped_line;
use sd_basic::initrd_util::in_initrd;
use sd_basic::log::LOG_WARNING;
use sd_basic::os_util::{ImageClass, image_name_is_valid};
use sd_basic::parse_util::parse_boolean;
use sd_basic::path_util::path_join;
use sd_basic::proc_cmdline::{
    ProcCmdlineFlags, proc_cmdline_key_streq, proc_cmdline_parse, proc_cmdline_value_missing,
};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::specifier::specifier_escape;
use sd_basic::unit_name::unit_name_from_path_instance;
use sd_basic::web_util::{file_url_is_valid, http_url_is_valid};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_full_errno_field, log_info, log_warning_errno,
};
use sd_machine_shared::discover_image::image_root_pick;
use sd_shared::generator::{generator_add_symlink, generator_open_unit_file, generator_setup};
use sd_shared::import_util::{
    ImportType, ImportVerify, import_url_change_last_component, import_url_last_component,
    raw_strip_suffixes, tar_strip_suffixes,
};
use sd_shared::main_func::main_function;
use sd_shared::{log_error_synthetic, unit_write};
use sd_varlink::json::{self, Builder, FormatFlags, Value};

const LINE_MAX: usize = 2048;

struct Transfer {
    class: ImageClass,
    /// Whether it is a tar archive, otherwise it is a raw image.
    tar: bool,
    local: String,
    remote: String,
    image_root: String,
    blockdev: bool,
    json: Value,
}

struct PullOptions {
    kind: Option<ImportType>,
    class: Option<ImageClass>,
    verify: ImportVerify,
    ro: bool,
    blockdev: bool,
    bootorigin: bool,
    runtime: bool,
}

fn parse_pull_options(options: &str) -> Result<PullOptions> {
    let mut p = PullOptions {
        kind: None,
        class: None,
        verify: ImportVerify::Signature,
        ro: false,
        blockdev: false,
        bootorigin: false,
        runtime: in_initrd(),
    };
    let mut o = Some(options);
    while let Some(opt) =
        extract_first_word(&mut o, Some(","), ExtractFlags::DONT_COALESCE_SEPARATORS).map_err(
            |e| {
                log_error_errno!(
                    e,
                    "Failed to extract option from pull option expression '{options}'"
                )
            },
        )?
    {
        match opt.as_str() {
            "ro" => p.ro = true,
            "rw" => p.ro = false,
            "blockdev" => p.blockdev = true,
            "bootorigin" => p.bootorigin = true,
            opt => {
                if let Some(suffix) = opt.strip_prefix("runtime=") {
                    match parse_boolean(suffix) {
                        Ok(b) => p.runtime = b,
                        Err(e) => {
                            log_full_errno_field!(
                                LOG_WARNING,
                                e,
                                "Unknown runtime= parameter, ignoring: {suffix}"
                            );
                        }
                    }
                } else if let Some(suffix) = opt.strip_prefix("verify=") {
                    match ImportVerify::from_string(suffix) {
                        Some(w) => p.verify = w,
                        None => {
                            sd_basic::log_warning_errno_field!(
                                Errno::EINVAL,
                                "Unknown verification mode, ignoring: {suffix}"
                            );
                        }
                    }
                } else if let Some(c) = ImageClass::from_string(opt) {
                    p.class = Some(c);
                } else if let Some(t) = ImportType::from_string(opt) {
                    p.kind = Some(t);
                } else {
                    sd_basic::log_warning_errno_field!(
                        Errno::EINVAL,
                        "Unknown pull option, ignoring: {opt}"
                    );
                }
            }
        }
    }
    Ok(p)
}

/// The URL relative to where the firmware has loaded us from. `None` if it was not the network.
fn boot_origin_url(remote: &str) -> Result<Option<String>> {
    let stub_url = match efi_get_variable_string(&efi_loader_variable("StubDeviceURL")) {
        Err(Errno::ENOENT) => {
            log_debug!(
                "Option 'bootorigin' specified, but StubDeviceURL EFI variable not set, not scheduling import job for '{remote}'."
            );
            return Ok(None);
        }
        r => r.map_err(|e| log_error_errno!(e, "Failed to read 'StubDeviceURL' EFI variable"))?,
    };
    if !http_url_is_valid(&stub_url) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Value of 'StubDeviceURL' is not a valid URL, refusing: {stub_url}"
        ));
    }
    let result = import_url_change_last_component(&stub_url, Some(remote))
        .map_err(|e| log_error_errno!(e, "Failed to replace last component of URL '{stub_url}'"))?;
    log_info!(
        "URL reported by StubDeviceURL is '{stub_url}', derived download URL '{result}' from it."
    );
    Ok(Some(result))
}

/// `OPTIONS:LOCAL:REMOTE`. `None` if there is nothing to download.
fn parse_pull_expression(v: &str) -> Result<Option<Transfer>> {
    let invalid = |message: String| Err(log_error_synthetic!(Errno::EINVAL, "{message}"));

    let mut p = Some(v);
    let mut next = |what: &str| {
        extract_first_word(&mut p, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS)
            .map_err(|e| log_error_errno!(e, "Failed to extract {what} from pull expression '{v}'"))
    };
    let Some(options) = next("option string")? else {
        return invalid(format!("No option string in pull expression '{v}'."));
    };
    let Some(local) = next("local name")? else {
        return invalid(format!("No local string in pull expression '{v}'."));
    };
    let mut remote = match p {
        Some(remote) if !remote.is_empty() => remote.to_owned(),
        _ => return invalid(format!("No remote string in pull expression '{v}'.")),
    };

    let local = Some(local).filter(|l| !l.is_empty());
    if let Some(local) = &local
        && !image_name_is_valid(local)
    {
        return invalid(format!("Not a valid image name, refusing: {local}"));
    }

    let options = parse_pull_options(&options)?;

    if options.bootorigin {
        remote = match boot_origin_url(&remote)? {
            Some(url) => url,
            None => return Ok(None),
        };
    }

    if !http_url_is_valid(&remote) && !file_url_is_valid(&remote) {
        return invalid(format!("Not a valid URL, refusing: {remote}"));
    }
    // Upstream crashes if the type is oci.
    let tar = match options.kind {
        Some(ImportType::Raw) => false,
        Some(ImportType::Tar) => true,
        Some(ImportType::Oci) | None => {
            return invalid(format!(
                "No image type (raw, tar) specified in pull expression, refusing: {v}"
            ));
        }
    };
    let kind = if tar {
        ImportType::Tar
    } else {
        ImportType::Raw
    };
    let Some(class) = options.class else {
        return invalid(format!(
            "No image class (machine, portable, sysext, confext) specified in pull expression, refusing: {v}"
        ));
    };

    let local = match local {
        Some(local) => local,
        None => {
            let c = import_url_last_component(&remote).map_err(|e| {
                log_error_errno!(e, "Failed to generate local name from URL '{remote}'")
            })?;
            let local = if tar {
                tar_strip_suffixes(&c).map_err(|e| {
                    log_error_errno!(e, "Failed to strip suffix from URL '{remote}'")
                })?
            } else {
                raw_strip_suffixes(&c)
            };
            log_info!("Saving downloaded file under local name '{local}'.");
            local
        }
    };

    if options.blockdev && tar {
        return invalid(format!(
            "Option 'blockdev' only available for raw images, refusing: {v}"
        ));
    }

    let image_root = image_root_pick(RuntimeScope::System, class, options.runtime)
        .map_err(|e| log_error_errno!(e, "Failed to pick image root"))?;

    let json = Builder::new()
        .string("remote", remote.as_str())
        .string("local", local.as_str())
        .enumeration("class", class.as_str())
        .enumeration("type", kind.as_str())
        .boolean("readOnly", options.ro)
        .enumeration("verify", options.verify.as_str())
        .string("imageRoot", image_root.as_str())
        .build();
    Ok(Some(Transfer {
        class,
        tar,
        local,
        remote,
        image_root,
        blockdev: options.blockdev,
        json,
    }))
}

#[derive(Default)]
struct Args {
    success_action: Option<String>,
    failure_action: Option<String>,
    transfers: Vec<Transfer>,
}

impl Args {
    fn parse_proc_cmdline_item(&mut self, key: &str, value: Option<&str>) {
        let is = |name| proc_cmdline_key_streq(key, name);
        let pull = is("systemd.pull");
        let success = is("systemd.pull.success_action");
        if !(pull || success || is("systemd.pull.failure_action"))
            || proc_cmdline_value_missing(key, value)
        {
            return;
        }
        let value = value.unwrap_or_default();
        if pull {
            match parse_pull_expression(value) {
                Ok(t) => self.transfers.extend(t),
                Err(e) => {
                    log_full_errno_field!(
                        LOG_WARNING,
                        e,
                        "Failed to parse {key} expression, ignoring: {value}"
                    );
                }
            }
        } else if success {
            self.success_action = Some(value.to_owned());
        } else {
            self.failure_action = Some(value.to_owned());
        }
    }

    fn parse_credentials(&mut self) {
        let Ok(Some(b)) = read_credential_with_decryption("import.pull") else {
            return;
        };
        let mut f = b.as_slice();
        loop {
            let item = match read_stripped_line(&mut f, LINE_MAX) {
                Ok(Some(item)) => item,
                Ok(None) => break,
                Err(e) => {
                    log_error_errno!(e, "Failed to parse credential 'import.pull'");
                    break;
                }
            };
            if item.starts_with('#') {
                continue;
            }
            match parse_pull_expression(&item) {
                Ok(t) => self.transfers.extend(t),
                Err(e) => {
                    log_full_errno_field!(
                        LOG_WARNING,
                        e,
                        "Failed to parse expression, ignoring: {item}"
                    );
                }
            }
        }
    }

    fn transfer_generate(&self, dest: &str, t: &Transfer) -> Result {
        let local_path = if t.tar {
            path_join(&[&t.image_root, &t.local])
        } else {
            format!("{}/{}.raw", t.image_root, t.local)
        };

        // A name that others can have dependencies on.
        let service = unit_name_from_path_instance("systemd-import", &local_path, ".service")
            .map_err(|e| {
                log_error_errno!(e, "Failed to build import unit name from '{local_path}'")
            })?;

        let mut f = generator_open_unit_file(dest, None, &service)?;
        unit_write!(
            &mut f,
            "[Unit]\n\
             Description=Download of {}\n\
             Documentation=man:systemd-import-generator(8)\n\
             SourcePath=/proc/cmdline\n\
             Requires=systemd-importd.socket\n\
             After=imports-pre.target systemd-importd.socket\n\
             Conflicts=shutdown.target\n\
             Before=imports.target shutdown.target\n\
             DefaultDependencies=no\n",
            t.remote
        );
        if let Some(action) = &self.success_action {
            unit_write!(&mut f, "SuccessAction={action}\n");
        }
        if let Some(action) = &self.failure_action {
            unit_write!(&mut f, "FailureAction={action}\n");
        }
        if matches!(t.class, ImageClass::Sysext | ImageClass::Confext) {
            unit_write!(
                &mut f,
                "Before=systemd-{}{}.service\n",
                t.class,
                if in_initrd() { "-initrd" } else { "" }
            );
        }
        if !file_url_is_valid(&t.remote) {
            unit_write!(
                &mut f,
                "Wants=network-online.target\nAfter=network-online.target\n"
            );
        }

        let loop_service = if t.blockdev {
            let s = unit_name_from_path_instance("systemd-loop", &local_path, ".service").map_err(
                |e| {
                    log_error_errno!(
                        e,
                        "Failed to build systemd-loop@.service instance name from path '{local_path}'"
                    )
                },
            )?;
            unit_write!(&mut f, "Before={s}\n");
            Some(s)
        } else {
            None
        };

        unit_write!(&mut f, "\n[Service]\nType=oneshot\nNotifyAccess=main\n");
        let formatted = json::format(&t.json, FormatFlags::empty())
            .map_err(|e| log_error_errno!(e, "Failed to format import JSON data"))?;
        unit_write!(
            &mut f,
            "ExecStart=:varlinkctl call -q --more --timeout=infinity /run/systemd/io.systemd.Import io.systemd.Import.Pull '{}'\n",
            specifier_escape(&formatted)
        );
        f.flush()
            .map_err(|e| log_error_errno!(e, "Failed to write unit {service}"))?;

        generator_add_symlink(dest, "imports.target", "wants", &service)?;
        if let Some(loop_service) = loop_service {
            generator_add_symlink(dest, "imports.target", "wants", &loop_service)?;
        }
        Ok(())
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "main_function() takes a function of this type"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    let dest = generator_setup(&argv)?.dest;

    let mut args = Args::default();
    let parsed = proc_cmdline_parse(
        |key, value| {
            args.parse_proc_cmdline_item(key, value);
            Ok(())
        },
        ProcCmdlineFlags::RD_STRICT | ProcCmdlineFlags::STRIP_RD_PREFIX,
    );
    if let Err(e) = parsed {
        log_warning_errno!(e, "Failed to parse kernel command line, ignoring");
    }
    args.parse_credentials();

    let mut r = Ok(0);
    for t in &args.transfers {
        if let Err(e) = args.transfer_generate(&dest, t) {
            r = r.and(Err(e));
        }
    }
    r
}

fn main() -> ExitCode {
    main_function(run)
}
