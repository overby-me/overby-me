//! The verbs about the keys that records are signed with.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsFd;

use nix::fcntl::OFlag;
use sd_basic::creds_util::open_credentials_dir;
use sd_basic::dirent_util::Dirent;
use sd_basic::errno::errno_of;
use sd_basic::fs_util::xopenat;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::hexdecoct::{base64mem, unbase64mem};
use sd_basic::log::LOG_DEBUG;
use sd_basic::path_util::{filename_is_valid, path_extract_filename};
use sd_basic::recurse_dir::{RecurseDirFlags, readdir_all};
use sd_basic::{Errno, Result, log_error_errno};
use sd_bus::Bus;
use sd_bus_shared::bus_locator::bus_call_method;
use sd_bus_shared::bus_util::bus_log_parse_error;
use sd_shared::crypto_util::{dlopen_libcrypto, openssl_pubkey_from_pem, openssl_pubkey_to_pem};
use sd_shared::format_table::{Cell, Table};
use sd_shared::log_error_synthetic;

use crate::verbs::print_list;
use crate::{Context, failed, gather};

/// The start of the key without the frame of PEM, short enough for a table.
fn abbreviate_key(pem: &str) -> Result<String> {
    dlopen_libcrypto(LOG_DEBUG)?;
    let key = openssl_pubkey_from_pem(pem.as_bytes())
        .map_err(|e| log_error_errno!(e, "Failed to parse PEM"))?;
    let der = openssl_pubkey_to_pem(&key).and_then(|pem| {
        let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
        unbase64mem(body)
    });
    let Ok(der) = der else {
        return Err(log_error_synthetic!(
            Errno::ENOTRECOVERABLE,
            "Failed to encode key as DER."
        ));
    };
    let mut h = base64mem(&der[..der.len().min(64)]);
    if der.len() > 64 {
        h.push_str(glyph(Glyph::Ellipsis));
    }
    Ok(h)
}

pub fn verb_list_signing_keys(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus()?;
    let reply = bus_call_method(&bus, &c.bus_mgr(), "ListSigningKeys", &())
        .map_err(|e| failed(&e, "Failed to list signing keys"))?;

    let mut table = Table::new(&["name", "key"]);
    for (name, pem, _) in reply
        .read::<Vec<(&str, &str, u64)>>()
        .map_err(bus_log_parse_error)?
    {
        let key = if c.json_format_flags.enabled() {
            pem.to_owned()
        } else {
            abbreviate_key(pem)?
        };
        table.add_many([Cell::string(name), Cell::string(key)]);
    }
    print_list(c, &mut table, "signing keys")
}

pub fn verb_get_signing_key(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus()?;
    let default = ["local.public".to_owned()];
    let keys = if args.len() >= 2 {
        &args[1..]
    } else {
        &default[..]
    };

    let mut ret = Ok(0);
    for k in keys {
        let reply = match bus_call_method(&bus, &c.bus_mgr(), "GetSigningKey", &(k.as_str(),)) {
            Ok(reply) => reply,
            Err(e) => {
                gather(
                    &mut ret,
                    Err(failed(&e, format!("Failed to get signing key '{k}'"))),
                );
                continue;
            }
        };
        match reply.read_args::<(&str, u64)>() {
            Ok((pem, _)) => {
                print!("{pem}");
                if !pem.ends_with('\n') {
                    println!();
                }
                let _ = sd_basic::stdio::stdout().flush();
            }
            Err(e) => gather(&mut ret, Err(bus_log_parse_error(e))),
        }
    }
    ret
}

