//! `/etc/resolv.conf`: reading it if it is not ours, and the ones in `/run/systemd/resolve/` that others can use.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufReader, Write as _};

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{FileStat, Mode, fchmod, fstat, stat};
use sd_basic::errno::errno_of;
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fileio::{LONG_LINE_MAX, read_stripped_line};
use sd_basic::fs_util::{SymlinkFlags, conservative_rename, symlinkat_atomic_full};
use sd_basic::label_util::{label_ops_post, label_ops_pre};
use sd_basic::log::SyntaxLocation;
use sd_basic::path_util::path_extract_filename;
use sd_basic::stat_util::{stat_inode_same, stat_inode_unmodified};
use sd_basic::string_util::first_word;
use sd_basic::tmpfile_util::{TmpfileCleanup, fopen_temporary};
use sd_basic::{log_syntax, string_table};
use sd_dns::resolve_util::{
    PRIVATE_STATIC_RESOLV_CONF, PRIVATE_STUB_RESOLV_CONF, PRIVATE_UPLINK_RESOLV_CONF,
};

use crate::dns_cache::dns_cache_flush;
use crate::dns_scope::dns_scope_is_default_route;
use crate::dns_search_domain::{
    dns_search_domain_mark_all, dns_search_domain_unlink_all, dns_search_domain_unlink_marked,
};
use crate::dns_server::{
    DnsServerType, dns_server_mark_all, dns_server_port, dns_server_reset_features_all,
    dns_server_scope, dns_server_string, dns_server_unlink_all, dns_server_unlink_marked,
    manager_parse_dns_server_string_and_warn, manager_parse_search_domains_and_warn,
    manager_set_dns_server,
};
use crate::dns_stub::DnsStubListenerMode;
use crate::manager::{manager_compile_dns_servers, manager_compile_search_domains};
use crate::prelude::*;

string_table! {
    pub enum ResolvConfMode {
        Uplink = "uplink",
        Stub = "stub",
        Static = "static",
        Foreign = "foreign",
        Missing = "missing",
    }
}

const RESOLV_CONF: &str = "/etc/resolv.conf";

/// `MAXNS` of resolv.h: as many servers does libc look at.
const MAXNS: usize = 3;

/// Warns if `/etc/resolv.conf` refers to our stub, which is turned off.
pub fn manager_check_resolv_conf(m: &Manager) -> Result {
    if m.dns_stub_listener_mode != DnsStubListenerMode::No {
        return Ok(());
    }
    let st = match stat(RESOLV_CONF) {
        Ok(st) => st,
        Err(Errno::ENOENT) => return Ok(()),
        Err(e) => return Err(log_warning_errno!(e, "Failed to stat {RESOLV_CONF}")),
    };
    if stat(PRIVATE_STATIC_RESOLV_CONF).is_ok_and(|own| stat_inode_same(&st, &own)) {
        log_warning!(
            "DNSStubListener= is disabled, but {RESOLV_CONF} is a symlink to {PRIVATE_STATIC_RESOLV_CONF} \
             which expects DNSStubListener= to be enabled."
        );
        return Err(Errno::EOPNOTSUPP);
    }
    Ok(())
}

/// Whether it is a symlink to one of ours.
fn file_is_our_own(st: &FileStat) -> bool {
    [
        PRIVATE_UPLINK_RESOLV_CONF,
        PRIVATE_STUB_RESOLV_CONF,
        PRIVATE_STATIC_RESOLV_CONF,
    ]
    .iter()
    .any(|path| stat(*path).is_ok_and(|own| stat_inode_same(st, &own)))
}

