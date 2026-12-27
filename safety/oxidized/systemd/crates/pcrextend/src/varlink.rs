//! The service `io.systemd.PCRExtend`.

use sd_basic::memory_util::explicit_bzero_safe;
use sd_basic::{Errno, Result, log_error_errno};
use sd_daemon_shared::varlink_event::varlink_server_loop_auto;
use sd_daemon_shared::{Daemon, VarlinkLink, VarlinkServer, application};
use sd_tpm2::tpm2_util::{Tpm2UserspaceEventType, tpm2_nvpcr_name_is_valid, tpm2_pcr_index_valid};
use sd_varlink::interfaces::varlink_io_systemd_pcr_extend::VL_INTERFACE_IO_SYSTEMD_PCR_EXTEND;
use sd_varlink::json::{self, DispatchField, DispatchFlags, Value, VariantType};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{MethodFlags, ServerFlags, dispatch_table};

use crate::{extend_nvpcr_now, extend_pcr_now};

struct Service {
    daemon: Daemon<Self>,
}

application!(Service, daemon);

struct MethodExtendParameters {
    pcr: u32,
    nvpcr: Option<String>,
    text: Option<String>,
    data: Option<Vec<u8>>,
    secret: Vec<u8>,
    event_type: Option<Tpm2UserspaceEventType>,
}

impl Drop for MethodExtendParameters {
    fn drop(&mut self) {
        explicit_bzero_safe(&mut self.secret);
    }
}

fn dispatch_data(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Option<Vec<u8>>,
) -> Result {
    let mut data = Vec::new();
    json::dispatch_unbase64(name, v, flags, &mut data)?;
    *target = (!v.is_null()).then_some(data);
    Ok(())
}

fn dispatch_event_type(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Option<Tpm2UserspaceEventType>,
) -> Result {
    json::dispatch_enum(name, v, flags, target, Tpm2UserspaceEventType::from_string)
}

fn vl_method_extend(
    _: &mut Service,
    link: &VarlinkLink<Service>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    const TABLE: &[DispatchField<MethodExtendParameters>] = dispatch_table! { MethodExtendParameters;
        "pcr", _, json::dispatch_uint32, pcr, 0;
        "nvpcr", VariantType::String, json::dispatch_string, nvpcr, 0;
        "text", VariantType::String, json::dispatch_string, text, 0;
        "data", VariantType::String, dispatch_data, data, 0;
        "secret", VariantType::String, json::dispatch_unbase64, secret, 0;
        "eventType", VariantType::String, dispatch_event_type, event_type, 0;
    };
    let mut p = MethodExtendParameters {
        pcr: u32::MAX,
        nvpcr: None,
        text: None,
        data: None,
        secret: Vec::new(),
        event_type: None,
    };
    link.dispatch(parameters, TABLE, &mut p)?;

    if let Some(nvpcr) = &p.nvpcr {
        if p.pcr != u32::MAX || !tpm2_nvpcr_name_is_valid(nvpcr) {
            return link.error_invalid_parameter_name("nvpcr");
        }
    } else if !tpm2_pcr_index_valid(p.pcr) {
        return link.error_invalid_parameter_name("pcr");
    }
    let (data, field) = match (&p.text, &p.data) {
        (Some(_), Some(_)) => return link.error_invalid_parameter_name("data"),
        (Some(text), None) => (text.as_bytes(), "text"),
        (None, Some(data)) => (data.as_slice(), "data"),
        (None, None) => return link.error_invalid_parameter_name("text"),
    };
    if data.is_empty() {
        return link.error_invalid_parameter_name(field);
    }

    match &p.nvpcr {
        Some(nvpcr) => match extend_nvpcr_now(None, nvpcr, data, &p.secret, p.event_type) {
            Err(Errno::ENOENT | Errno::ENODEV | Errno::ENETDOWN) => {
                return link.error("io.systemd.PCRExtend.NoSuchNvPCR", Value::Null);
            }
            Err(Errno::ENOBUFS) => {
                return link.error("io.systemd.PCRExtend.NvPCRSpaceExhausted", Value::Null);
            }
            r => r?,
        },
        None => extend_pcr_now(None, &[], 1 << p.pcr, data, &p.secret, p.event_type)?,
    }
    link.reply(Value::Null)
}

pub fn vl_server() -> Result {
    let flags = ServerFlags::ROOT_ONLY | ServerFlags::MYSELF_ONLY | ServerFlags::INPUT_SENSITIVE;
    let server: VarlinkServer<Service> = varlink_server_new(flags);
    server
        .add_interface(&VL_INTERFACE_IO_SYSTEMD_PCR_EXTEND)
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interface"))?;
    server
        .bind_method("io.systemd.PCRExtend.Extend", vl_method_extend)
        .map_err(|e| log_error_errno!(e, "Failed to bind Varlink method"))?;
    Daemon::new()
        .and_then(|daemon| varlink_server_loop_auto(&mut Service { daemon }, server))
        .map_err(|e| log_error_errno!(e, "Failed to run Varlink event loop"))
}
