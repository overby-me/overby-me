//! systemd-ssh-generator: `src/ssh-generator/ssh-generator.c`
//!
//! Hosts can use SSH with the containers and VMs they started without waiting for networking, thanks to the sockets that
//! this binds SSH to.

sd_basic::link_shared_library!();

mod ssh_util;

use std::ffi::OsString;
use std::io::Write;
use std::process::ExitCode;

use nix::unistd::{AccessFlags, access};
use sd_basic::creds_util::read_credential_with_decryption;
use sd_basic::errno::errno_is_fs_write_refused;
use sd_basic::fileio::read_stripped_line;
use sd_basic::install::{SearchFlags, unit_file_exists_full};
use sd_basic::parse_util::parse_boolean;
use sd_basic::path_lookup::{LookupPathsFlags, lookup_paths_init_or_warn};
use sd_basic::path_util::{find_executable, path_join};
use sd_basic::proc_cmdline::{
    ProcCmdlineFlags, proc_cmdline_key_streq, proc_cmdline_parse, proc_cmdline_value_missing,
};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::socket_netlink::socket_address_parse;
use sd_basic::socket_util::{socket_address_print, vsock_cid_is_regular};
use sd_basic::special::SPECIAL_SOCKETS_TARGET;
use sd_basic::strv::strv_sort_uniq;
use sd_basic::virt::{Virtualization, detect_container, detect_virtualization};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_warning_errno, log_warning_errno_field,
};
use sd_shared::generator::{
    generator_add_symlink, generator_add_symlink_full, generator_open_unit_file, generator_setup,
};
use sd_shared::main_func::main_function;
use sd_shared::unit_write;

use ssh_util::{vsock_get_local_cid_or_warn, vsock_open_or_warn};

const LINE_MAX: usize = 2048;

struct Generator {
    dest: String,
    auto: bool,
    listen_extra: Vec<String>,
    sshd_binary: String,
    found_sshd_template_unit: Option<String>,
    generated_sshd_template_unit: Option<String>,
}

fn ret_gather(ret: &mut Result, r: Result) {
    if ret.is_ok() {
        *ret = r;
    }
}

impl Generator {
    /// Adds a socket that was asked for. What makes no sense is ignored.
    fn add_listen(&mut self, value: &str) -> Result {
        match socket_address_parse(value) {
            Ok(sa) => {
                let s = socket_address_print(&sa)
                    .map_err(|e| log_error_errno!(e, "Failed to format socket address"))?;
                self.listen_extra.push(s);
            }
            Err(e) => {
                log_warning_errno_field!(
                    e,
                    "Failed to parse systemd.ssh_listen= expression, ignoring: {value}"
                );
            }
        }
        Ok(())
    }

