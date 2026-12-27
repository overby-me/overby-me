//! What is often done with messages, in one call (bus-convenience.c).

use crate::bus_creds::*;
use crate::bus_internal::{interface_name_is_valid, member_name_is_valid};
use crate::bus_message::{Message, MessageType};
use crate::bus_type::{SD_BUS_TYPE_STRUCT_BEGIN, SD_BUS_TYPE_VARIANT};
use crate::codec::{Encode, EncodeArgs, signature_of};
use crate::error::{BusResult, Error};
use crate::names;
use crate::sd_bus::Bus;
use sd_basic::{Errno, Result, log_debug};

impl Bus {
    /// A call that is not sent yet, for setting flags or dynamic arguments. It can carry file
    /// descriptors only if the connection can.
    pub fn new_method_call(
        &self,
        destination: Option<&str>,
        path: &str,
        interface: Option<&str>,
        member: &str,
    ) -> Result<Message> {
        Ok(Message::new_method_call(destination, path, interface, member)?.for_bus(self))
    }

    pub fn new_signal(&self, path: &str, interface: &str, member: &str) -> Result<Message> {
        Ok(Message::new_signal(path, interface, member)?.for_bus(self))
    }

    /// `sd_bus_call_method()`: blocks for the reply. The arguments are a tuple.
    pub fn call_method<T: EncodeArgs>(
        &self,
        destination: Option<&str>,
        path: &str,
        interface: Option<&str>,
        member: &str,
        args: &T,
    ) -> BusResult<Message> {
        let mut m = self.new_method_call(destination, path, interface, member)?;
        m.append_args(args)?;
        self.call(m, 0)
    }

    /// `sd_bus_call_method_async()`: returns the cookie of the reply.
    pub fn call_method_async<T: EncodeArgs>(
        &self,
        destination: Option<&str>,
        path: &str,
        interface: Option<&str>,
        member: &str,
        args: &T,
    ) -> Result<u64> {
        let mut m = self.new_method_call(destination, path, interface, member)?;
        m.append_args(args)?;
        self.send_with_reply(m, 0)
    }

    pub fn emit_signal<T: EncodeArgs>(
        &self,
        path: &str,
        interface: &str,
        member: &str,
        args: &T,
    ) -> Result {
        self.emit_signal_to(None, path, interface, member, args)
    }

    pub fn emit_signal_to<T: EncodeArgs>(
        &self,
        destination: Option<&str>,
        path: &str,
        interface: &str,
        member: &str,
        args: &T,
    ) -> Result {
        if !self.is_open() {
            return Err(Errno::ENOTCONN);
        }
        let mut m = Message::new_signal_to(destination, path, interface, member)?.for_bus(self);
        m.append_args(args)?;
        self.send(m).map(drop)
    }

    /// Blocks. The property is the variant that comes next in the reply.
    pub fn get_property(
        &self,
        destination: Option<&str>,
        path: &str,
        interface: Option<&str>,
        member: &str,
    ) -> BusResult<Message> {
        check_property(interface, member)?;
        self.call_method(
            destination,
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(interface.unwrap_or(""), member),
        )
    }

    /// Blocks.
    pub fn set_property<T: Encode>(
        &self,
        destination: Option<&str>,
        path: &str,
        interface: Option<&str>,
        member: &str,
        value: &T,
    ) -> BusResult {
        check_property(interface, member)?;
        let mut m = self.new_method_call(
            destination,
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Set",
        )?;
        m.append_args(&(interface.unwrap_or(""), member))?;
        m.with_container(SD_BUS_TYPE_VARIANT, &signature_of::<T>(), |m| {
            m.append(value)
        })?;
        self.call(m, 0).map(drop)
    }

    /// Answers calls that every connection has to answer (`process_builtin()`): those of the Peer
    /// interface. Returns whether this was one.
    pub fn process_builtin(&self, m: &Message) -> Result<bool> {
        if self.is_monitor() || !m.is_method_call(Some("org.freedesktop.DBus.Peer"), None) {
            return Ok(false);
        }
        if !m.expect_reply() {
            return Ok(true);
        }

        let reply = match m.member() {
            Some("Ping") => m.new_method_return()?,
            Some("GetMachineId") => {
                let id = sd_basic::id128::sd_id128_get_machine()?;
                let mut reply = m.new_method_return()?;
                reply.append(id.to_string().as_str())?;
                reply
            }
            member => m.new_method_error(&Error::new(
                names::SD_BUS_ERROR_UNKNOWN_METHOD,
                format!(
                    "Unknown method '{}' on interface '{}'.",
                    member.unwrap_or(""),
                    m.interface().unwrap_or("")
                ),
            ))?,
        };
        self.send(reply)?;
        Ok(true)
    }

    /// What `sd_bus_process()` does with a message nobody is interested in. For programs that have no
    /// objects, `ObjectServer::dispatch()` does it as well.
    pub fn process_unhandled(&self, m: &Message) -> Result {
        if self.is_monitor() || self.process_builtin(m)? {
            return Ok(());
        }
        if m.type_() == MessageType::MethodCall {
            m.reply_unknown_object()?;
        }
        Ok(())
    }
}