/// Takes over what the system's file says, if it exists and is not ours.
pub fn manager_read_resolv_conf(m: &mut Manager) -> Result {
    if !m.read_resolv_conf {
        return Ok(());
    }
    let st = match manager_read_resolv_conf_internal(m) {
        Ok(Some(st)) => st,
        Ok(None) => return Ok(()),
        Err(e) => {
            let servers = m.dns_servers.to_vec();
            dns_server_unlink_all(m, servers);
            let domains = m.search_domains.to_vec();
            dns_search_domain_unlink_all(m, domains);
            return Err(e);
        }
    };
    m.resolv_conf_stat = Some(st);

    // Those that did not appear in the file.
    let servers = m.dns_servers.to_vec();
    dns_server_unlink_marked(m, servers);
    let domains = m.search_domains.to_vec();
    dns_search_domain_unlink_marked(m, domains);

    // Start with the first server again. This is useful to deal with broken network managing implementations that place both the
    // servers of a VPN and the local ones in the file: with the local one we would be unable to resolve domains of the VPN.
    let first = m.dns_servers.first();
    manager_set_dns_server(m, first.as_ref());

    // The file is typically changed when the network configuration changes, which is enough of a reason to flush the cache, even if
    // the contents are the same.
    if let Some(scope) = &m.unicast_scope {
        dns_cache_flush(&mut scope.cache.borrow_mut());
    }

    // For the same reason a server may be another one than before with the same address (think 192.168.1.1).
    let servers = m.dns_servers.to_vec();
    dns_server_reset_features_all(m, servers);
    Ok(())
}

/// `None` if there is nothing new.
fn manager_read_resolv_conf_internal(m: &mut Manager) -> Result<Option<FileStat>> {
    let st = match stat(RESOLV_CONF) {
        Ok(st) => st,
        Err(Errno::ENOENT) => return Ok(None),
        Err(e) => return Err(log_warning_errno!(e, "Failed to stat {RESOLV_CONF}")),
    };
    if m.resolv_conf_stat
        .is_some_and(|old| stat_inode_unmodified(&st, &old))
        || file_is_our_own(&st)
    {
        return Ok(None);
    }

    let file: File = match open(
        RESOLV_CONF,
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd.into(),
        Err(Errno::ENOENT) => return Ok(None),
        Err(e) => return Err(log_warning_errno!(e, "Failed to open {RESOLV_CONF}")),
    };
    let st = fstat(&file).map_err(|e| log_error_errno!(e, "Failed to stat open file"))?;
    if file_is_our_own(&st) {
        return Ok(None);
    }

    dns_server_mark_all(&m.dns_servers);
    dns_search_domain_mark_all(&m.search_domains);

    let mut f = BufReader::new(file);
    let mut n = 0;
    while let Some(line) = read_stripped_line(&mut f, LONG_LINE_MAX)
        .map_err(|e| log_error_errno!(e, "Failed to read {RESOLV_CONF}"))?
    {
        n += 1;
        manager_parse_resolv_conf_line(m, &line, n);
    }
    Ok(Some(st))
}

fn manager_parse_resolv_conf_line(m: &mut Manager, line: &str, n: u32) {
    if line.is_empty() || line.starts_with(['#', ';']) {
        return;
    }
    if let Some(a) = first_word(line, "nameserver") {
        if manager_parse_dns_server_string_and_warn(m, DnsServerType::System, a).is_err() {
            log_warning!("Failed to parse DNS server address '{a}', ignoring.");
        }
    } else if let Some(a) = first_word(line, "domain").or_else(|| first_word(line, "search")) {
        // Both are added to our list.
        if manager_parse_search_domains_and_warn(m, a).is_err() {
            log_warning!("Failed to parse search domain string '{a}', ignoring.");
        }
    } else {
        let at = SyntaxLocation {
            unit: None,
            config_file: Some(RESOLV_CONF),
            config_line: n,
        };
        log_syntax!(at, LOG_DEBUG, "Ignoring resolv.conf line: {line}");
    }
}

