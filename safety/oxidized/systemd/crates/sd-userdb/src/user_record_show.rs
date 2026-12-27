//! `src/shared/user-record-show.c`: records for people to read.

use sd_basic::ansi_color::{
    ansi_grey, ansi_highlight, ansi_highlight_green, ansi_highlight_red, ansi_highlight_yellow,
    ansi_normal,
};
use sd_basic::capability_util::{capability_set_to_string, capability_set_to_string_negative};
use sd_basic::cgroup_util::CGROUP_WEIGHT_IDLE;
use sd_basic::errno::strerror;
use sd_basic::format_util::format_bytes;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::hexdecoct::hexmem;
use sd_basic::parse_util::nice_is_valid;
use sd_basic::path_util::path_join;
use sd_basic::percent_util::uint32_scale_to_percent;
use sd_basic::rlimit_util::rlimit_to_string;
use sd_basic::string_util::yes_no;
use sd_basic::time::{
    USEC_PER_SEC, Usec, birth_date_is_set, format_timespan, format_timestamp, now,
};
use sd_basic::user_util::{
    gid_is_valid, hashed_password_is_locked_or_invalid, is_nologin_shell, uid_is_valid,
};
use sd_basic::{Errno, Result};
use sd_shared::pretty_print::terminal_urlify_path;

use crate::group_record::GroupRecord;
use crate::user_record::{
    MODE_INVALID, REBALANCE_WEIGHT_OFF, REBALANCE_WEIGHT_UNSET, TmpfsLimit, UserDisposition,
    UserRecord, UserStorage,
};
use crate::userdb::{
    UserDBFlags, UserDBIterator, groupdb_by_gid, membershipdb_by_group, membershipdb_by_user,
    membershipdb_iterator_get,
};

/// `None` for states without one.
pub fn user_record_state_color(state: &str) -> Option<&'static str> {
    match state {
        "unfixated" | "absent" => Some(ansi_grey()),
        "active" => Some(ansi_highlight_green()),
        "locked" | "dirty" => Some(ansi_highlight_yellow()),
        _ => None,
    }
}

/// All values start in the same column.
fn row(label: &str, value: impl std::fmt::Display) {
    println!("{label:>12}: {value}");
}

/// Only the first line of a list has the label.
fn rows(label: &str, values: impl IntoIterator<Item = String>) {
    for (i, value) in values.into_iter().enumerate() {
        if i == 0 {
            row(label, value)
        } else {
            println!("{:14}{value}", "")
        }
    }
}

fn row_string(label: &str, value: Option<&str>) {
    if let Some(value) = value {
        row(label, value);
    }
}

fn row_bool(label: &str, value: Option<bool>) {
    if let Some(value) = value {
        row(label, yes_no(value));
    }
}

/// For numbers where the maximum stands for "not set".
fn row_u64(label: &str, value: u64, format: impl Fn(u64) -> String) {
    if value != u64::MAX {
        row(label, format(value));
    }
}

fn timestamp(t: Usec) -> String {
    format_timestamp(t).unwrap_or_else(|| "(null)".to_owned())
}

fn timespan(t: Usec) -> String {
    format_timespan(t, 0)
}

fn number(n: u64) -> String {
    n.to_string()
}

fn red(s: &str) -> String {
    format!("{}{s}{}", ansi_highlight_red(), ansi_normal())
}

fn yellow(s: &str) -> String {
    format!("{}{s}{}", ansi_highlight_yellow(), ansi_normal())
}

fn green(s: &str) -> String {
    format!("{}{s}{}", ansi_highlight_green(), ansi_normal())
}

fn highlight(s: &str) -> String {
    format!("{}{s}{}", ansi_highlight(), ansi_normal())
}

fn disposition(d: Option<UserDisposition>) -> &'static str {
    d.map_or("(null)", UserDisposition::as_str)
}

