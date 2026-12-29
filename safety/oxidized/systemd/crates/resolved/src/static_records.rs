//! Records from the `.rr` files in `systemd/resolve/static.d/`, which are JSON as we serialize records elsewhere.
//!
//! This is an alternative to `/etc/hosts` that has all types of records, and not one to zone files: a name says nothing about
//! those below it.

use std::collections::HashMap;
use std::fs::File;

use nix::fcntl::OFlag;
use sd_basic::conf_files::{ConfFile, ConfFilesFlags, conf_files_list_strv_full};
use sd_basic::constants::conf_paths;
use sd_basic::fd_util::fd_reopen;
use sd_basic::log::SyntaxLocation;
use sd_basic::log_syntax_errno;
use sd_basic::stat_util::InodeUnmodifiedKey;
use sd_basic::time::usec_add;
use sd_dns::dns_answer::{DnsAnswerFlags, dns_answer_add};
use sd_dns::dns_question::dns_question_first_name;
use sd_dns::dns_rr::dns_resource_record_from_json;
use sd_varlink::json::{Kind, ParseFlags, Value, parse_file};

use crate::prelude::*;

/// Recheck static records at most once every 2s.
const STATIC_RECORDS_RECHECK_USEC: Usec = 2 * USEC_PER_SEC;

type StaticRecords = HashMap<DnsName, DnsAnswer>;

fn load_static_record_file_item(rj: &Value, records: &mut StaticRecords) -> Result {
    let rr = dns_resource_record_from_json(rj)
        .map_err(|r| log_error_errno!(r, "Failed to parse DNS record from JSON"))?;

    let a = records.entry(DnsName::from(rr.key.name())).or_default();
    dns_answer_add(a, &rr, 0, DnsAnswerFlags::AUTHENTICATED, None)
        .map_err(|r| log_error_errno!(r, "Failed to append RR to DNS answer"))?;

    log_debug!("Added static resource record: {rr}");
    Ok(())
}

fn load_static_record_file(
    cf: &ConfFile,
    records: &mut StaticRecords,
    stats: &mut IndexSet<InodeUnmodifiedKey>,
) {
    let (Some(fd), Some(st)) = (&cf.fd, &cf.st) else {
        return;
    };

    // Have we seen this file before? Then loading it again wouldn't have any effect. (Masking has been applied before.)
    if !stats.insert(InodeUnmodifiedKey::from(st)) {
        return;
    }

    let j = match fd_reopen(fd.as_fd(), OFlag::O_RDONLY | OFlag::O_CLOEXEC) {
        Ok(fd) => parse_file(&mut File::from(fd), Some(&cf.result), ParseFlags::empty()),
        Err(r) => {
            log_warning_errno!(r, "Failed to parse JSON file '{}', skipping", cf.result);
            return;
        }
    };

    match j {
        Err(e) if e.line > 0 => {
            log_syntax_errno!(
                SyntaxLocation {
                    unit: None,
                    config_file: Some(&cf.result),
                    config_line: e.line,
                },
                LOG_WARNING,
                e.errno,
                "Failed to parse JSON, skipping"
            );
        }
        Err(e) => {
            log_warning_errno!(
                e.errno,
                "Failed to parse JSON file '{}', skipping",
                cf.result
            );
        }
        Ok(j) => match j.kind() {
            Kind::Array(items) => {
                for i in items {
                    let _ = load_static_record_file_item(i, records);
                }
            }
            Kind::Object(_) => {
                let _ = load_static_record_file_item(&j, records);
            }
            _ => log_warning!(
                "JSON file '{}' contains neither array nor object, skipping.",
                cf.result
            ),
        },
    }
}

fn manager_static_records_read(m: &mut Manager, directories: &[String]) -> Result {
    let ts = m.now(CLOCK_BOOTTIME);

    // See if we checked the static records db recently already.
    if m.static_records_last != USEC_INFINITY
        && usec_add(m.static_records_last, STATIC_RECORDS_RECHECK_USEC) > ts
    {
        return Ok(());
    }

    m.static_records_last = ts;

    let files = conf_files_list_strv_full(
        Some(".rr"),
        None,
        ConfFilesFlags::REGULAR | ConfFilesFlags::FILTER_MASKED | ConfFilesFlags::WARN,
        directories,
    )
    .map_err(|r| log_error_errno!(r, "Failed to enumerate static record drop-ins"))?;

    // Let's suppress reloads if nothing changed.
    let is_unchanged = m.static_records_stat.len() == files.len()
        && files.iter().filter_map(|f| f.st.as_ref()).all(|st| {
            m.static_records_stat
                .contains(&InodeUnmodifiedKey::from(st))
        });
    if is_unchanged {
        log_debug!("No static record files changed, not re-reading.");
        return Ok(());
    }

    let mut records = StaticRecords::new();
    let mut stats = IndexSet::new();
    for f in &files {
        load_static_record_file(f, &mut records, &mut stats);
    }

    m.static_records = records;
    m.static_records_stat = stats;
    Ok(())
}

/// `None` if there is nothing about the name.
pub fn manager_static_records_lookup(
    m: &mut Manager,
    q: &DnsQuestion,
) -> Result<Option<DnsAnswer>> {
    manager_static_records_lookup_internal(m, q, &conf_paths("systemd/resolve/static.d/"))
}

fn manager_static_records_lookup_internal(
    m: &mut Manager,
    q: &DnsQuestion,
    directories: &[String],
) -> Result<Option<DnsAnswer>> {
    if !m.read_static_records {
        return Ok(None);
    }

    let _ = manager_static_records_read(m, directories);

    Ok(dns_question_first_name(q).and_then(|n| m.static_records.get(&DnsName::from(n)).cloned()))
}

pub fn manager_static_records_flush(m: &mut Manager) {
    m.static_records = StaticRecords::new();
    m.static_records_stat = IndexSet::new();
}

#[cfg(test)]
#[path = "tests/static_records.rs"]
mod tests;
