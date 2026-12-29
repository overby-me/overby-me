//! What the DHCPv4 server has promised to clients: static leases from the configuration, and bound ones that a client
//! has got.

use std::collections::HashMap;
use std::io::Write;
use std::net::Ipv4Addr;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use indexmap::IndexMap;
use nix::fcntl::OFlag;
use nix::sys::stat::{Mode, fchmod};
use nix::unistd::{UnlinkatFlags, unlinkat};
use sd_basic::errno::errno_of;
use sd_basic::ether_addr_util::{HwAddrData, hw_addr_is_null};
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fs_util::{conservative_renameat, xopenat};
use sd_basic::id128::{Id128, sd_id128_get_boot};
use sd_basic::in_addr_util::in4_addr_netmask_to_prefixlen;
use sd_basic::mkdir::mkdirat_parents;
use sd_basic::time::{Usec, map_clock_usec_raw};
use sd_basic::tmpfile_util::fopen_temporary_at;
use sd_basic::{Errno, Result};
use sd_event::{EventLoop, HasEventLoop};
use sd_varlink::json::{self, DispatchFlags, FormatFlags, ParseFlags, Value, VariantType};

use crate::dhcp_server_request::DhcpRequest;
use crate::dns_domain::dns_name_is_valid_ldh;
use crate::sd_dhcp_client_id::{DhcpClientId, client_id_size_is_valid, dispatch_client_id};
use crate::sd_dhcp_server::{DhcpServer, log_dhcp_server};

/// `sd_dhcp_server_lease`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DhcpServerLease {
    pub client_id: DhcpClientId,
    /// The number in the header of a message, such as `ARPHRD_ETHER`.
    pub htype: u8,
    pub hw_addr: HwAddrData,
    pub address: Ipv4Addr,
    /// The relay agent that the request came from, if there was one.
    pub gateway: Ipv4Addr,
    /// On `CLOCK_BOOTTIME`.
    pub expiration: Usec,
    pub hostname: Option<String>,
}

/// No two of them have the same client ID or the same address.
#[derive(Default)]
pub(crate) struct Leases {
    by_client_id: IndexMap<DhcpClientId, DhcpServerLease>,
    by_address: HashMap<Ipv4Addr, DhcpClientId>,
}

impl Leases {
    pub fn get(&self, client_id: &DhcpClientId) -> Option<&DhcpServerLease> {
        self.by_client_id.get(client_id)
    }

    pub fn get_by_address(&self, address: Ipv4Addr) -> Option<&DhcpServerLease> {
        self.get(self.by_address.get(&address)?)
    }

    pub fn iter(&self) -> impl Iterator<Item = &DhcpServerLease> {
        self.by_client_id.values()
    }

    pub fn len(&self) -> usize {
        self.by_client_id.len()
    }

    /// `dhcp_server_put_lease()`: `EEXIST` if there is one with the client ID or the address.
    pub fn put(&mut self, lease: DhcpServerLease) -> Result {
        if self.by_client_id.contains_key(&lease.client_id)
            || self.by_address.contains_key(&lease.address)
        {
            return Err(Errno::EEXIST);
        }
        self.by_address
            .insert(lease.address, lease.client_id.clone());
        self.by_client_id.insert(lease.client_id.clone(), lease);
        Ok(())
    }

    pub fn remove(&mut self, client_id: &DhcpClientId) -> Option<DhcpServerLease> {
        let lease = self.by_client_id.shift_remove(client_id)?;
        self.by_address.remove(&lease.address);
        Some(lease)
    }

    /// In place of the one with the same client ID, if there is one. If the address is taken, neither of them is left.
    fn replace(&mut self, lease: DhcpServerLease) -> Result {
        let index = self.by_client_id.get_index_of(&lease.client_id);
        self.remove(&lease.client_id);
        self.put(lease)?;
        if let Some(index) = index {
            self.by_client_id.move_index(self.len() - 1, index);
        }
        Ok(())
    }
}

/// Where leases are saved.
pub(crate) struct LeaseFile {
    /// The current directory unless it is set.
    pub dir_fd: Option<OwnedFd>,
    pub path: String,
}

impl LeaseFile {
    fn dir_fd(&self) -> BorrowedFd<'_> {
        self.dir_fd.as_ref().map_or(AT_FDCWD, AsFd::as_fd)
    }
}

