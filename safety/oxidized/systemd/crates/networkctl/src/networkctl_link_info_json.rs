use libsystemd_network::dhcp_message::DhcpMessage;
use sd_basic::{Errno, Result};
use sd_varlink::json::{self, DispatchField, DispatchFlags, MANDATORY, Value};
use sd_varlink::{Varlink, dispatch_table};

use crate::networkctl_link_info::{BitRates, LinkInfo};
use crate::networkctl_util::{acquire_link_description, json_variant_find_object};

fn find<'a>(description: &'a Value, object_names: &[&str]) -> Result<Option<&'a Value>> {
    match json_variant_find_object(description, object_names) {
        Err(Errno::ENODATA) => Ok(None),
        r => r.map(Some),
    }
}

fn acquire_link_bitrates(link: &mut LinkInfo) -> Result {
    const TABLE: &[DispatchField<BitRates>] = dispatch_table! { BitRates;
        "TxBitRate", _, json::dispatch_uint64, tx, MANDATORY;
        "RxBitRate", _, json::dispatch_uint64, rx, MANDATORY;
    };
    let Some(v) = find(&link.description, &["Interface", "BitRates"])? else {
        return Ok(());
    };
    let mut bitrates = BitRates::default();
    json::dispatch(
        v,
        TABLE,
        DispatchFlags::LOG | DispatchFlags::WARNING | DispatchFlags::ALLOW_EXTENSIONS,
        &mut bitrates,
    )?;
    link.bitrates = Some(bitrates);
    Ok(())
}

fn acquire_link_dhcp_client(link: &mut LinkInfo) -> Result {
    let path = ["Interface", "DHCPv4Client", "ClientIdentifier"];
    let Some(v) = find(&link.description, &path)? else {
        return Ok(());
    };
    let mut raw = Vec::new();
    json::dispatch_byte_array("ClientIdentifier", v, DispatchFlags::empty(), &mut raw)?;
    link.dhcp_client_id.set_raw(&raw)
}

fn acquire_link_dhcp_message(link: &mut LinkInfo) -> Result {
    let path = ["Interface", "DHCPv4Client", "Lease", "Message"];
    let Some(v) = find(&link.description, &path)? else {
        return Ok(());
    };
    link.dhcp_message = Some(DhcpMessage::parse_json(v)?);
    Ok(())
}

pub fn link_info_parse_description(link: &mut LinkInfo, vl: &mut Varlink) -> Result {
    link.description = acquire_link_description(vl, link.ifindex)?;
    let _ = acquire_link_bitrates(link);
    let _ = acquire_link_dhcp_client(link);
    let _ = acquire_link_dhcp_message(link);
    Ok(())
}
