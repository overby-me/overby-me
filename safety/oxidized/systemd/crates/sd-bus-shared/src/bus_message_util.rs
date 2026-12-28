//! `src/shared/bus-message-util.c`: what sd-bus has of it, and the parts that are for clients.

use std::io::Write;
use std::net::IpAddr;
use std::os::fd::BorrowedFd;

use sd_basic::in_addr_util::in_addr_is_null;
use sd_basic::socket_netlink::InAddrFull;
use sd_basic::{Errno, Result, log_error_errno};
use sd_bus::names::SD_BUS_ERROR_INVALID_ARGS;
use sd_bus::{BusResult, Error, Message};

pub use sd_bus::bus_message_util::*;

use crate::bus_util::bus_log_parse_error;

/// Refuses our own DNS stub, and null addresses.
fn dns_server_address_valid(a: IpAddr) -> bool {
    !in_addr_is_null(a) && !matches!(a, IpAddr::V4(a) if matches!(a.octets(), [127, 0, 0, 53 | 54]))
}

/// `extended` ones have a port and the name for SNI.
pub fn bus_message_read_dns_servers(m: &Message, extended: bool) -> BusResult<Vec<InAddrFull>> {
    let (item, contents) = if extended {
        ("(iayqs)", "iayqs")
    } else {
        ("(iay)", "iay")
    };
    if !m.enter_container(b'a', Some(item))? {
        return Err(Errno::ENXIO.into());
    }
    let mut dns = Vec::new();
    while m.enter_container(b'r', Some(contents))? {
        let address = bus_message_read_in_addr_auto(m)?;
        if !dns_server_address_valid(address) {
            return Err(Error::new(
                SD_BUS_ERROR_INVALID_ARGS,
                "Invalid DNS server address",
            ));
        }
        let (mut port, mut server_name) = (0, "");
        if extended {
            (port, server_name) = m.read_args::<(u16, &str)>()?;
            if matches!(port, 53 | 853) {
                port = 0;
            }
        }
        m.exit_container()?;
        let server_name = (!server_name.is_empty()).then(|| server_name.into());
        dns.push(InAddrFull {
            address,
            port,
            ifindex: 0,
            server_name,
        });
    }
    m.exit_container()?;
    Ok(dns)
}

pub fn bus_message_dump_string(m: &Message) -> Result {
    print!("{}", m.read::<&str>().map_err(bus_log_parse_error)?);
    Ok(())
}

pub fn bus_message_dump_fd(m: &Message) -> Result {
    let fd = m.read::<BorrowedFd>().map_err(bus_log_parse_error)?;
    let mut out = sd_basic::stdio::stdout();
    fd.try_clone_to_owned()
        .and_then(|fd| std::io::copy(&mut std::fs::File::from(fd), &mut out))
        .and_then(|_| out.flush())
        .map_err(|e| log_error_errno!(e, "Failed to dump contents in received file descriptor"))
}