/// Whether the host that has sent the request is the one that has acquired the lease, whose client ID is another one.
/// Hosts with the same hardware address that each have a client ID of their own, such as those behind ipvlan, are
/// different ones.
fn lease_is_same_host(lease: &DhcpServerLease, req: &DhcpRequest) -> bool {
    let by_header = &req.client_id_by_header;
    if req.client_id.is_set() && lease.client_id == req.client_id {
        return true;
    }
    if !by_header.is_set() {
        return false;
    }
    // It used to send no client ID, or one made from its hardware address, and now it has another one.
    if lease.client_id == *by_header {
        return true;
    }
    // The other way around: now the request says no more than the hardware address, as from another system on the host.
    req.client_id == *by_header
        && !hw_addr_is_null(&req.hw_addr)
        && lease.htype == req.message.header.htype
        && lease.hw_addr == req.hw_addr
}

fn lease_build_json(lease: &DhcpServerLease) -> json::Builder {
    let mut b =
        json::Builder::new().byte_array("ClientId", lease.client_id.get_raw().unwrap_or_default());
    if !lease.address.is_unspecified() {
        b = b
            .string("AddressString", lease.address.to_string().as_str())
            .byte_array("Address", &lease.address.octets());
    }
    b.string_non_empty("Hostname", lease.hostname.as_deref())
        .unsigned("HardwareAddressType", lease.htype)
        .unsigned("HardwareAddressLength", lease.hw_addr.bytes().len() as u64)
        .byte_array("HardwareAddress", lease.hw_addr.bytes())
}

/// `json_variant_set_field_non_null()`
fn set_leases(v: &mut Value, name: &str, leases: Vec<Value>) -> Result {
    if leases.is_empty() {
        Ok(())
    } else {
        json::set_field(v, name, Value::from(leases)).map(drop)
    }
}