fn check_property(interface: Option<&str>, member: &str) -> Result {
    if interface.is_some_and(|i| !i.is_empty() && !interface_name_is_valid(i))
        || !member_name_is_valid(member)
    {
        return Err(Errno::EINVAL);
    }
    Ok(())
}

impl Message {
    /// The connection to reply on, `None` if nobody waits for a reply.
    fn reply_bus(&self) -> Result<Option<Bus>> {
        if self.type_() != MessageType::MethodCall || !self.is_sealed() {
            return Err(Errno::EINVAL);
        }
        let bus = self.bus().ok_or(Errno::ENOTCONN)?;
        if !bus.is_open() {
            return Err(Errno::ENOTCONN);
        }
        Ok(self.expect_reply().then_some(bus))
    }

    /// Sends this message, a reply for example, on the connection it was created for.
    pub fn send(self) -> Result {
        let bus = self.bus().ok_or(Errno::ENOTCONN)?;
        bus.send(self).map(drop)
    }

    /// `sd_bus_reply_method_return()`: answers a call, the arguments are a tuple.
    pub fn reply_method_return<T: EncodeArgs>(&self, args: &T) -> Result {
        let Some(bus) = self.reply_bus()? else {
            return Ok(());
        };
        let mut m = self.new_method_return()?;
        m.append_args(args)?;
        bus.send(m).map(drop)
    }

    pub fn reply_method_error(&self, e: &Error) -> Result {
        let Some(bus) = self.reply_bus()? else {
            return Ok(());
        };
        bus.send(self.new_method_error(e)?).map(drop)
    }

    pub(crate) fn reply_unknown_object(&self) -> Result {
        let na = |s: Option<&str>| s.unwrap_or("n/a").to_owned();
        log_debug!(
            "Unprocessed message call sender={} object={} interface={} member={}",
            na(self.sender()),
            na(self.path()),
            na(self.interface()),
            na(self.member())
        );
        self.reply_method_error(&Error::new(
            names::SD_BUS_ERROR_UNKNOWN_OBJECT,
            format!("Unknown object '{}'.", self.path().unwrap_or("")),
        ))
    }

    pub fn reply_method_errno(&self, e: Errno) -> Result {
        self.reply_method_error(&e.into())
    }

    /// `sd_bus_query_sender_creds()`: may have to ask the bus, and then blocks.
    pub fn query_sender_creds(&self, mask: u64) -> BusResult<Creds> {
        let bus = self.bus().ok_or(Errno::EINVAL)?;
        if !bus.is_open() {
            return Err(Errno::ENOTCONN.into());
        }

        if let Some(c) = self.creds()
            && mask & !SD_BUS_CREDS_AUGMENT & !c.mask == 0
        {
            return Ok(c);
        }
        match self.sender() {
            Some(sender) if bus.is_bus_client() => bus.get_name_creds(sender, mask),
            // On a direct connection only the other end of the socket can have sent it.
            _ => Ok(bus.get_owner_creds(mask)?),
        }
    }

    /// `sd_bus_message_get_creds()`: what is known about the sender without asking.
    pub fn creds(&self) -> Option<Creds> {
        let bus = self.bus()?;
        let bus_mask = bus.creds_mask();
        let sender = self.sender()?;
        let mut c = Creds::default();
        let own = self.has_own_sender();
        if own || bus.is_bus_client() && sender.starts_with(':') {
            c.unique_name = Some(sender.into());
            c.mask |= SD_BUS_CREDS_UNIQUE_NAME & bus_mask;
        }
        if own {
            c.well_known_names = vec![sender.into()];
            c.mask |= SD_BUS_CREDS_WELL_KNOWN_NAMES & bus_mask;
        }
        Some(c).filter(|c| c.mask != 0)
    }

    /// `sd_bus_query_sender_privilege()`: whether the sender may do what we may do. That is anybody
    /// with the capability, root, and our own user.
    pub fn query_sender_privilege(&self, capability: Option<u32>) -> BusResult<bool> {
        let mut mask = SD_BUS_CREDS_UID | SD_BUS_CREDS_EUID;
        if capability.is_some() {
            mask |= SD_BUS_CREDS_EFFECTIVE_CAPS;
        }
        let creds = self.query_sender_creds(mask)?;
        if creds.augmented & mask != 0 {
            // From /proc, that is no basis to grant anything.
            return Err(Errno::EPERM.into());
        }

        let mut know_caps = false;
        if let Some(cap) = capability {
            match creds.has_effective_cap(cap) {
                Ok(true) => return Ok(true),
                Ok(false) => know_caps = true,
                Err(_) => (),
            }
        }

        // The capability is what counts, the user only if that did not tell.
        let our_uid = getuid();
        if (our_uid != 0 || !know_caps)
            && let Ok(sender_uid) = creds.euid().or_else(|_| creds.uid())
        {
            return Ok(sender_uid == our_uid || sender_uid == 0);
        }
        Ok(false)
    }
}

/// The body of a structure's signature, without the brackets. For `open_container()`.
pub fn struct_contents<T: Encode>() -> String {
    let s = signature_of::<T>();
    if s.as_bytes().first() == Some(&SD_BUS_TYPE_STRUCT_BEGIN) {
        s[1..s.len() - 1].into()
    } else {
        s
    }
}
