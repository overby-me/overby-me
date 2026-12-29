//! `netlink-genl.c`: generic netlink, where the kernel assigns numbers to the families of messages.

use std::rc::Rc;

use sd_basic::{Errno, Result, log_debug};

use crate::linux::{NLM_F_ACK, NLM_F_REQUEST};
use crate::netlink_message::NLMSG_HDRLEN;
use crate::netlink_types::PolicySet;
use crate::netlink_types_genl::*;
use crate::{Message, Netlink};

/// `struct genlmsghdr`
const GENL_HDRLEN: usize = 4;
/// What the family that knows all families always has, a.k.a. `NLMSG_MIN_TYPE`.
const GENL_ID_CTRL: u16 = 0x10;

pub const CTRL_CMD_NEWFAMILY: u8 = 1;
pub const CTRL_CMD_DELFAMILY: u8 = 2;
pub const CTRL_CMD_GETFAMILY: u8 = 3;

pub(crate) struct GenericNetlinkFamily {
    policy_set: &'static PolicySet,
    /// The type of its messages, or 0 if the kernel does not have the family.
    id: u16,
    name: String,
    version: u32,
    additional_header_size: u32,
    multicast_groups: Vec<(String, u32)>,
}

fn genl_get_policy_set_by_name(name: &str) -> Option<&'static PolicySet> {
    let mut all = GENL.iter().chain(GENL_OF_OTHERS);
    all.find(|f| f.0 == name).map(|f| f.1)
}

/// To ask with before the kernel described itself.
fn nlctrl_static() -> Rc<GenericNetlinkFamily> {
    Rc::new(GenericNetlinkFamily {
        policy_set: &GENL_CTRL,
        id: GENL_ID_CTRL,
        name: CTRL_GENL_NAME.into(),
        version: 1,
        additional_header_size: 0,
        multicast_groups: Vec::new(),
    })
}

impl Netlink {
    fn genl_check(&self) -> Result {
        if self.protocol() != libc::NETLINK_GENERIC {
            Err(Errno::EINVAL)
        } else {
            Ok(())
        }
    }

    fn genl_family_new(
        &self,
        expected_name: &str,
        policy_set: &'static PolicySet,
        message: &mut Message,
    ) -> Result<GenericNetlinkFamily> {
        if self.genl_message_get_family_name(message)? != CTRL_GENL_NAME
            || self.genl_message_get_command(message)? != CTRL_CMD_NEWFAMILY
        {
            return Err(Errno::EINVAL);
        }
        let mut f = GenericNetlinkFamily {
            policy_set,
            id: message.read_u16(CTRL_ATTR_FAMILY_ID)?,
            name: message.read_string(CTRL_ATTR_FAMILY_NAME)?,
            version: message.read_u32(CTRL_ATTR_VERSION)?,
            additional_header_size: message.read_u32(CTRL_ATTR_HDRSIZE)?,
            multicast_groups: Vec::new(),
        };
        if f.name != expected_name {
            return Err(Errno::EINVAL);
        }
        if message.enter_container(CTRL_ATTR_MCAST_GROUPS).is_ok() {
            for i in 1..=u16::MAX {
                match message.enter_array(i) {
                    Err(Errno::ENODATA) => break,
                    r => r?,
                }
                let id = message.read_u32(CTRL_ATTR_MCAST_GRP_ID)?;
                let name = message.read_string(CTRL_ATTR_MCAST_GRP_NAME)?;
                message.exit_container()?;
                if id == 0 {
                    log_debug!(
                        "sd-netlink: received multicast group '{name}' for generic netlink family '{}' with id == 0, \
                         ignoring",
                        f.name
                    );
                    continue;
                }
                f.multicast_groups.push((name, id));
            }
            message.exit_container()?;
        }
        Ok(f)
    }

    fn genl_message_new_for_family(&self, family: &GenericNetlinkFamily, cmd: u8) -> Message {
        let size = GENL_HDRLEN + family.additional_header_size as usize;
        let mut m = Message::new_full(
            self,
            family.id,
            NLM_F_REQUEST | NLM_F_ACK,
            family.policy_set,
            size,
        );
        m.put(NLMSG_HDRLEN, [cmd, family.version as u8]);
        m
    }