    fn parse_proc_cmdline_item(&mut self, key: &str, value: Option<&str>) -> Result {
        if proc_cmdline_key_streq(key, "systemd.ssh_auto") {
            match value.map_or(Ok(true), parse_boolean) {
                Ok(b) => self.auto = b,
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Failed to parse systemd.ssh_auto switch \"{}\", ignoring",
                        value.unwrap_or_default()
                    );
                }
            }
        } else if proc_cmdline_key_streq(key, "systemd.ssh_listen")
            && !proc_cmdline_value_missing(key, value)
        {
            self.add_listen(value.unwrap_or_default())?;
        }
        Ok(())
    }

    fn parse_credentials(&mut self) -> Result {
        let Some(b) = read_credential_with_decryption("ssh.listen")? else {
            return Ok(());
        };
        let mut f = b.as_slice();
        loop {
            let before = f;
            match read_stripped_line(&mut f, LINE_MAX) {
                Ok(None) => return Ok(()),
                // The manager would ignore the setting. Do not listen at the path that is left of this one.
                Ok(Some(item)) if str::from_utf8(&before[..before.len() - f.len()]).is_err() => {
                    log_warning_errno_field!(
                        Errno::EINVAL,
                        "Failed to parse systemd.ssh_listen= expression, ignoring: {item}"
                    );
                }
                Ok(Some(item)) if item.starts_with('#') => {}
                Ok(Some(item)) => self.add_listen(&item)?,
                Err(e) => {
                    log_error_errno!(e, "Failed to parse credential 'ssh.listen'");
                    return Ok(());
                }
            }
        }
    }

    fn make_sshd_template_unit(&mut self, template: &str) -> Result {
        // The unit that the system has already is as good, under the name we want to use.
        if let Some(found) = &self.found_sshd_template_unit {
            return generator_add_symlink_full(&self.dest, template, None, found, None);
        }

        let generated = match &self.generated_sshd_template_unit {
            Some(generated) => generated,
            None => {
                // The name is generic, as this is for both AF_UNIX and AF_VSOCK.
                let name = "sshd-generated@.service";
                let mut f = generator_open_unit_file(&self.dest, None, name)?;
                let path = self
                    .generated_sshd_template_unit
                    .insert(path_join(&[&self.dest, name]));

                // sshd reads AuthorizedKeysFile= after it has dropped its privileges, and then cannot read the credential
                // (mode 0400) unless root logs in. Hence the copy with mode 0444 in a runtime directory.
                unit_write!(
                    &mut f,
                    "[Unit]\n\
                     Description=OpenSSH Per-Connection Server Daemon\n\
                     Documentation=man:systemd-ssh-generator(8) man:sshd(8)\n\
                     \n\
                     [Service]\n\
                     ExecStartPre=systemd-tmpfiles --create --inline 'f^ /run/sshd-generated-%i/authorized_keys 0444 root root - ssh.ephemeral-authorized_keys-all'\n\
                     ExecStart=-{} -i -o \"AuthorizedKeysFile /run/sshd-generated-%i/authorized_keys .ssh/authorized_keys\"\n\
                     StandardInput=socket\n\
                     ImportCredential=ssh.ephemeral-authorized_keys-all\n\
                     RuntimeDirectory=sshd-generated-%i\n",
                    self.sshd_binary
                );
                f.flush()
                    .map_err(|e| log_error_errno!(e, "Failed to write sshd template"))?;
                path
            }
        };
        generator_add_symlink_full(&self.dest, template, None, generated, None)
    }

    fn write_socket_unit(
        &self,
        unit: &str,
        listen_stream: &str,
        comment: &str,
        extra: &str,
        with_ssh_access_target_dependency: bool,
    ) -> Result {
        let mut f = generator_open_unit_file(&self.dest, None, unit)?;
        unit_write!(
            &mut f,
            "[Unit]\n\
             Description=OpenSSH Server Socket (systemd-ssh-generator, {comment})\n\
             Documentation=man:systemd-ssh-generator(8)\n"
        );
        // The milestone for sockets that can be reached from elsewhere.
        if with_ssh_access_target_dependency {
            unit_write!(
                &mut f,
                "Wants=ssh-access.target\nBefore=ssh-access.target\n"
            );
        }
        unit_write!(
            &mut f,
            "\n[Socket]\n\
             ListenStream={listen_stream}\n\
             Accept=yes\n\
             PollLimitIntervalSec=30s\n\
             PollLimitBurst=50\n\
             {extra}"
        );
        f.flush()
            .map_err(|e| log_error_errno!(e, "Failed to write {comment} SSH socket unit"))?;
        generator_add_symlink(&self.dest, SPECIAL_SOCKETS_TARGET, "wants", unit)
    }

    fn add_vsock_socket(&mut self) -> Result {
        let v = detect_virtualization()
            .map_err(|e| log_error_errno!(e, "Failed to detect if we run in a VM"))?;
        // A container inside of a VM is not reachable this way.
        if !v.is_vm() {
            log_debug!("Not running in a VM, not listening on AF_VSOCK.");
            return Ok(());
        }
        if vsock_open_or_warn()?.is_none() {
            return Ok(());
        }
        // To tell users how to connect to this VM.
        let Some(local_cid) = vsock_get_local_cid_or_warn()? else {
            return Ok(());
        };

        self.make_sshd_template_unit("sshd-vsock@.service")?;
        self.write_socket_unit(
            "sshd-vsock.socket",
            "vsock::22",
            "AF_VSOCK",
            "ExecStartPost=-/usr/lib/systemd/systemd-ssh-issue make-vsock\n\
             ExecStopPre=-/usr/lib/systemd/systemd-ssh-issue rm-vsock\n",
            true,
        )?;

        if vsock_cid_is_regular(local_cid) {
            log_debug!(
                "Binding SSH to AF_VSOCK vsock::22.\n→ connect via 'ssh vsock/{local_cid}' from host"
            );
        } else {
            log_debug!("Binding SSH to AF_VSOCK vsock::22.");
        }
        Ok(())
    }

    fn add_local_unix_socket(&mut self) -> Result {
        self.make_sshd_template_unit("sshd-unix-local@.service")?;
        self.write_socket_unit(
            "sshd-unix-local.socket",
            "/run/ssh-unix-local/socket",
            "AF_UNIX Local",
            "",
            false,
        )?;
        log_debug!(
            "Binding SSH to AF_UNIX socket /run/ssh-unix-local/socket.\n→ connect via 'ssh .host' locally"
        );
        Ok(())
    }

    fn add_export_unix_socket(&mut self) -> Result {
        let v = detect_container()
            .map_err(|e| log_error_errno!(e, "Failed to detect if we run in a container"))?;
        if v == Virtualization::None {
            log_debug!("Not running in container, not listening on /run/host/unix-export/ssh");
            return Ok(());
        }

        match access("/run/host/unix-export/", AccessFlags::W_OK) {
            Ok(()) => {}
            Err(Errno::ENOENT) => {
                log_debug!(
                    "Container manager does not provide /run/host/unix-export/ mount, not binding AF_UNIX socket there."
                );
                return Ok(());
            }
            Err(e) if errno_is_fs_write_refused(e) => {
                log_debug!(
                    "Container manager does not provide write access to /run/host/unix-export/, not binding AF_UNIX socket there."
                );
                return Ok(());
            }
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Unable to check if /run/host/unix-export exists"
                ));
            }
        }

        self.make_sshd_template_unit("sshd-unix-export@.service")?;
        self.write_socket_unit(
            "sshd-unix-export.socket",
            "/run/host/unix-export/ssh",
            "AF_UNIX Export",
            "",
            true,
        )?;
        log_debug!(
            "Binding SSH to AF_UNIX socket /run/host/unix-export/ssh\n→ connect via 'ssh unix/run/systemd/nspawn/???/unix-export/ssh' from host"
        );
        Ok(())
    }

    fn add_extra_sockets(&mut self) -> Result {
        for (i, listen) in self.listen_extra.clone().iter().enumerate() {
            let suffix = match i {
                0 => String::new(),
                i => format!("-{}", i + 1),
            };
            self.make_sshd_template_unit(&format!("sshd-extra{suffix}@.service"))?;
            let unit = format!("sshd-extra{suffix}.socket");
            self.write_socket_unit(&unit, listen, listen, "", true)?;
            log_debug!("Binding SSH to socket {listen}.");
        }
        Ok(())
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the type that main_function() takes"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    let directories = generator_setup(&argv)?;
    let mut g = Generator {
        dest: directories.dest,
        auto: true,
        listen_extra: Vec::new(),
        sshd_binary: String::new(),
        found_sshd_template_unit: None,
        generated_sshd_template_unit: None,
    };

    let parsed = proc_cmdline_parse(
        |key, value| g.parse_proc_cmdline_item(key, value),
        ProcCmdlineFlags::empty(),
    );
    if let Err(e) = parsed {
        log_warning_errno!(e, "Failed to parse kernel command line, ignoring");
    }
    let _ = g.parse_credentials();
    strv_sort_uniq(&mut g.listen_extra);

    if !g.auto && g.listen_extra.is_empty() {
        log_debug!("Disabling SSH generator logic, because it has been turned off explicitly.");
        return Ok(0);
    }

    g.sshd_binary = match find_executable("sshd") {
        Ok(p) => p,
        Err(Errno::ENOENT) => {
            log_debug!("Disabling SSH generator logic, since sshd is not installed.");
            return Ok(0);
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to determine if sshd is installed"
            ));
        }
    };

    let scope = RuntimeScope::System;
    let lp = lookup_paths_init_or_warn(scope, LookupPathsFlags::EXCLUDE_GENERATED, None)?;
    g.found_sshd_template_unit = unit_file_exists_full(
        scope,
        &lp,
        SearchFlags::FOLLOW_CONFIG_SYMLINKS,
        "sshd@.service",
    )
    .map_err(|e| log_error_errno!(e, "Unable to detect if sshd@.service exists"))?;

    let mut r = g.add_extra_sockets();
    if g.auto {
        ret_gather(&mut r, g.add_vsock_socket());
        ret_gather(&mut r, g.add_local_unix_socket());
        ret_gather(&mut r, g.add_export_unix_socket());
    }
    r.map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}
