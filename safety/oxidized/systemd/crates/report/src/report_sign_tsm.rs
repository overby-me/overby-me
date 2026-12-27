//! systemd-report-sign-tsm: `src/report/report-sign-tsm.c`

sd_basic::link_shared_library!();

mod varlink_service;

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::sha256::SHA256_DIGEST_SIZE;
use sd_basic::{Errno, Result, log_error_errno};
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::tsm_report::{TSM_REPORT_DATA_SIZE, TsmReportOptions, tsm_report_acquire};
use sd_shared::verbs::{Cli, CommandDescription, command};
use sd_varlink::interfaces::varlink_io_systemd_report_signer::VL_INTERFACE_IO_SYSTEMD_REPORT_SIGNER;
use sd_varlink::json::{self, Builder, DispatchField, Value, VariantType};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{Link, MethodFlags, Server, ServerFlags};

static CLI: Cli<()> = Cli {
    items: &[command(CommandDescription {
        names: &["systemd-report-sign-tsm"],
        abstract_: "Get an attestation report via configfs Trusted Security Module (TSM) that includes the hash of the \
                    system report.",
        man_pages: &["systemd-report-sign-tsm@.service(8)"],
        ..CommandDescription::EMPTY
    })],
    options: varlink_service::OPTIONS,
};

#[derive(Default)]
struct SignParameters {
    digest: Vec<u8>,
    algorithm: Option<String>,
}

static SIGN_DISPATCH_TABLE: &[DispatchField<SignParameters>] = sd_varlink::dispatch_table! {
    SignParameters;
    "digest",    VariantType::String, json::dispatch_unhex,  digest,    json::MANDATORY;
    "algorithm", VariantType::String, json::dispatch_string, algorithm, json::MANDATORY;
};

fn vl_method_sign(_: &mut (), link: &Link<()>, parameters: &Value, _: MethodFlags) -> Result {
    let mut sp = SignParameters::default();
    link.dispatch(parameters, SIGN_DISPATCH_TABLE, &mut sp)?;
    if sp.algorithm.as_deref() != Some("SHA256") {
        return link.error_invalid_parameter_name("algorithm");
    }
    if sp.digest.len() != SHA256_DIGEST_SIZE {
        return link.error_invalid_parameter_name("digest");
    }
    let mut report_data = [0; TSM_REPORT_DATA_SIZE];
    report_data[..SHA256_DIGEST_SIZE].copy_from_slice(&sp.digest);

    let data = match tsm_report_acquire(&report_data, &TsmReportOptions::default()) {
        // Not a confidential virtual machine
        Err(Errno::EOPNOTSUPP | Errno::ENXIO) => Vec::new(),
        r => {
            let report = r.map_err(|e| log_error_errno!(e, "Failed to acquire TSM report"))?;
            let v = Builder::new()
                .string("provider", report.provider.as_str())
                .base64("outblob", &report.outblob)
                .base64_non_empty("auxblob", &report.auxblob)
                .base64_non_empty("manifestblob", &report.manifestblob);
            vec![v.build()]
        }
    };
    link.reply(Builder::new().pair("data", Value::Array(data)))
}

fn vl_server() -> Result<i32> {
    let vs: Server<()> = varlink_server_new(ServerFlags::ROOT_ONLY | ServerFlags::MYSELF_ONLY);
    vs.add_interface(&VL_INTERFACE_IO_SYSTEMD_REPORT_SIGNER)
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interface"))?;
    vs.bind_method_many(&[("io.systemd.Report.Signer.Sign", vl_method_sign)])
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