fn add_signing_key_one(c: &Context, bus: &Bus, name: &str, key: &mut dyn Read) -> Result<i32> {
    let mut pem = Vec::new();
    key.read_to_end(&mut pem)
        .map_err(|e| errno_of(&e))
        .and_then(|_| {
            if pem.contains(&0) {
                Err(Errno::EBADMSG)
            } else {
                Ok(())
            }
        })
        .map_err(|e| log_error_errno!(e, "Failed to read key '{name}'"))?;
    let pem = String::from_utf8_lossy(&pem);
    bus_call_method(
        bus,
        &c.bus_mgr(),
        "AddSigningKey",
        &(name, pem.as_ref(), 0u64),
    )
    .map(|_| 0)
    .map_err(|e| failed(&e, format!("Failed to add signing key '{name}'")))
}

pub fn verb_add_signing_key(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus()?;

    if args.len() < 2 || args[1] == "-" {
        let name = c.key_name.as_deref().ok_or_else(|| {
            log_error_synthetic!(
                Errno::EINVAL,
                "Key name must be specified via --key-name= when reading key from standard input, refusing."
            )
        })?;
        return add_signing_key_one(c, &bus, name, &mut std::io::stdin());
    }
    if args.len() >= 3 && c.key_name.is_some() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--key-name= is not supported if multiple signing keys are specified, refusing."
        ));
    }

    let mut ret = Ok(0);
    for k in &args[1..] {
        if k == "-" {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Refusing to read from standard input if multiple keys are specified."
            ));
        }
        let r = c
            .key_name
            .clone()
            .map_or_else(|| path_extract_filename(k), Ok)
            .map_err(|e| log_error_errno!(e, "Failed to extract filename from path '{k}'"))
            .and_then(|name| {
                let mut f =
                    File::open(k).map_err(|e| log_error_errno!(e, "Failed to open '{k}'"))?;
                add_signing_key_one(c, &bus, &name, &mut f)
            });
        gather(&mut ret, r);
    }
    ret
}

/// The directory of the credentials and the names of the files in it, `None` if we were given none.
pub fn enumerate_credentials() -> Result<Option<(std::os::fd::OwnedFd, Vec<String>)>> {
    let fd = match open_credentials_dir() {
        Err(Errno::ENXIO | Errno::ENOENT) => return Ok(None),
        r => r.map_err(|e| log_error_errno!(e, "Failed to open credentials directory"))?,
    };
    let flags = RecurseDirFlags::SORT | RecurseDirFlags::IGNORE_DOT | RecurseDirFlags::ENSURE_TYPE;
    let names = readdir_all(fd.as_fd(), flags)
        .map_err(|e| log_error_errno!(e, "Failed to enumerate credentials"))?
        .iter()
        .filter(|de| de.kind == libc::DT_REG)
        .filter_map(Dirent::name)
        .map(str::to_owned)
        .collect();
    Ok(Some((fd, names)))
}

pub fn add_signing_keys_from_credentials(c: &Context) -> Result<i32> {
    let Some((fd, names)) = enumerate_credentials()? else {
        return Ok(0);
    };
    let mut ret = Ok(0);
    let mut bus = None;
    for name in &names {
        let Some(e) = name
            .strip_prefix("home.add-signing-key.")
            .filter(|e| filename_is_valid(e))
        else {
            continue;
        };
        if bus.is_none() {
            bus = Some(c.acquire_bus()?);
        }
        let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
        let r = xopenat(fd.as_fd(), name, flags)
            .map_err(|e| log_error_errno!(e, "Failed to open credential '{name}'"))
            .and_then(|f| {
                let bus = bus.as_ref().ok_or(Errno::ENOTCONN)?;
                add_signing_key_one(c, bus, e, &mut File::from(f))
            });
        gather(&mut ret, r);
    }
    ret
}

pub fn verb_remove_signing_key(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus()?;
    let mut r = Ok(0);
    for k in &args[1..] {
        gather(
            &mut r,
            bus_call_method(&bus, &c.bus_mgr(), "RemoveSigningKey", &(k.as_str(), 0u64))
                .map(|_| 0)
                .map_err(|e| failed(&e, format!("Failed to remove signing key '{k}'"))),
        );
    }
    r
}
