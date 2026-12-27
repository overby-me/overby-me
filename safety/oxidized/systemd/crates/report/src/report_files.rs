//! systemd-report-files: `src/report/report-files.c` and `report-files-server.c`

sd_basic::link_shared_library!();

mod varlink_service;

use std::ffi::OsString;
use std::os::fd::AsFd;
use std::process::ExitCode;

use nix::fcntl::OFlag;
use nix::sys::stat::fstat;
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::fd_util::fd_reopen;
use sd_basic::fileio::{ReadFullFileFlags, read_full_file_full};
use sd_basic::path_util::{path_extract_filename, path_join};
use sd_basic::stat_util::stat_may_be_dev_null;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_warning, log_warning_errno};
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::metrics::{
    MetricFamilyOf, MetricFamilyType, metric_build_send, metrics_method_describe,
    metrics_method_list,
};
use sd_shared::verbs::{Cli, CommandDescription, command};
use sd_varlink::interfaces::varlink_io_systemd_metrics::VL_INTERFACE_IO_SYSTEMD_METRICS;
use sd_varlink::json::Value;
use sd_varlink::sd_varlink_idl::varlink_idl_field_name_is_valid;
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{Link, MethodFlags, Server, ServerFlags};

const REPORT_FILES_MAX: usize = 1024;
const REPORT_FILE_SIZE_MAX: usize = 4 * 1024 * 1024;
const PREFIX: &str = "io.systemd.Files.";

const REPORT_FILES_DIRS: &[&str] = &[
    "/etc/systemd/report.files",
    "/run/systemd/report.files",
    "/var/lib/systemd/report.files",
    "/usr/local/lib/systemd/report.files",
    "/usr/lib/systemd/report.files",
];

static CLI: Cli<()> = Cli {
    items: &[command(CommandDescription {
        names: &["systemd-report-files"],
        abstract_: "Report the contents of files as system report metrics.",
        man_pages: &["systemd-report-files@.service(8)"],
        ..CommandDescription::EMPTY
    })],
    options: varlink_service::OPTIONS,
};

type Family<'a> = MetricFamilyOf<'a, (), ()>;

/// The file in the first directory that has one, with its path. `None` if it is masked or cannot be used.
fn find_file(name: &str, field: &str) -> Option<(String, Vec<u8>)> {
    for d in REPORT_FILES_DIRS {
        let path = path_join(&[d, field]);
        // Symlinks may lead out of the directories.
        let (resolved, pfd) = match chase(&path, None, ChaseFlags::empty()).map(|c| (c.path, c.fd))
        {
            Ok((resolved, Some(pfd))) => (resolved, pfd),
            Ok((_, None)) | Err(Errno::ENOENT) => continue,
            Err(e) => {
                log_warning_errno!(e, "Failed to resolve '{path}', ignoring");
                continue;
            }
        };
        let st = match fstat(&pfd) {
            Ok(st) => st,
            Err(e) => {
                log_warning_errno!(e, "Failed to stat '{path}', ignoring");
                continue;
            }
        };
        if stat_may_be_dev_null(&st) {
            log_debug!("File for metric '{name}' is masked, skipping.");
            return None;
        }
        if st.st_mode & libc::S_IFMT != libc::S_IFREG {
            continue;
        }
        let fd = match fd_reopen(pfd.as_fd(), OFlag::O_RDONLY | OFlag::O_CLOEXEC) {
            Ok(fd) => fd,
            Err(e) => {
                log_warning_errno!(e, "Failed to open '{path}', ignoring");
                continue;
            }
        };
        let flags = ReadFullFileFlags::FAIL_WHEN_LARGER;
        return match read_full_file_full(
            fd.as_fd(),
            "",
            None,
            Some(REPORT_FILE_SIZE_MAX),
            flags,
            None,
        ) {
            Ok(buf) => Some((resolved, buf)),
            Err(e) => {
                log_warning_errno!(e, "Failed to read '{path}', skipping");
                None
            }
        };
    }
    log_debug!("File for metric '{name}' unavailable, skipping.");
    None
}

fn file_metric_generate(mf: &Family<'_>, link: &Link<()>, _: &mut ()) -> Result {
    let field = mf.name.strip_prefix(PREFIX).unwrap_or(mf.name);
    let Some((path, buf)) = find_file(mf.name, field) else {
        return Ok(());
    };
    match String::from_utf8(buf) {
        Ok(text) if !text.contains('\0') => metric_build_send(mf, link, Some(&path), text, None),
        _ => {
            log_debug!(
                "File for metric '{}' is not valid UTF-8 text, skipping.",
                mf.name
            );
            Ok(())
        }
    }
}

struct FileMetric {
    name: String,
    description: String,
}

fn build_file_metrics() -> Result<Vec<FileMetric>> {
    let flags = ConfFilesFlags::REGULAR | ConfFilesFlags::FILTER_MASKED_BY_SYMLINK;
    let files = conf_files_list_strv(None, None, flags, REPORT_FILES_DIRS)
        .map_err(|e| log_error_errno!(e, "Failed to enumerate report files"))?;
    let mut families = Vec::new();
    for f in files {
        let base = path_extract_filename(&f)
            .map_err(|e| log_error_errno!(e, "Failed to extract file name from '{f}'"))?;
        if !varlink_idl_field_name_is_valid(&base) {
            log_debug!("Report file '{f}' does not have a valid metric field name, skipping.");
            continue;
        }
        if families.len() >= REPORT_FILES_MAX {
            log_warning!(
                "More than {REPORT_FILES_MAX} report files found, not reporting the rest."
            );
            break;
        }
        families.push(FileMetric {
            name: format!("{PREFIX}{base}"),
            description: format!("Contents of the '{base}' report file"),
        });
    }
    Ok(families)
}

fn families(metrics: &[FileMetric]) -> Vec<Family<'_>> {
    metrics
        .iter()
        .map(|m| Family {
            name: &m.name,
            description: &m.description,
            type_: MetricFamilyType::String,
            generate: Some(file_metric_generate),
        })
        .collect()
}

fn vl_method_list_metrics(
    _: &mut (),
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    metrics_method_list(&families(&build_file_metrics()?), link, parameters, &mut ())
}

fn vl_method_describe_metrics(
    _: &mut (),
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    metrics_method_describe(&families(&build_file_metrics()?), link, parameters)
}

fn vl_server() -> Result<i32> {
    let vs: Server<()> = varlink_server_new(ServerFlags::empty());
    vs.add_interface(&VL_INTERFACE_IO_SYSTEMD_METRICS)
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interface"))?;
    vs.bind_method_many(&[
        ("io.systemd.Metrics.List", vl_method_list_metrics),
        ("io.systemd.Metrics.Describe", vl_method_describe_metrics),
    ])
    .map_err(|e| log_error_errno!(e, "Failed to bind Varlink methods"))?;
    vs.loop_auto(&mut ())
        .map_err(|e| log_error_errno!(e, "Failed to run Varlink event loop"))?;
    Ok(0)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    if varlink_service::parse_argv(&CLI, argv)? {
        vl_server()
    } else {
        Ok(0)
    }
}

fn main() -> ExitCode {
    main_function(run)
}
