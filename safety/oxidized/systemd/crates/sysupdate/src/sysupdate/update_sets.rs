//! Puts the instances of all transfers together to versions.

use std::rc::Rc;

use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::string_util::strverscmp_improved;
use sd_basic::{Result, log_info};

use crate::sysupdate_instance::Instance;
use crate::sysupdate_resource::{Resource, resource_find_instance};
use crate::sysupdate_transfer::Transfer;
use crate::sysupdate_update_set::{UpdateSet, update_set_cmp};
use crate::sysupdate_update_set_flags::UpdateSetFlags as F;

use super::context::Context;

fn resource_of(t: &Transfer, flags: F) -> &Resource {
    if flags == F::AVAILABLE {
        &t.source
    } else {
        &t.target
    }
}

/// The newest version that is older than the boundary.
fn find_next_version(c: &Context, flags: F, boundary: Option<&str>) -> Option<String> {
    let mut cursor: Option<&str> = None;
    for t in &c.transfers {
        // The newest instance comes first.
        let older = resource_of(t, flags)
            .instances
            .iter()
            .map(|i| i.version())
            .find(|v| boundary.is_none_or(|b| strverscmp_improved(v, b).is_lt()));
        if let Some(v) = older
            && cursor.is_none_or(|c| strverscmp_improved(v, c).is_gt())
        {
            cursor = Some(v);
        }
        // If this transfer has no such version, then others may have one, but it would be incomplete, and these are not
        // offered, see below.
        if flags == F::AVAILABLE && cursor.is_none() {
            break;
        }
    }
    cursor.map(str::to_string)
}

/// The instances of a version. `None` if it shall be skipped.
fn find_instances(c: &Context, flags: F, version: &str) -> Option<(Vec<Option<Rc<Instance>>>, F)> {
    let mut instances = Vec::with_capacity(c.transfers.len());
    let mut extra_flags = F::empty();
    for t in &c.transfers {
        let found = resource_find_instance(resource_of(t, flags), version);
        if found.is_none() {
            // Parts of the OS are missing in an incomplete update, so do not offer it at all.
            if flags == F::AVAILABLE {
                return None;
            }
            // But an incomplete installation is an installation. Otherwise the OS that is running might be deleted,
            // see https://github.com/systemd/systemd/issues/33339.
            if !extra_flags.intersects(F::PARTIAL | F::PENDING) {
                extra_flags |= F::INCOMPLETE;
            }
        }
        if t.min_version
            .as_ref()
            .is_some_and(|min| strverscmp_improved(min, version).is_gt())
        {
            extra_flags |= F::OBSOLETE;
        }
        if t.protected_versions.iter().any(|v| v == version) {
            extra_flags |= F::PROTECTED;
        }
        // An instance is either partial or pending, but a version can have both kinds. Neither counts as incomplete.
        if let Some(i) = &found {
            if i.is_partial {
                extra_flags = (extra_flags | F::PARTIAL) - F::INCOMPLETE;
            }
            if i.is_pending {
                extra_flags = (extra_flags | F::PENDING) - F::INCOMPLETE;
            }
        }
        instances.push(found);
    }
    Some((instances, extra_flags))
}

/// Adds what we have learned about a version that was installed or is available.
pub fn context_discover_update_sets_by_flag(c: &mut Context, flags: F) {
    let mut boundary: Option<String> = None;
    let mut newest_found = false;

    while let Some(version) = find_next_version(c, flags, boundary.as_deref()) {
        boundary = Some(version.clone());
        let Some((instances, extra_flags)) = find_instances(c, flags, &version) else {
            continue;
        };

        let known = c
            .update_sets
            .iter()
            .position(|u| strverscmp_improved(&u.version, &version).is_eq());
        if let Some(n) = known {
            let u = &mut c.update_sets[n];
            // Now we may know the instances that were missing.
            if u.flags.intersects(F::INCOMPLETE | F::PARTIAL | F::PENDING) {
                for (old, new) in u.instances.iter_mut().zip(instances) {
                    if old.is_none() {
                        *old = new;
                    }
                }
            }
            u.flags |= flags | extra_flags;

            // An incomplete installation of the newest version can be repaired if it is available, so it is a candidate
            // unless there is another one.
            if u.flags
                .contains(F::NEWEST | F::INSTALLED | F::INCOMPLETE | F::AVAILABLE)
                && !u.flags.contains(F::OBSOLETE)
            {
                c.candidate = c.candidate.or(Some(n));
            }
            newest_found = true;
            continue;
        }

        let mut us_flags = flags | extra_flags;
        if !newest_found {
            us_flags |= F::NEWEST;
        }
        newest_found = true;
        let n = c.update_sets.len();
        c.update_sets.push(UpdateSet {
            flags: us_flags,
            version,
            instances,
        });
        if us_flags.contains(F::NEWEST | F::INSTALLED) {
            c.newest_installed = Some(n);
        }
        // The newest version that is available, but not obsolete, and not installed. It may be partial or pending.
        if us_flags & (F::NEWEST | F::INSTALLED | F::AVAILABLE | F::OBSOLETE)
            == F::NEWEST | F::AVAILABLE
        {
            c.candidate = Some(n);
        }
    }

    let Some(newest) = c.newest_installed else {
        return;
    };
    let newest_installed = &c.update_sets[newest];
    if let Some(candidate) = c.candidate
        && !newest_installed.flags.contains(F::INCOMPLETE)
        && strverscmp_improved(&newest_installed.version, &c.update_sets[candidate].version).is_ge()
    {
        c.candidate = None;
    }
    // What was not finished is to be continued, if there is nothing better.
    if newest_installed.flags.intersects(F::PENDING | F::PARTIAL) {
        c.candidate = c.candidate.or(Some(newest));
    }
}

pub fn context_discover_update_sets(c: &mut Context) -> Result {
    log_info!(
        "Determining installed update sets{}",
        glyph(Glyph::Ellipsis)
    );
    context_discover_update_sets_by_flag(c, F::INSTALLED);
    if !c.offline {
        log_info!(
            "Determining available update sets{}",
            glyph(Glyph::Ellipsis)
        );
        context_discover_update_sets_by_flag(c, F::AVAILABLE);
    }

    // The positions change.
    let version = |c: &Context, n: Option<usize>| n.map(|n| c.update_sets[n].version.clone());
    let (newest_installed, candidate) = (version(c, c.newest_installed), version(c, c.candidate));
    c.update_sets.sort_by(update_set_cmp);
    let position = |v: Option<String>| {
        c.update_sets
            .iter()
            .position(|u| Some(&u.version) == v.as_ref())
    };
    (c.newest_installed, c.candidate) = (position(newest_installed), position(candidate));
    Ok(())
}

/// The position in the list.
pub fn context_update_set_by_version(c: &Context, version: &str) -> Option<usize> {
    c.update_sets.iter().position(|u| u.version == version)
}

#[cfg(test)]
#[path = "../tests/update_sets.rs"]
mod tests;