/// Whether the server can be one that all names are looked up with.
fn is_resolv_conf_server(m: &Manager, s: &DnsServer) -> bool {
    let name = dns_server_string(s);
    // resolv.conf doesn't support any other port.
    if dns_server_port(s) != 53 {
        log_debug!(
            "DNS server {name} with non-standard UDP port number, suppressing from generated resolv.conf."
        );
        return false;
    }
    // Neither can it express that a server is for some domains only. To send unrelated ones there would violate privacy, will most
    // probably fail, and add unnecessary load.
    if dns_server_scope(m, s).is_some_and(|scope| !dns_scope_is_default_route(&scope)) {
        log_debug!(
            "Scope of DNS server {name} has only route-only domains, not using as global name server"
        );
        return false;
    }
    true
}

fn resolv_conf_search(domains: &IndexSet<DnsName>) -> String {
    // The root makes sure that a hostname which is a fully qualified domain name does not imply a search domain.
    let names: Vec<&str> = domains.iter().map(|d| &**d).collect();
    let names = if names.is_empty() {
        ".".to_owned()
    } else {
        names.join(" ")
    };
    format!("search {names}\n")
}

fn uplink_resolv_conf_contents(
    m: &Manager,
    dns: &[Rc<DnsServer>],
    domains: &IndexSet<DnsName>,
) -> String {
    let mut s = format!(
        "# This is {PRIVATE_UPLINK_RESOLV_CONF} managed by man:systemd-resolved(8).
# Do not edit.
#
# This file might be symlinked as /etc/resolv.conf. If you're looking at
# /etc/resolv.conf and seeing this text, you have followed the symlink.
#
# This is a dynamic resolv.conf file for connecting local clients directly to
# all known uplink DNS servers. This file lists all configured search domains.
#
# Third party programs should typically not access this file directly, but only
# through the symlink at /etc/resolv.conf. To manage man:resolv.conf(5) in a
# different way, replace this symlink by a static file or a different symlink.
#
# See man:systemd-resolved.service(8) for details about the supported modes of
# operation for /etc/resolv.conf.

"
    );

    if dns.is_empty() {
        s += "# No DNS servers known.\n";
    }
    for (i, server) in dns
        .iter()
        .filter(|d| is_resolv_conf_server(m, d))
        .enumerate()
    {
        if i == MAXNS {
            s += "# Too many DNS servers configured, the following entries may be ignored.\n";
        }
        let _ = writeln!(s, "nameserver {}", dns_server_string(server));
    }
    s + &resolv_conf_search(domains)
}

fn stub_resolv_conf_contents(domains: &IndexSet<DnsName>) -> String {
    format!(
        "# This is {PRIVATE_STUB_RESOLV_CONF} managed by man:systemd-resolved(8).
# Do not edit.
#
# This file might be symlinked as /etc/resolv.conf. If you're looking at
# /etc/resolv.conf and seeing this text, you have followed the symlink.
#
# This is a dynamic resolv.conf file for connecting local clients to the
# internal DNS stub resolver of systemd-resolved. This file lists all
# configured search domains.
#
# Run \"resolvectl status\" to see details about the uplink DNS servers
# currently in use.
#
# Third party programs should typically not access this file directly, but only
# through the symlink at /etc/resolv.conf. To manage man:resolv.conf(5) in a
# different way, replace this symlink by a static file or a different symlink.
#
# See man:systemd-resolved.service(8) for details about the supported modes of
# operation for /etc/resolv.conf.

nameserver 127.0.0.53
options edns0 trust-ad
{}",
        resolv_conf_search(domains)
    )
}

/// A new file that is to replace the one at `path`. It is removed unless that happens.
fn new_file(path: &str, contents: &str) -> Result<TmpfileCleanup<'static>> {
    label_ops_pre(AT_FDCWD, path, libc::S_IFREG)
        .and_then(|()| {
            let r = fopen_temporary(path);
            let name = r.as_ref().map_or(path, |(_, t)| t);
            let labelled = label_ops_post(AT_FDCWD, name, r.is_ok());
            let (f, t) = r?;
            let temp = TmpfileCleanup::new(AT_FDCWD, Some(t));
            labelled.map(|()| (f, temp))
        })
        .map_err(|e| log_warning_errno!(e, "Failed to open new {path} for writing, ignoring"))
        .and_then(|(mut f, temp)| {
            let _ = fchmod(&f, Mode::from_bits_truncate(0o644));
            match f.write_all(contents.as_bytes()) {
                Ok(()) => Ok(temp),
                Err(e) => Err(log_warning_errno!(
                    errno_of(&e),
                    "Failed to write new {path}, ignoring"
                )),
            }
        })
}