/// What the user may change. The defaults are shown as well, since the administrator should know about them.
fn show_self_modifiable(heading: &str, field: &[String], value: Option<Vec<&str>>) {
    let Some(value) = value else {
        println!("{heading:>13} {}", highlight("none"));
        return;
    };
    for (i, v) in value.iter().enumerate() {
        let heading = if i == 0 { heading } else { "" };
        if field.is_empty() {
            println!("{heading:>13} {}{v}{}", ansi_grey(), ansi_normal());
        } else {
            println!("{heading:>13} {v}");
        }
    }
}

fn show_tmpfs_limit(tmpfs: &str, limit: &TmpfsLimit, scale: u32) {
    if !limit.is_set {
        return;
    }
    let mut parts = Vec::new();
    if limit.limit != u64::MAX {
        parts.push(format_bytes(limit.limit));
    }
    if limit.limit == u64::MAX || limit.limit_scale != u32::MAX {
        parts.push(format!("{}%", uint32_scale_to_percent(scale)));
    }
    row(&format!("{tmpfs} Limit"), parts.join(" or "));
}

fn login_ok(hr: &UserRecord) -> String {
    let no = |why: &str| format!("{} ({why})", red("no"));
    match hr.test_blocked() {
        Err(Errno::ENOLCK) => no("record is locked"),
        Err(Errno::EL2HLT) => no("record not valid yet)"),
        Err(Errno::EL3HLT) => no("record not valid anymore)"),
        Err(e) if e != Errno::ESTALE => no(&strerror(e)),
        _ if is_nologin_shell(hr.shell()) => no("nologin shell"),
        _ => match hr.ratelimit_next_try() {
            y if y != u64::MAX && y > now(libc::CLOCK_REALTIME) => no("ratelimit"),
            _ => green("yes"),
        },
    }
}

/// `None` if we cannot say, since we may not see the passwords.
fn password_ok(hr: &UserRecord) -> Option<String> {
    Some(match hr.test_password_change_required() {
        Err(Errno::EKEYREVOKED) => yellow("change now"),
        Err(Errno::EOWNERDEAD) => format!("{} (change now!)", yellow("expired")),
        Err(Errno::EKEYREJECTED) => format!("{} (for good)", red("expired")),
        Err(Errno::EKEYEXPIRED) => yellow("expires soon"),
        Err(Errno::ENETDOWN) => red("no timestamp"),
        Err(Errno::EROFS) => yellow("change not permitted"),
        Err(Errno::ESTALE) => yellow("last password change in future"),
        Err(e) => format!("{} ({})", yellow("no"), strerror(e)),
        Ok(()) if hr.hashed_password.is_empty() && hr.incomplete => return None,
        Ok(()) if hr.hashed_password.is_empty() => format!("{} (none set)", highlight("no")),
        Ok(()) if hr.hashed_password.iter().any(String::is_empty) => {
            format!("{} (empty set)", red("no"))
        }
        Ok(())
            if hr
                .hashed_password
                .iter()
                .all(|p| hashed_password_is_locked_or_invalid(Some(p))) =>
        {
            format!("{} (locked)", highlight("no"))
        }
        Ok(()) => green("yes"),
    })
}

/// The pairs of a query for memberships. `pick` takes the interesting half.
fn show_memberships(
    label: &str,
    iterator: Result<UserDBIterator>,
    pick: fn((String, String)) -> String,
) {
    let mut iterator = match iterator {
        Ok(iterator) => iterator,
        Err(e) => return row(label, format!("(can't acquire: {})", strerror(e))),
    };
    let mut l = Vec::new();
    loop {
        match membershipdb_iterator_get(&mut iterator) {
            Ok(pair) => l.push(pick(pair)),
            Err(Errno::ESRCH) => break,
            Err(e) => {
                l.push(format!("(can't iterate: {})", strerror(e)));
                break;
            }
        }
    }
    rows(label, l);
}

