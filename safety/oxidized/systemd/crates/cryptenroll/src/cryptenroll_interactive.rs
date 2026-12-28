//! `src/cryptenroll/cryptenroll-interactive.c`: the wizard for the first boot.

use std::os::fd::AsFd;

use sd_basic::ansi_color::{ansi_highlight, ansi_normal};
use sd_basic::firstboot_util::{FirstBootMode, firstboot_mode_from_cmdline};
use sd_basic::glyph_util::{Glyph, emoji_enabled, glyph};
use sd_basic::prompt_util::{Prompt, PromptFlags, chrome_show, prompt_loop, prompt_loop_yes_no};
use sd_basic::terminal_util::{TerminalResetFlags, terminal_reset_defensive_locked};
use sd_basic::{Result, log_debug, log_info, log_warning_errno};
use sd_shared::pretty_print::terminal_urlify;
use sd_shared::prompt_util::mute_console;
use sd_varlink::Varlink;

use crate::context::{EnrollContext, EnrollType};
use crate::cryptenroll_fido2::fido2_enumerate_devices;
use crate::cryptenroll_list::collect_enrolled_slots;
use crate::prepare_luks;

/// Returns false if nothing was selected.
fn choose_mechanism(c: &mut EnrollContext) -> Result<bool> {
    loop {
        // A token that was plugged in since the last time is found when this starts again.
        let devices = fido2_enumerate_devices();
        let mut menu = vec![
            "Enroll a recovery key".to_owned(),
            "Enroll a passphrase".to_owned(),
        ];
        menu.extend(
            devices
                .iter()
                .map(|(label, path)| format!("Enroll FIDO2 security token: {label} ({path})")),
        );
        menu.push("Rescan for FIDO2 security tokens".to_owned());

        let choice = prompt_loop(Prompt {
            text: "Select enrollment option",
            emoji: Some(Glyph::LockAndKey),
            menu: &menu,
            accepted: Some(&menu),
            ellipsize_percentage: 60,
            n_columns: Some(1),
            flags: PromptFlags::MAY_SKIP
                | PromptFlags::SHOW_MENU
                | PromptFlags::SHOW_MENU_NOW
                | PromptFlags::HIDE_MENU_HINT,
            ..Default::default()
        })?;
        let Some(index) = choice.and_then(|c| menu.iter().position(|m| *m == c)) else {
            log_info!("No selection made, leaving volume unchanged.");
            return Ok(false);
        };
        match index {
            0 => c.enroll_type = Some(EnrollType::Recovery),
            1 => c.enroll_type = Some(EnrollType::Password),
            n => {
                let Some((_, path)) = devices.get(n - 2) else {
                    continue;
                };
                c.enroll_type = Some(EnrollType::Fido2);
                c.fido2_device = Some(path.clone());
            }
        }
        return Ok(true);
    }
}

fn ask_wipe(c: &mut EnrollContext, existing_mask: u32) -> Result {
    for t in [
        EnrollType::Password,
        EnrollType::Recovery,
        EnrollType::Fido2,
    ] {
        if existing_mask & t.bit() == 0 {
            continue;
        }
        let question =
            format!("A {t} slot is already enrolled. Wipe it as part of this enrollment?");
        if prompt_loop_yes_no(&question, Some("no"))?.unwrap_or(false) {
            c.wipe_slots_mask |= t.bit();
        }
    }
    Ok(())
}

/// What keeps the console quiet while the wizard runs.
pub type MuteConsole = Option<Varlink>;

/// Fills in what to enroll. `None` if there is nothing to do.
pub fn cryptenroll_run_interactive(
    c: &mut EnrollContext,
    prompt_suppress_mask: u32,
    chrome: bool,
    mute: bool,
) -> Result<Option<MuteConsole>> {
    match firstboot_mode_from_cmdline() {
        Err((e, bad)) => {
            let bad = bad
                .map(|b| format!(" (invalid value '{b}')"))
                .unwrap_or_default();
            log_warning_errno!(
                e,
                "Failed to parse systemd.firstboot= kernel command line option, ignoring{bad}"
            );
        }
        Ok(mode @ (FirstBootMode::No | FirstBootMode::Headless)) => {
            log_debug!("systemd.firstboot={mode} set, skipping interactive enrollment.");
            return Ok(None);
        }
        Ok(FirstBootMode::Interactive) => {}
    }

    let cd = prepare_luks(c)?;
    let known = |s: &crate::cryptenroll_list::EnrolledSlot| s.kind.filter(|_| !s.conflict);
    let existing_mask = collect_enrolled_slots(&cd)
        .iter()
        .filter_map(known)
        .fold(0, |m, t| m | t.bit());
    if existing_mask & prompt_suppress_mask != 0 {
        log_debug!(
            "A credential of a suppressed type is already enrolled, skipping interactive setup."
        );
        return Ok(None);
    }
    if existing_mask == 0 {
        log_debug!(
            "No recognized LUKS slots, we're unlikely able to unlock, skipping interactive setup."
        );
        return Ok(None);
    }

    let muted = if mute { mute_console().ok() } else { None };
    let _ = terminal_reset_defensive_locked(
        sd_basic::stdio::stdout().as_fd(),
        TerminalResetFlags::empty(),
    );
    if chrome {
        chrome_show(
            "Additional Disk Encryption Key Enrollment",
            None,
            terminal_urlify,
        );
    }

    let disk = if emoji_enabled() {
        format!("{} ", glyph(Glyph::ComputerDisk))
    } else {
        String::new()
    };
    println!(
        "{disk}{}Let's enroll additional disk encryption mechanisms for recovering access to the system.{}\n",
        ansi_highlight(),
        ansi_normal()
    );
    let existing: Vec<&str> = EnrollType::ALL
        .iter()
        .filter(|t| existing_mask & t.bit() != 0)
        .map(|t| t.as_str())
        .collect();
    println!("Currently enrolled mechanisms: {}\n", existing.join(", "));

    if !choose_mechanism(c)? {
        return Ok(None);
    }
    ask_wipe(c, existing_mask)?;
    Ok(Some(muted))
}
