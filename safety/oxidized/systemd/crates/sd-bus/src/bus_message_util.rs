//! Values with a meaning, read from messages (`src/shared/bus-message-util.c`).

use std::net::IpAddr;

use sd_basic::id128::Id128;
use sd_basic::{Errno, Result};

use crate::bus_message::Message;
use crate::error::{BusResult, Error};
use crate::names::SD_BUS_ERROR_INVALID_ARGS;

/// Reads `ay`. An empty array is the null ID.
pub fn bus_message_read_id128(m: &Message) -> Result<Id128> {
    match m.read::<&[u8]>()? {
        [] => Ok(Id128::NULL),
        a => match a.try_into() {
            Ok(bytes) => Ok(Id128 { bytes }),
            Err(_) => Err(Errno::EINVAL),
        },
    }
}

/// Reads `i`.
pub fn bus_message_read_ifindex(m: &Message) -> BusResult<i32> {
    match m.read()? {
        i @ 1.. => Ok(i),
        _ => Err(Error::new(
            SD_BUS_ERROR_INVALID_ARGS,
            "Invalid interface index",
        )),
    }
}

/// Reads `i`, returns `AF_INET` or `AF_INET6`.
pub fn bus_message_read_family(m: &Message) -> BusResult<i32> {
    let family = m.read()?;
    if !matches!(family, libc::AF_INET | libc::AF_INET6) {
        let text = format!("Unknown address family {family}");
        return Err(Error::new(SD_BUS_ERROR_INVALID_ARGS, text));
    }
    Ok(family)
}

/// Reads `iay`: the family and the address in network byte order.
pub fn bus_message_read_in_addr_auto(m: &Message) -> BusResult<IpAddr> {
    let family = bus_message_read_family(m)?;
    let address: &[u8] = m.read()?;
    let a = if family == libc::AF_INET {
        <[u8; 4]>::try_from(address).map(IpAddr::from)
    } else {
        <[u8; 16]>::try_from(address).map(IpAddr::from)
    };
    a.ok()
        .ok_or_else(|| Error::new(SD_BUS_ERROR_INVALID_ARGS, "Invalid address size"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus_message::MessageType;
    use crate::codec::EncodeArgs;

    fn sealed(args: &impl EncodeArgs) -> Message {
        let mut m = Message::new(MessageType::MethodCall);
        m.append_args(args).unwrap();
        m.seal(1, 0).unwrap();
        m
    }

    #[test]
    fn in_addr() {
        let a: IpAddr = "192.0.2.1".parse().unwrap();
        assert_eq!(
            bus_message_read_in_addr_auto(&sealed(&(libc::AF_INET, vec![192u8, 0, 2, 1]))),
            Ok(a)
        );

        let e = bus_message_read_in_addr_auto(&sealed(&(libc::AF_INET6, vec![192u8, 0, 2, 1])))
            .unwrap_err();
        assert_eq!(e.message, "Invalid address size");

        let e = bus_message_read_in_addr_auto(&sealed(&(libc::AF_UNIX, vec![0u8]))).unwrap_err();
        assert_eq!(e.message, "Unknown address family 1");
    }

    #[test]
    fn id128() {
        assert_eq!(
            bus_message_read_id128(&sealed(&(Vec::<u8>::new(),))),
            Ok(Id128::NULL)
        );
        assert_eq!(
            bus_message_read_id128(&sealed(&(vec![7u8; 16],))),
            Ok(Id128 { bytes: [7; 16] })
        );
        assert_eq!(
            bus_message_read_id128(&sealed(&(vec![7u8; 15],))),
            Err(Errno::EINVAL)
        );
    }
}