fn show_groups(hr: &UserRecord, show_full_group_info: bool) {
    let gid = hr.gid();
    if gid_is_valid(gid) {
        if !show_full_group_info {
            row("GID", gid);
        } else {
            match groupdb_by_gid(gid, None, UserDBFlags::empty()) {
                Ok(gr) => row(
                    "GID",
                    format!("{gid} ({})", gr.group_name.as_deref().unwrap_or("(null)")),
                ),
                Err(e) => row("GID", format!("{gid} (unresolvable: {})", strerror(e))),
            }
        }
    }
    if show_full_group_info && let Some(user_name) = &hr.user_name {
        let iterator = membershipdb_by_user(user_name, UserDBFlags::empty());
        show_memberships("Aux. Groups", iterator, |(_, group)| group);
    }
}

fn show_blobs(hr: &UserRecord) {
    let Some(directory) = &hr.blob_directory else {
        return;
    };
    row("Blob Dir.", directory);
    let mut blobs: Vec<_> = hr.blob_manifest.iter().collect();
    blobs.sort();
    for (i, (filename, hash)) in blobs.iter().enumerate() {
        let tree = glyph(if i + 1 == blobs.len() {
            Glyph::TreeRight
        } else {
            Glyph::TreeBranch
        });
        let link = terminal_urlify_path(&path_join(&[directory, filename]), Some(filename))
            .unwrap_or_else(|_| (*filename).clone());
        println!(
            "{:14}{tree} {link} {}({}){}",
            "",
            ansi_grey(),
            hexmem(hash),
            ansi_normal()
        );
    }
}

fn show_luks(hr: &UserRecord) {
    let (online, offline) = (yes_no(hr.luks_discard()), yes_no(hr.luks_offline_discard()));
    row("LUKS Discard", format!("online={online} offline={offline}"));
    for (label, id) in [
        ("LUKS UUID", hr.luks_uuid),
        ("Part UUID", hr.partition_uuid),
        ("FS UUID", hr.file_system_uuid),
    ] {
        if !id.is_null() {
            row(label, id.to_uuid_string());
        }
    }
    row_string("File System", hr.file_system_type.as_deref());
    row_string("LUKS MntOpts", hr.luks_extra_mount_options.as_deref());
    row_string("LUKS Cipher", hr.luks_cipher.as_deref());
    row_string("Cipher Mode", hr.luks_cipher_mode.as_deref());
    row_u64("Volume Key", hr.luks_volume_key_size, |n| {
        format!("{}bit", n.wrapping_mul(8))
    });
    row_string("PBKDF Type", hr.luks_pbkdf_type.as_deref());
    row_string("PBKDF Hash", hr.luks_pbkdf_hash_algorithm.as_deref());
    row_u64("PBKDF Iters", hr.luks_pbkdf_force_iterations, number);
    row_u64("PBKDF Time", hr.luks_pbkdf_time_cost_usec, timespan);
    row_u64("PBKDF Bytes", hr.luks_pbkdf_memory_cost, format_bytes);
    row_u64("PBKDF Thread", hr.luks_pbkdf_parallel_threads, number);
    row_u64("Sector Size", hr.luks_sector_size, number);
}

fn percent(permille: u64) -> String {
    format!("(= {}.{}%)", permille / 10, permille % 10)
}

fn show_disk(hr: &UserRecord) {
    let size = Some(hr.disk_size).filter(|s| !matches!(s, 0 | &u64::MAX));
    row_u64("Disk Size", hr.disk_size, format_bytes);
    row_u64("Disk Usage", hr.disk_usage, |usage| match size {
        // Rounded up, and what is free is rounded down.
        Some(size) => format!(
            "{} {}",
            format_bytes(usage),
            percent(usage.wrapping_mul(1000).div_ceil(size))
        ),
        None => format_bytes(usage),
    });
    row_u64("Disk Free", hr.disk_free, |free| {
        let Some(size) = size else {
            return format_bytes(free);
        };
        let permille = free.wrapping_mul(1000) / size;
        let text = format!("{} {}", format_bytes(free), percent(permille));
        // A part of a large disk can still be a lot.
        if permille <= 100 && free < 1 << 30 {
            red(&text)
        } else if permille <= 250 && free < 2 << 30 {
            yellow(&text)
        } else {
            text
        }
    });
    row_u64("Disk Floor", hr.disk_floor, format_bytes);
    row_u64("Disk Ceiling", hr.disk_ceiling, format_bytes);
}