/// A file that did not get into place is left alone afterwards, as in C.
fn move_in_place(mut temp: TmpfileCleanup<'_>, path: &str) -> Result {
    let r = conservative_rename(temp.path().unwrap_or_default(), path);
    temp.disarm();
    r.map(drop)
}

pub fn manager_write_resolv_conf(m: &mut Manager) -> Result {
    // Has to come before we compile what we know.
    let _ = manager_read_resolv_conf(m);

    let dns = manager_compile_dns_servers(m)
        .map_err(|e| log_warning_errno!(e, "Failed to compile list of DNS servers, ignoring"))?;
    let domains = manager_compile_search_domains(m, Some(false))
        .map_err(|e| log_warning_errno!(e, "Failed to compile list of search domains, ignoring"))?;

    let uplink = new_file(
        PRIVATE_UPLINK_RESOLV_CONF,
        &uplink_resolv_conf_contents(m, &dns, &domains),
    )?;

    if m.dns_stub_listener_mode != DnsStubListenerMode::No {
        let stub = new_file(
            PRIVATE_STUB_RESOLV_CONF,
            &stub_resolv_conf_contents(&domains),
        )?;
        if let Err(e) = move_in_place(stub, PRIVATE_STUB_RESOLV_CONF) {
            log_warning_errno!(
                e,
                "Failed to move new {PRIVATE_STUB_RESOLV_CONF} into place, ignoring"
            );
        }
    } else {
        let name = path_extract_filename(PRIVATE_UPLINK_RESOLV_CONF).map_err(|e| {
            log_warning_errno!(
                e,
                "Failed to extract filename from path '{PRIVATE_UPLINK_RESOLV_CONF}', ignoring"
            )
        })?;
        let label = SymlinkFlags::LABEL;
        if let Err(e) = symlinkat_atomic_full(&name, AT_FDCWD, PRIVATE_STUB_RESOLV_CONF, label) {
            log_warning_errno!(e, "Failed to symlink {PRIVATE_STUB_RESOLV_CONF}, ignoring");
        }
    }

    move_in_place(uplink, PRIVATE_UPLINK_RESOLV_CONF).map_err(|e| {
        log_warning_errno!(
            e,
            "Failed to move new {PRIVATE_UPLINK_RESOLV_CONF} into place"
        )
    })
}

/// Which file `/etc/resolv.conf` is.
pub fn resolv_conf_mode() -> Result<ResolvConfMode> {
    let system_st = match stat(RESOLV_CONF) {
        Ok(st) => st,
        Err(Errno::ENOENT) => return Ok(ResolvConfMode::Missing),
        Err(e) => return Err(e),
    };
    for (mode, path) in [
        (ResolvConfMode::Uplink, PRIVATE_UPLINK_RESOLV_CONF),
        (ResolvConfMode::Stub, PRIVATE_STUB_RESOLV_CONF),
        (ResolvConfMode::Static, PRIVATE_STATIC_RESOLV_CONF),
    ] {
        match stat(path) {
            Ok(st) if stat_inode_same(&system_st, &st) => return Ok(mode),
            Ok(_) | Err(Errno::ENOENT) => {}
            Err(e) => {
                log_debug_errno!(e, "Failed to stat() {path}, ignoring");
            }
        }
    }
    Ok(ResolvConfMode::Foreign)
}

#[cfg(test)]
#[path = "tests/resolv_conf.rs"]
mod tests;