impl<M: HasEventLoop + 'static> DhcpServer<M> {
    pub(crate) fn set_lease(&self, req: &DhcpRequest) -> Result {
        let expiration = req.get_lifetime_timestamp(libc::CLOCK_BOOTTIME)?;

        // The host had its static address before with another client ID.
        if req.static_lease.is_some()
            && let Ok(Some(old)) = self.get_bound_lease(req, req.address)
            && old.client_id != req.client_id
        {
            self.bound_leases.borrow_mut().remove(&old.client_id);
        }

        self.bound_leases.borrow_mut().replace(DhcpServerLease {
            client_id: req.client_id.clone(),
            htype: req.message.header.htype,
            hw_addr: req.hw_addr.clone(),
            address: req.address,
            gateway: req.message.header.giaddr,
            expiration,
            hostname: req.message.get_option_hostname().ok(),
        })
    }

    pub(crate) fn cleanup_expired_leases(&self, e: &EventLoop<M>) {
        let time_now = e.now(libc::CLOCK_BOOTTIME);
        for lease in self.get_bound_leases() {
            if lease.expiration < time_now {
                log_dhcp_server!(self, "CLEAN (0x{:x})", u32::from(lease.address));
                self.bound_leases.borrow_mut().remove(&lease.client_id);
            }
        }
    }

    /// The one for the client, if we can use it.
    pub(crate) fn get_static_lease(&self, req: &DhcpRequest) -> Option<DhcpServerLease> {
        let leases = self.static_leases.borrow();
        let by_header = Some(&req.client_id_by_header).filter(|id| id.is_set());
        let lease = leases
            .get(&req.client_id)
            .or_else(|| leases.get(by_header?))?;

        let (netmask, subnet) = (self.netmask.get(), self.subnet.get());
        let usable = lease.address & netmask == subnet
            && lease.address != subnet
            && lease.address != (subnet | !netmask)
            && lease.address != self.address.get();
        usable.then(|| lease.clone())
    }

    /// The bound lease for the address, if the host that has sent the request has it. `EADDRINUSE` if another one does.
    pub(crate) fn get_bound_lease(
        &self,
        req: &DhcpRequest,
        address: Ipv4Addr,
    ) -> Result<Option<DhcpServerLease>> {
        let Some(lease) = self.bound_leases.borrow().get_by_address(address).cloned() else {
            return Ok(None);
        };

        // Hosts may change their client ID, but only a static address tells us which host it is.
        if lease.client_id != req.client_id
            && !(self
                .get_static_lease(req)
                .is_some_and(|s| s.address == address)
                && lease_is_same_host(&lease, req))
        {
            return Err(Errno::EADDRINUSE);
        }
        Ok(Some(lease))
    }

    /// Without an address, the lease of the client is removed. `EEXIST` if there is one for the client or the address.
    pub fn set_static_lease(
        &self,
        address: Option<Ipv4Addr>,
        client_id: &[u8],
        hostname: Option<&str>,
    ) -> Result {
        if !client_id_size_is_valid(client_id.len()) {
            return Err(Errno::EINVAL);
        }
        self.assert_stopped()?;
        let mut id = DhcpClientId::default();
        id.set_raw(client_id)?;

        let mut leases = self.static_leases.borrow_mut();
        let Some(address) = address.filter(|a| !a.is_unspecified()) else {
            leases.remove(&id);
            return Ok(());
        };
        if hostname.is_some_and(|h| !dns_name_is_valid_ldh(h)) {
            return Err(Errno::EINVAL);
        }
        leases.put(DhcpServerLease {
            client_id: id,
            htype: 0,
            hw_addr: HwAddrData::default(),
            address,
            gateway: Ipv4Addr::UNSPECIFIED,
            expiration: 0,
            hostname: hostname.map(Into::into),
        })
    }

    /// Adds "Leases" to the object, if there are any.
    pub fn bound_leases_append_json(&self, e: &EventLoop<M>, v: &mut Value) -> Result {
        let (now_b, now_r) = (e.now(libc::CLOCK_BOOTTIME), e.now(libc::CLOCK_REALTIME));
        let leases = self.bound_leases.borrow();
        let build = |lease: &DhcpServerLease| {
            lease_build_json(lease)
                .unsigned("ExpirationUSec", lease.expiration)
                .unsigned(
                    "ExpirationRealtimeUSec",
                    map_clock_usec_raw(lease.expiration, now_b, now_r),
                )
                .build()
        };
        set_leases(v, "Leases", leases.iter().map(build).collect())
    }

    /// Adds "StaticLeases" to the object, if there are any.
    pub fn static_leases_append_json(&self, v: &mut Value) -> Result {
        let leases = self.static_leases.borrow();
        set_leases(
            v,
            "StaticLeases",
            leases
                .iter()
                .map(|lease| lease_build_json(lease).build())
                .collect(),
        )
    }

    pub(crate) fn save_leases(&self, e: &EventLoop<M>) -> Result {
        let lease_file = self.lease_file.borrow();
        let Some(lease_file) = &*lease_file else {
            return Ok(());
        };
        let (dir_fd, path) = (lease_file.dir_fd(), lease_file.path.as_str());

        if self.bound_leases.borrow().len() == 0 {
            // Upstream does not look at the directory either, so a file that is named relative to one stays as it is.
            return match unlinkat(AT_FDCWD, path, UnlinkatFlags::NoRemoveDir) {
                Err(Errno::ENOENT) => Ok(()),
                r => r,
            };
        }

        let mut v = json::Builder::new()
            .id128("BootID", &sd_id128_get_boot()?.bytes)
            .byte_array("Address", &self.address.get().octets())
            .unsigned(
                "PrefixLength",
                in4_addr_netmask_to_prefixlen(self.netmask.get()),
            )
            .build();
        self.bound_leases_append_json(e, &mut v)?;

        mkdirat_parents(dir_fd, path, 0o755)?;
        let (mut f, temp_path) = fopen_temporary_at(dir_fd, path)?;
        let _ = fchmod(&f, Mode::from_bits_truncate(0o644));
        json::dump(Some(&v), FormatFlags::NEWLINE, &mut f)
            .and_then(|()| f.flush().map_err(|e| errno_of(&e)))
            .and_then(|()| conservative_renameat(dir_fd, &temp_path, dir_fd, path).map(drop))
            .inspect_err(|_| {
                let _ = unlinkat(dir_fd, temp_path.as_str(), UnlinkatFlags::NoRemoveDir);
            })
    }

    fn json_dispatch_dhcp_lease(&self, e: &EventLoop<M>, v: &Value, use_boottime: bool) -> Result {
        struct LeaseParam {
            client_id: DhcpClientId,
            htype: u8,
            hlen: u8,
            hw_addr: Vec<u8>,
            address: Ipv4Addr,
            exp_b: Usec,
            exp_r: Usec,
            hostname: Option<String>,
        }
        static TABLE: &[json::DispatchField<LeaseParam>] = sd_varlink::dispatch_table! { LeaseParam;
            "ClientId",               VariantType::Array,  dispatch_client_id,        client_id, json::MANDATORY;
            "HardwareAddressType",    _,                   json::dispatch_uint8,      htype,     0;
            "HardwareAddressLength",  _,                   json::dispatch_uint8,      hlen,      0;
            "HardwareAddress",        VariantType::Array,  json::dispatch_byte_array, hw_addr,   0;
            "Address",                VariantType::Array,  json::dispatch_in_addr,    address,   json::MANDATORY;
            "AddressString",          VariantType::String;
            "ExpirationUSec",         _,                   json::dispatch_uint64,     exp_b,     json::MANDATORY;
            "ExpirationRealtimeUSec", _,                   json::dispatch_uint64,     exp_r,     json::MANDATORY;
            "Hostname",               VariantType::String, json::dispatch_string,     hostname,  0;
        };

        let mut p = LeaseParam {
            client_id: DhcpClientId::default(),
            htype: 0,
            hlen: 0,
            hw_addr: Vec::new(),
            address: Ipv4Addr::UNSPECIFIED,
            exp_b: 0,
            exp_r: 0,
            hostname: None,
        };
        json::dispatch(v, TABLE, DispatchFlags::ALLOW_EXTENSIONS, &mut p)?;
        let hw_addr = HwAddrData::new(p.hw_addr.get(..p.hlen.into()).ok_or(Errno::EINVAL)?)?;
        if p.address.is_unspecified() || !p.client_id.is_set() {
            return Err(Errno::EINVAL);
        }

        // Times of another boot mean nothing now.
        let now_b = e.now(libc::CLOCK_BOOTTIME);
        let expiration = if use_boottime {
            if p.exp_b < now_b {
                return Ok(());
            }
            p.exp_b
        } else {
            let now_r = e.now(libc::CLOCK_REALTIME);
            if p.exp_r < now_r {
                return Ok(());
            }
            map_clock_usec_raw(p.exp_r, now_r, now_b)
        };

        let r = self.bound_leases.borrow_mut().put(DhcpServerLease {
            client_id: p.client_id,
            htype: p.htype,
            hw_addr,
            address: p.address,
            gateway: Ipv4Addr::UNSPECIFIED,
            expiration,
            hostname: p.hostname,
        });
        if r == Err(Errno::EEXIST) { Ok(()) } else { r }
    }

    /// Loads all leases that are valid, and returns the first error about the others.
    pub(crate) fn load_leases(&self, e: &EventLoop<M>) -> Result {
        let lease_file = self.lease_file.borrow();
        let Some(lease_file) = &*lease_file else {
            return Ok(());
        };
        let info = match load_leases_file(lease_file.dir_fd(), &lease_file.path) {
            Err(Errno::ENOENT) => return Ok(()),
            r => r?,
        };
        let use_boottime = info.boot_id == sd_id128_get_boot()?;

        let n = self.bound_leases.borrow().len();
        let mut ret = Ok(());
        for v in info.leases.as_array().into_iter().flatten() {
            ret = ret.and(self.json_dispatch_dhcp_lease(e, v, use_boottime));
        }
        let loaded = self.bound_leases.borrow().len() - n;
        log_dhcp_server!(self, "Loaded {} lease(s) from {}.", loaded, lease_file.path);
        ret
    }
}