    fn genl_family_get_by_name_internal(
        &self,
        ctrl: &GenericNetlinkFamily,
        name: &str,
    ) -> Result<Rc<GenericNetlinkFamily>> {
        let policy_set = genl_get_policy_set_by_name(name).ok_or(Errno::EOPNOTSUPP)?;
        let mut req = self.genl_message_new_for_family(ctrl, CTRL_CMD_GETFAMILY);
        req.append_string(CTRL_ATTR_FAMILY_NAME, name)?;

        let f = match self.call(&mut req, 0) {
            Ok(Some(mut reply)) => self.genl_family_new(name, policy_set, &mut reply)?,
            // Remembered, to not ask again.
            _ => GenericNetlinkFamily {
                policy_set,
                id: 0,
                name: name.into(),
                version: 0,
                additional_header_size: 0,
                multicast_groups: Vec::new(),
            },
        };
        let f = Rc::new(f);
        self.0.genl_families.borrow_mut().push(Rc::clone(&f));
        if f.id == 0 {
            Err(Errno::EOPNOTSUPP)
        } else {
            Ok(f)
        }
    }

    /// See [`crate::testing::add_genl_family`].
    pub(crate) fn genl_add_family(&self, name: &str, id: u16) {
        let family = genl_get_policy_set_by_name(name).map(|policy_set| GenericNetlinkFamily {
            policy_set,
            id,
            name: name.into(),
            version: 1,
            additional_header_size: 0,
            multicast_groups: Vec::new(),
        });
        self.0
            .genl_families
            .borrow_mut()
            .extend(family.map(Rc::new));
    }

    fn genl_family_find(&self, name: &str) -> Option<Rc<GenericNetlinkFamily>> {
        self.0
            .genl_families
            .borrow()
            .iter()
            .find(|f| f.name == name)
            .cloned()
    }

    fn genl_family_get_by_name(&self, name: &str) -> Result<Rc<GenericNetlinkFamily>> {
        if let Some(f) = self.genl_family_find(name) {
            return if f.id == 0 {
                Err(Errno::EOPNOTSUPP)
            } else {
                Ok(f)
            };
        }
        if name == CTRL_GENL_NAME {
            return self.genl_family_get_by_name_internal(&nlctrl_static(), name);
        }
        let ctrl = match self.genl_family_find(CTRL_GENL_NAME) {
            Some(ctrl) => ctrl,
            None => self.genl_family_get_by_name_internal(&nlctrl_static(), CTRL_GENL_NAME)?,
        };
        self.genl_family_get_by_name_internal(&ctrl, name)
    }

    fn genl_family_get_by_id(&self, id: u16) -> Result<Rc<GenericNetlinkFamily>> {
        if let Some(f) = self
            .0
            .genl_families
            .borrow()
            .iter()
            .find(|f| f.id == id && id != 0)
        {
            return Ok(Rc::clone(f));
        }
        if id == GENL_ID_CTRL {
            Ok(nlctrl_static())
        } else {
            Err(Errno::ENOENT)
        }
    }

    pub(crate) fn genl_get_policy_set_and_header_size(
        &self,
        id: u16,
    ) -> Result<(&'static PolicySet, usize)> {
        let f = self.genl_family_get_by_id(id)?;
        Ok((
            f.policy_set,
            GENL_HDRLEN + f.additional_header_size as usize,
        ))
    }

    /// The ID of the family and that of its group, `ENOENT` if there is none with this name.
    pub(crate) fn genl_family_get_multicast_group(
        &self,
        family_name: &str,
        group: &str,
    ) -> Result<(u16, u32)> {
        self.genl_check()?;
        let f = self.genl_family_get_by_name(family_name)?;
        f.multicast_groups
            .iter()
            .find(|g| g.0 == group)
            .map(|g| (f.id, g.1))
            .ok_or(Errno::ENOENT)
    }

    /// A request to the family with this name, `EOPNOTSUPP` if the kernel does not have that. It says that there shall
    /// be an acknowledgement.
    pub fn genl_message_new(&self, family_name: &str, cmd: u8) -> Result<Message> {
        self.genl_check()?;
        let family = self.genl_family_get_by_name(family_name)?;
        Ok(self.genl_message_new_for_family(&family, cmd))
    }

    pub fn genl_message_get_family_name(&self, m: &Message) -> Result<String> {
        self.genl_check()?;
        Ok(self.genl_family_get_by_id(m.message_type())?.name.clone())
    }

    pub fn genl_message_get_command(&self, m: &Message) -> Result<u8> {
        self.genl_check()?;
        if m.protocol != libc::NETLINK_GENERIC {
            return Err(Errno::EINVAL);
        }
        let (_, size) = self.genl_get_policy_set_and_header_size(m.message_type())?;
        if m.data().len() < NLMSG_HDRLEN + size {
            return Err(Errno::EBADMSG);
        }
        Ok(m.get::<1>(NLMSG_HDRLEN)[0])
    }
}