fn password_change(hr: &UserRecord) -> Option<String> {
    let set = |t: u64| (t != u64::MAX).then(|| timespan(t));
    let (min, max) = (
        set(hr.password_change_min_usec),
        set(hr.password_change_max_usec),
    );
    let (warn, inactive) = (
        set(hr.password_change_warn_usec),
        set(hr.password_change_inactive_usec),
    );
    if min.is_none() && max.is_none() && warn.is_none() && inactive.is_none() {
        return None;
    }
    let mut s = String::new();
    if let Some(min) = &min {
        s += &format!(" min {min}{}", if max.is_some() { " …" } else { "" });
    }
    if let Some(max) = max {
        s += &format!(" max {max}");
    }
    if let Some(warn) = warn {
        s += &format!("/warn {warn}");
    }
    if let Some(inactive) = inactive {
        s += &format!("/inactive {inactive}");
    }
    Some(s)
}

/// `show_full_group_info` asks for the names of the groups.
#[expect(
    clippy::too_many_lines,
    reason = "one row after the other, as in the function of the same name in C"
)]
pub fn user_record_show(hr: &UserRecord, show_full_group_info: bool) {
    row("User name", hr.user_name_and_realm().unwrap_or("(null)"));
    if !hr.aliases.is_empty() {
        row("Alias", hr.aliases.join(", "));
    }
    if let Some(state) = &hr.state {
        match user_record_state_color(state) {
            Some(color) => row("State", format!("{color}{state}{}", ansi_normal())),
            None => row("State", state),
        }
    }
    row("Disposition", disposition(hr.disposition()));

    if hr.last_change_usec != u64::MAX {
        row("Last Change", timestamp(hr.last_change_usec));
        if hr.last_change_usec > now(libc::CLOCK_REALTIME) {
            println!(
                "{:14}{}",
                "",
                yellow("Modification time lies in the future, system clock wrong?")
            );
        }
    }
    if hr.last_password_change_usec != hr.last_change_usec {
        row_u64("Last Passw.", hr.last_password_change_usec, timestamp);
    }
    row("Login OK", login_ok(hr));
    row_string("Password OK", password_ok(hr).as_deref());

    if uid_is_valid(hr.uid) {
        row("UID", hr.uid);
    }
    show_groups(hr, show_full_group_info);
    if !hr.uuid.is_null() {
        row("UUID", hr.uuid.to_uuid_string());
    }
    if hr.real_name != hr.user_name {
        row_string("Real Name", hr.real_name.as_deref());
    }
    let fallback = |used: bool| {
        if used {
            format!(" {}", yellow("(fallback)"))
        } else {
            String::new()
        }
    };
    let home = hr.home_directory();
    row(
        "Directory",
        format!(
            "{home}{}",
            fallback(hr.fallback_home_directory.is_some() && hr.use_fallback)
        ),
    );
    row_string("Default Area", hr.default_area.as_deref());
    show_blobs(hr);

    let storage = hr.storage();
    let comment = match storage {
        UserStorage::Luks => " (strong encryption)",
        UserStorage::Fscrypt => " (weak encryption)",
        UserStorage::Directory | UserStorage::Subvolume => " (no encryption)",
        UserStorage::Classic | UserStorage::Cifs => "",
    };
    row("Storage", format!("{storage}{comment}"));
    row_string("Image Path", hr.image_path().filter(|p| *p != home));
    row_bool("Removable", hr.removable());
    row(
        "Shell",
        format!(
            "{}{}",
            hr.shell(),
            fallback(hr.fallback_shell.is_some() && hr.use_fallback)
        ),
    );

    row_string("Email", hr.email_address.as_deref());
    row_string("Location", hr.location.as_deref());
    if birth_date_is_set(&hr.birth_date) {
        let d = &hr.birth_date;
        row(
            "Birth Date",
            format!(
                "{:04}-{:02}-{:02}",
                d.tm_year + 1900,
                d.tm_mon + 1,
                d.tm_mday
            ),
        );
    }
    row_string("Passw. Hint", hr.password_hint.as_deref());
    row_string("Icon Name", hr.icon_name.as_deref());
    row_string("Time Zone", hr.time_zone.as_deref());
    let langs = hr.languages();
    if !langs.is_empty() {
        row("Languages", langs.join(", "));
    }

    row_bool("Locked", hr.locked);
    row_u64("Not Before", hr.not_before_usec, timestamp);
    row_u64("Not After", hr.not_after_usec, timestamp);
    if hr.umask != MODE_INVALID {
        row("UMask", format!("0{:03o}", hr.umask));
    }
    if nice_is_valid(hr.nice_level) {
        row("Nice", hr.nice_level);
    }
    for (j, limit) in (0u32..).zip(&hr.rlimits) {
        if let Some(limit) = limit {
            let name = rlimit_to_string(j).unwrap_or_default();
            row(
                "Limit",
                format!("RLIMIT_{name}={}:{}", limit.rlim_cur, limit.rlim_max),
            );
        }
    }
    row_u64("Tasks Max", hr.tasks_max, number);
    row_u64("Memory High", hr.memory_high, format_bytes);
    row_u64("Memory Max", hr.memory_max, format_bytes);
    row_u64("CPU Weight", hr.cpu_weight, |w| {
        if w == CGROUP_WEIGHT_IDLE {
            "idle".to_owned()
        } else {
            number(w)
        }
    });
    row_u64("IO Weight", hr.io_weight, number);
    show_tmpfs_limit("TMP", &hr.tmp_limit, hr.tmp_limit_scale());
    show_tmpfs_limit("SHM", &hr.dev_shm_limit, hr.dev_shm_limit_scale());
    if hr.access_mode != MODE_INVALID {
        row("Access Mode", format!("0{:03o}", hr.access_mode()));
    }
    row_u64(
        "Bound. Caps",
        hr.capability_bounding_set(),
        capability_set_to_string_negative,
    );
    row_u64(
        "Ambient Caps",
        hr.capability_ambient_set(),
        capability_set_to_string,
    );

    if storage == UserStorage::Luks {
        show_luks(hr);
    } else if storage == UserStorage::Cifs {
        row_string("CIFS Service", hr.cifs_service.as_deref());
        row_string("CIFS MntOpts", hr.cifs_extra_mount_options.as_deref());
    }
    row_string("CIFS User", hr.cifs_user_name.as_deref());
    row_string("CIFS Domain", hr.cifs_domain.as_deref());
    if storage != UserStorage::Classic {
        let flags = [
            if hr.nosuid { "nosuid" } else { "suid" },
            if hr.nodev { "nodev" } else { "dev" },
            if hr.noexec { "noexec" } else { "exec" },
        ];
        row("Mount Flags", flags.join(" "));
    }
    row_string("Skel. Dir.", hr.skeleton_directory.as_deref());
    show_disk(hr);

    row_u64("Good Auth.", hr.good_authentication_counter, number);
    row_u64("Last Good", hr.last_good_authentication_usec, timestamp);
    row_u64("Bad Auth.", hr.bad_authentication_counter, number);
    row_u64("Last Bad", hr.last_bad_authentication_usec, timestamp);
    row_u64("Next Try", hr.ratelimit_next_try(), |t| {
        let n = now(libc::CLOCK_REALTIME);
        if t <= n {
            "anytime".to_owned()
        } else {
            red(&format!("in {}", format_timespan(t - n, USEC_PER_SEC)))
        }
    });
    if storage != UserStorage::Classic {
        let interval = timespan(hr.ratelimit_interval_usec());
        row(
            "Auth. Limit",
            format!("{} attempts per {interval}", hr.ratelimit_burst()),
        );
    }

    row_bool("Passwd Pol.", hr.enforce_password_policy);
    if let Some(s) = password_change(hr) {
        println!("{:>12}:{s}", "Passwd Chg.");
    }
    row_bool("Pas. Ch. Now", hr.password_change_now);
    if hr.drop_caches.is_some() || hr.drop_caches() {
        row("Drop Caches", yes_no(hr.drop_caches()));
    }
    row_string("Auto Resize", hr.auto_resize_mode.map(|m| m.as_str()));
    if hr.rebalance_weight != REBALANCE_WEIGHT_UNSET {
        match hr.rebalance_weight() {
            REBALANCE_WEIGHT_OFF => row("Rebalance", "off"),
            rb => row("Rebalance", format!("weight {rb}")),
        }
    }

    if !hr.ssh_authorized_keys.is_empty() {
        row("SSH Pub. Key", hr.ssh_authorized_keys.len());
    }
    rows("PKCS11 Token", hr.pkcs11_token_uri.iter().cloned());
    if !hr.fido2_hmac_credential.is_empty() {
        row("FIDO2 Token", hr.fido2_hmac_credential.len());
    }
    if !hr.recovery_key_type.is_empty() {
        row("Recovery Key", hr.recovery_key_type.len());
    }
    if !hr.hashed_password.is_empty() {
        row("Passwords", hr.hashed_password.len());
    } else if hr.disposition() == Some(UserDisposition::Regular) {
        row("Passwords", yellow("none"));
    } else {
        row("Passwords", format!("{0}none{0}", ansi_normal()));
    }

    row_bool("Local Sig.", hr.signed_locally);
    row_u64("Stop Delay", hr.stop_delay_usec, timespan);
    row_bool("Autom. Login", hr.auto_login);
    row_string("Sess. Launch", hr.preferred_session_launcher.as_deref());
    row_string("Session Type", hr.preferred_session_type.as_deref());
    row_bool("Kill Proc.", hr.kill_processes);
    row_string("Service", hr.service.as_deref());

    show_self_modifiable(
        "Self Modify:",
        &hr.self_modifiable_fields,
        hr.self_modifiable_fields(),
    );
    show_self_modifiable(
        "(Blobs)",
        &hr.self_modifiable_blobs,
        hr.self_modifiable_blobs(),
    );
    show_self_modifiable(
        "(Privileged)",
        &hr.self_modifiable_privileged,
        hr.self_modifiable_privileged(),
    );
}

/// `show_full_user_info` asks for all members, not only those in the record.
pub fn group_record_show(gr: &GroupRecord, show_full_user_info: bool) {
    row("Group name", gr.group_name_and_realm().unwrap_or("(null)"));
    row("Disposition", disposition(gr.disposition()));
    row_u64("Last Change", gr.last_change_usec, timestamp);
    if gid_is_valid(gr.gid) {
        row("GID", gr.gid);
    }
    if !gr.uuid.is_null() {
        row("UUID", gr.uuid.to_uuid_string());
    }
    match &gr.group_name {
        Some(name) if show_full_user_info => {
            show_memberships(
                "Members",
                membershipdb_by_group(name, UserDBFlags::empty()),
                |(user, _)| user,
            );
        }
        _ => rows("Members", gr.members.iter().cloned()),
    }
    rows("Admins", gr.administrators.iter().cloned());
    if gr.description != gr.group_name {
        row_string("Description", gr.description.as_deref());
    }
    if !gr.hashed_password.is_empty() {
        row("Passwords", gr.hashed_password.len());
    }
    row_string("Service", gr.service.as_deref());
}