struct SavedInfo {
    boot_id: Id128,
    address: Ipv4Addr,
    prefixlen: u8,
    leases: Value,
}

fn load_leases_file(dir_fd: BorrowedFd<'_>, path: &str) -> Result<SavedInfo> {
    static TABLE: &[json::DispatchField<SavedInfo>] = sd_varlink::dispatch_table! { SavedInfo;
        "BootID",       VariantType::String, json::dispatch_id128,   boot_id,   json::MANDATORY;
        "Address",      VariantType::Array,  json::dispatch_in_addr, address,   json::MANDATORY;
        "PrefixLength", _,                   json::dispatch_uint8,   prefixlen, json::MANDATORY;
        "Leases",       VariantType::Array,  json::dispatch_variant, leases,    json::MANDATORY;
    };

    let mut f = std::fs::File::from(xopenat(dir_fd, path, OFlag::O_RDONLY | OFlag::O_CLOEXEC)?);
    let v = json::parse_file(&mut f, Some(path), ParseFlags::MUST_BE_OBJECT)?;
    let mut info = SavedInfo {
        boot_id: Id128::NULL,
        address: Ipv4Addr::UNSPECIFIED,
        prefixlen: 0,
        leases: Value::NULL,
    };
    json::dispatch(&v, TABLE, DispatchFlags::ALLOW_EXTENSIONS, &mut info)?;
    Ok(info)
}

/// The address that a server had when it saved its leases, and the length of the prefix. A `dir_fd` of `None` is the
/// current directory.
pub fn dhcp_server_leases_file_get_server_address(
    dir_fd: Option<BorrowedFd<'_>>,
    path: &str,
) -> Result<(Ipv4Addr, u8)> {
    let info = load_leases_file(dir_fd.unwrap_or(AT_FDCWD), path)?;
    Ok((info.address, info.prefixlen))
}
