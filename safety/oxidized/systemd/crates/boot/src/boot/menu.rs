//! The menu, and the screens with the status.

use alloc::vec::Vec;

use super::config::*;
use super::entries::BootEntry;
use super::{reset, set_reboot_into_firmware};
use crate::config::*;
use crate::console::*;
use crate::device_path_util::device_path_to_str;
use crate::efi::*;
use crate::efi_efivars::*;
use crate::efi_log::{log_get_max_level, log_level_to_string};
use crate::efi_string::{CStr16, CString16};
use crate::firmware::{firmware_vendor, handle_device_path, version_parts};
use crate::graphics::graphics_mode;
use crate::line_edit::line_edit;
use crate::measure::tpm_present;
use crate::proto::simple_text_io::*;
use crate::runtime::{Global, ST};
use crate::secure_boot::*;
use crate::shim::shim_loaded;
use crate::util::*;

/// The next timeout, or the one before it, and what to tell the user.
fn update_timeout_efivar(config: &mut Config, inc: bool) -> CString16 {
    let t = match (config.timeout_sec, inc) {
        (TIMEOUT_MAX, true) => TIMEOUT_MAX,
        (TIMEOUT_UNSET, true) => TIMEOUT_MENU_FORCE,
        (TIMEOUT_UNSET, false) => TIMEOUT_UNSET,
        (TIMEOUT_MENU_FORCE, true) => TIMEOUT_MENU_HIDDEN,
        (TIMEOUT_MENU_HIDDEN | TIMEOUT_MENU_DISABLED, true) => TIMEOUT_MIN,
        (TIMEOUT_MENU_FORCE | TIMEOUT_MENU_HIDDEN | TIMEOUT_MENU_DISABLED, false) => {
            TIMEOUT_MENU_FORCE
        }
        (t, true) => t + 1,
        (t, false) => t - 1,
    };
    config.timeout_sec = t;
    config.timeout_sec_efivar = t;
    match t {
        TIMEOUT_UNSET => u!("Menu timeout defined by configuration file.").to_cstring16(),
        TIMEOUT_MENU_FORCE => u!("Timeout disabled, menu will always be shown.").to_cstring16(),
        TIMEOUT_MENU_HIDDEN => {
            u!("Menu hidden. Hold down key at bootup to show menu.").to_cstring16()
        }
        t => xasprintf!("Menu timeout set to {t}s."),
    }
}

/// The specification requires characters for boxes, but it does not hurt to ask.
fn unicode_supported() -> bool {
    static CACHE: Global<Option<bool>> = Global::new(None);
    CACHE.get().unwrap_or_else(|| {
        let supported = con_out().test_string(u!("─")) == EFI_SUCCESS;
        CACHE.set(Some(supported));
        supported
    })
}

fn ps_continue() -> bool {
    let sep = if unicode_supported() {
        "───"
    } else {
        "---"
    };
    printf!("\n{sep} Press any key to continue, ESC or q to quit. {sep}\n\n");
    console_key_read(u64::MAX)
        .is_ok_and(|key| !matches!(key.parts(), (0, SCAN_ESC, '\0') | (0, 0, 'q' | 'Q')))
}

fn yes_no(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

fn print_timeout_status(label: &str, t: u64) {
    match t {
        TIMEOUT_UNSET => {}
        TIMEOUT_MENU_DISABLED => printf!("{label}: menu-disabled\n"),
        TIMEOUT_MENU_FORCE => printf!("{label}: menu-force\n"),
        TIMEOUT_MENU_HIDDEN => printf!("{label}: menu-hidden\n"),
        t => printf!("{label}: {t}s\n"),
    }
}

/// A line of the status if there is something to say.
fn print_if(label: &str, value: Option<&CStr16>) {
    if let Some(value) = value {
        printf!("{label}: {value}\n");
    }
}

/// Everything there is to know, one screen after the other.
fn print_status(config: &Config, loaded_image_path: Option<&CStr16>) {
    clear_screen(COLOR_NORMAL);
    print_system_status(loaded_image_path);
    if !ps_continue() {
        return;
    }
    print_config_status(config);
    if !ps_continue() {
        return;
    }
    for (i, entry) in config.entries.iter().enumerate() {
        print_entry_status(config, i, entry);
        if !ps_continue() {
            return;
        }
    }
}

fn print_system_status(loaded_image_path: Option<&CStr16>) {
    let (x_max, y_max) = console_query_mode();
    let resolution = query_screen_resolution().ok();
    let secure = secure_boot_mode();
    let device_part_uuid = efivar_get_str16(&LOADER_GUID, u!("LoaderDevicePartUUID")).ok();
    let enabled = [SecureBootMode::User, SecureBootMode::Deployed].contains(&secure);
    let uefi = version_parts(ST().Hdr.Revision);
    let firmware = version_parts(ST().FirmwareRevision);
    let mode = con_out().mode();

    printf!("  systemd-boot version: {GIT_VERSION}\n");
    print_if("          loaded image", loaded_image_path);
    print_if(" loader partition UUID", device_part_uuid.as_deref());
    printf!("          architecture: {EFI_MACHINE_TYPE_NAME}\n");
    printf!("    UEFI specification: {}.{:02}\n", uefi.0, uefi.1);
    printf!("       firmware vendor: {}\n", firmware_vendor());
    printf!("      firmware version: {}.{:02}\n", firmware.0, firmware.1);
    printf!(
        "        OS indications: {:#x}\n",
        get_os_indications_supported()
    );
    printf!(
        "           secure boot: {} ({})\n",
        yes_no(enabled),
        secure_boot_mode_to_string(secure)
    );
    printf!("                  shim: {}\n", yes_no(shim_loaded()));
    printf!("                   TPM: {}\n", yes_no(tpm_present()));
    printf!(
        "          console mode: {}/{} ({x_max}x{y_max}",
        mode.Mode,
        i64::from(mode.MaxMode) - 1
    );
    if let Some((width, height)) = resolution.filter(|(w, h)| *w > 0 && *h > 0) {
        printf!(" @ {width}x{height}");
    }
    printf!(")\n");
}

fn print_config_status(config: &Config) {
    print_timeout_status("              timeout (config)", config.timeout_sec_config);
    print_timeout_status("             timeout (EFI var)", config.timeout_sec_efivar);
    print_timeout_status("              timeout (smbios)", config.timeout_sec_smbios);

    for (label, value) in [
        (
            "              default (config)",
            &config.entry_default_config,
        ),
        (
            "            preferred (config)",
            &config.entry_preferred_config,
        ),
        (
            "             default (EFI var)",
            &config.entry_default_efivar,
        ),
        (
            "           preferred (EFI var)",
            &config.entry_preferred_efivar,
        ),
        ("            default (one-shot)", &config.entry_oneshot),
        ("                       sysfail", &config.entry_sysfail),
        ("                   saved entry", &config.entry_saved),
    ] {
        print_if(label, value.as_deref());
    }
    for (label, value) in [
        ("                        editor", config.editor),
        ("                  auto-entries", config.auto_entries),
        ("                 auto-firmware", config.auto_firmware),
        ("                 auto-poweroff", config.auto_poweroff),
        ("                   auto-reboot", config.auto_reboot),
        ("                          beep", config.beep),
        (
            "          reboot-for-bitlocker",
            config.reboot_for_bitlocker,
        ),
    ] {
        printf!("{label}: {}\n", yes_no(value));
    }
    printf!(
        "               reboot-on-error: {}\n",
        reboot_on_error_to_string(config.reboot_on_error)
    );
    printf!(
        "            secure-boot-enroll: {}\n",
        secure_boot_enroll_to_string(config.secure_boot_enroll)
    );
    printf!(
        "     secure-boot-enroll-action: {}\n",
        secure_boot_enroll_action_to_string(config.secure_boot_enroll_action)
    );
    printf!(
        "secure-boot-enroll-timeout-sec: {}s\n",
        config.secure_boot_enroll_timeout_sec
    );

    let label = "         console-mode (config)";
    match config.console_mode {
        CONSOLE_MODE_AUTO => printf!("{label}: auto\n"),
        CONSOLE_MODE_KEEP => printf!("{label}: keep\n"),
        CONSOLE_MODE_FIRMWARE_MAX => printf!("{label}: max\n"),
        mode => printf!("{label}: {mode}\n"),
    }
    // The variable has no names.
    if config.console_mode_efivar != CONSOLE_MODE_KEEP {
        printf!(
            "        console-mode (EFI var): {}\n",
            config.console_mode_efivar
        );
    }
    printf!(
        "                     log-level: {}\n",
        log_level_to_string(log_get_max_level())
    );
}

fn print_entry_status(config: &Config, i: usize, entry: &BootEntry) {
    let device = Some(entry.device)
        .filter(|d| !d.is_null())
        .and_then(|d| device_path_to_str(&handle_device_path(d).ok()?).ok());

    printf!("    boot entry: {}/{}\n", i + 1, config.entries.len());
    printf!("            id: {}", entry.id);
    match entry
        .id_without_profile
        .as_ref()
        .filter(|id| **id != entry.id)
    {
        Some(id) => printf!(" (without profile: {id})\n"),
        None => printf!("\n"),
    }
    print_if("         title", entry.title.as_deref());
    if entry.title.as_ref() != Some(&entry.title_show) {
        print_if("    title show", Some(&entry.title_show));
    }
    print_if("      sort key", entry.sort_key.as_deref());
    print_if("       version", entry.version.as_deref());
    print_if("    machine-id", entry.machine_id.as_deref());
    print_if("        device", device.as_deref());
    print_if("        loader", entry.loader.as_deref());
    print_if("           url", entry.url.as_deref());
    for initrd in &entry.initrd {
        print_if("        initrd", Some(initrd));
    }
    for extra in &entry.extras {
        print_if("         extra", Some(extra));
    }
    print_if("    devicetree", entry.devicetree.as_deref());
    print_if("       options", entry.options.as_deref());
    if entry.profile > 0 {
        printf!("       profile: {}\n", entry.profile);
    }
    printf!(" internal call: {}\n", yes_no(entry.kind.is_internal()));
    printf!("counting boots: {}\n", yes_no(entry.tries.is_some()));
    if let Some(t) = &entry.tries {
        printf!("         tries: {} left, {} done\n", t.left, t.done);
        printf!("  current path: {}\\{}\n", t.directory, t.current_name);
        printf!("     next path: {}\\{}\n", t.directory, t.next_name);
    }
}

/// What to do after a key.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Continue,
    /// The user has to confirm it.
    FirmwareSetup,
    Poweroff,
    Reboot,
    Run,
    /// Go back to the firmware
    Quit,
}

const ENTRY_PADDING: usize = 3;

/// Where everything is on the screen, and what of it has changed.
struct Menu<'a> {
    config: &'a mut Config,
    loaded_image_path: Option<&'a CStr16>,
    console_mode_initial: i64,

    x_max: usize,
    /// How many entries there is room for
    visible_max: usize,
    x_start: usize,
    y_start: usize,
    y_status: usize,
    line_width: usize,
    lines: Vec<CString16>,
    /// As wide as the screen
    clearline: CString16,
    separator: CString16,

    idx_highlight: usize,
    /// The entries that are on the screen
    idx_first: usize,
    idx_last: usize,
    status: Option<CString16>,

    new_mode: bool,
    clear: bool,
    refresh: bool,
}

impl Menu<'_> {
    fn n_entries(&self) -> usize {
        self.config.entries.len()
    }

    /// `n` units of a string that is as wide as the screen.
    fn columns<'s>(&self, full: &'s CString16, n: usize) -> &'s CStr16 {
        full.tail(self.x_max - n)
    }

    /// Finds the place for everything, for a new mode of the console.
    fn layout(&mut self) {
        // No console is smaller than this, and with less there would be negative numbers below.
        let (x_max, y_max) = console_query_mode();
        let (x_max, y_max, n_entries) = (x_max.max(12), y_max.max(4), self.n_entries());
        self.x_max = x_max;

        // A line for the status, and one that is empty
        self.visible_max = y_max - 2;
        let visible_max = self.visible_max;

        // The highlighted entry is in the middle, unless that would leave half of the screen empty.
        let half = visible_max / 2;
        self.idx_first = if n_entries <= visible_max || self.idx_highlight <= half {
            0
        } else if self.idx_highlight >= n_entries - half {
            n_entries - visible_max
        } else {
            self.idx_highlight - half
        };
        self.idx_last = self.idx_first + visible_max - 1;

        let widths = self.config.entries.iter().map(|e| e.title_show.len());
        self.line_width = (widths.max().unwrap_or(0) + 2 * ENTRY_PADDING).min(x_max);
        self.x_start = (x_max - self.line_width) / 2;
        self.y_start = if n_entries < visible_max {
            (visible_max - n_entries) / 2 + 1
        } else {
            0
        };
        self.y_status = (self.y_start + visible_max.min(n_entries) + 1).min(y_max - 1);

        let line_width = self.line_width;
        let line = |e: &BootEntry| {
            let title = &e.title_show;
            let width = line_width - title.len().min(line_width);
            // There has to be room for "=>".
            let padding = (width / 2).max(2);
            let shown = title.len().min(line_width.saturating_sub(padding * 2));
            let spaces = |n: usize| core::iter::repeat_n(u16::from(b' '), n);
            let units: Vec<u16> = spaces(padding)
                .chain(title[..shown].iter().copied())
                .chain(spaces(padding + width % 2))
                .collect();
            CString16::from_units(&units)
        };
        self.lines = self.config.entries.iter().map(line).collect();
        let full = |c: char| CString16::from_units(&alloc::vec![c as u16; x_max]);
        self.clearline = full(' ');
        self.separator = full(if unicode_supported() { '─' } else { '-' });
        self.new_mode = false;
        self.clear = true;
    }

    fn print_entry(&self, i: usize, s: &CStr16) {
        let y = self.y_start + i - self.idx_first;
        let color = if i == self.idx_highlight {
            COLOR_HIGHLIGHT
        } else {
            COLOR_ENTRY
        };
        print_at(self.x_start, y, color, s);
    }

    fn draw_entry(&self, i: usize) {
        self.print_entry(i, &self.lines[i]);
    }

    fn draw_mark(&self, i: usize) {
        if Some(i) == self.config.idx_default_efivar {
            let mark = if unicode_supported() {
                u!(" ►")
            } else {
                u!("=>")
            };
            self.print_entry(i, mark);
        }
    }

    fn draw_status(&mut self) {
        let (x_max, y) = (self.x_max, self.y_status);
        if let Some(status) = &mut self.status {
            // The last character of the last line would make the screen scroll. That is not a problem for the separator.
            status.truncate(x_max - 1);
        }
        let Some(status) = &self.status else {
            print_at(0, y - 1, COLOR_NORMAL, &self.clearline);
            print_at(0, y, COLOR_NORMAL, self.columns(&self.clearline, x_max - 1));
            return;
        };
        let len = status.len();
        let x = (x_max - len) / 2;
        print_at(0, y, COLOR_NORMAL, self.columns(&self.clearline, x));
        con_out().output_string(status);
        let behind = x_max - 1 - x - len;
        con_out().output_string(self.columns(&self.clearline, behind));

        let len = (len.max(self.line_width) + 2 * ENTRY_PADDING).min(x_max);
        print_at(
            (x_max - len) / 2,
            y - 1,
            COLOR_NORMAL,
            self.columns(&self.separator, len),
        );
    }

    fn say(&mut self, status: &CStr16) {
        self.status = Some(status.to_cstring16());
    }

    /// Makes the highlighted entry the preferred one or the default one, or takes that back.
    fn toggle_default(&mut self, preferred: bool) {
        let set = self.config.idx_default_efivar != Some(self.idx_highlight);
        let id = set.then(|| self.config.entries[self.idx_highlight].id.clone());
        let config = &mut *self.config;
        config.idx_default_efivar = set.then_some(self.idx_highlight);
        // There is either one of them.
        (config.entry_preferred_efivar, config.entry_default_efivar) =
            if preferred { (id, None) } else { (None, id) };
        config.use_saved_entry_efivar = false;
        config.use_saved_entry_preferred_efivar = false;
        self.say(match (preferred, set) {
            (true, true) => u!("Preferred boot entry selected."),
            (true, false) => u!("Preferred boot entry cleared."),
            (false, true) => u!("Default boot entry selected."),
            (false, false) => u!("Default boot entry cleared."),
        });
        self.refresh = true;
    }

    /// Whether the user wants to start the entry with this command line.
    fn edit(&mut self) -> bool {
        let entry = &self.config.entries[self.idx_highlight];
        if !self.config.editor || !entry.kind.allow_editor() {
            self.say(u!("Entry does not support editing the command line."));
            return false;
        }
        // Such an image ignores what it is given, unless it has none itself.
        if !entry.kind.allow_editor_in_sb() && secure_boot_enabled() && entry.options.is_some() {
            self.say(u!("Entry not editable in SecureBoot mode."));
            return false;
        }

        // The line may be the last one of the screen, which scrolls if its last character is drawn. For symmetry the first stays free too.
        let (width, y) = (self.x_max - 2, self.y_status);
        print_at(1, y, COLOR_EDIT, self.columns(&self.clearline, width));
        let entry = &mut self.config.entries[self.idx_highlight];
        let run = line_edit(&mut entry.options, width, y);
        // The image does not know them, or no more.
        entry.options_implied = false;
        print_at(1, y, COLOR_NORMAL, self.columns(&self.clearline, width));
        run
    }

    fn change_console_mode(&mut self, reset: bool) {
        let keep = self.config.console_mode == CONSOLE_MODE_KEEP;
        let status = if reset {
            self.config.console_mode_efivar = CONSOLE_MODE_KEEP;
            let mode = if keep {
                self.console_mode_initial
            } else {
                self.config.console_mode
            };
            match console_set_mode(mode) {
                Err(err) => xasprintf!("Error resetting console mode: {err}"),
                Ok(()) if keep => xasprintf!("Console mode reset to firmware default."),
                Ok(()) => xasprintf!("Console mode reset to configuration file default."),
            }
        } else {
            match console_set_mode(CONSOLE_MODE_NEXT) {
                Err(err) => xasprintf!("Error changing console mode: {err}"),
                Ok(()) => {
                    let mode = con_out().mode().Mode;
                    self.config.console_mode_efivar = mode.into();
                    xasprintf!("Console mode changed to {mode}.")
                }
            }
        };
        self.status = Some(status);
        self.new_mode = true;
    }

    fn help(&self) -> CString16 {
        // Less than 80 characters. Q, v, f and Ctrl+l are missing on purpose.
        xasprintf!(
            "(d)efault (t/T)imeout (e)dit (r/R)esolution (p)rint {}{}(h)elp",
            if self.config.auto_poweroff {
                ""
            } else {
                "(O)ff "
            },
            if self.config.auto_reboot {
                ""
            } else {
                "re(B)oot "
            }
        )
    }

    fn version(&self) -> CString16 {
        let uefi = version_parts(ST().Hdr.Revision);
        let firmware = version_parts(ST().FirmwareRevision);
        xasprintf!(
            "systemd-boot {GIT_VERSION} ({EFI_MACHINE_TYPE_NAME}), UEFI Specification {}.{:02}, Vendor {} {}.{:02}",
            uefi.0,
            uefi.1,
            firmware_vendor(),
            firmware.0,
            firmware.1
        )
    }

    fn handle_key(&mut self, key: Key) -> Action {
        const CTRL: u32 = EFI_CONTROL_PRESSED;
        const ALT: u32 = EFI_ALT_PRESSED;
        let last = self.n_entries() - 1;
        match key.parts() {
            // Volume and power are the only keys that phones and tablets have.
            (0, SCAN_UP | SCAN_VOLUME_UP, '\0') | (0, 0, 'k' | 'K') => {
                self.idx_highlight = self.idx_highlight.saturating_sub(1);
            }
            (0, SCAN_DOWN | SCAN_VOLUME_DOWN, '\0') | (0, 0, 'j' | 'J') => {
                self.idx_highlight = (self.idx_highlight + 1).min(last);
            }
            (0, SCAN_HOME, '\0') | (ALT, 0, '<') => {
                self.refresh |= self.idx_highlight > 0;
                self.idx_highlight = 0;
            }
            (0, SCAN_END, '\0') | (ALT, 0, '>') => {
                self.refresh |= self.idx_highlight < last;
                self.idx_highlight = last;
            }
            (0, SCAN_PAGE_UP, '\0') => {
                self.idx_highlight = self.idx_highlight.saturating_sub(self.visible_max);
            }
            (0, SCAN_PAGE_DOWN, '\0') => {
                self.idx_highlight = (self.idx_highlight + self.visible_max).min(last);
            }

            // F3 is a malformed event of EZpad Mini 4s and Teclast X98+ II.
            (0, 0, '\n' | '\r')
            | (0, SCAN_F3, '\0' | '\r')
            | (0, SCAN_RIGHT | SCAN_SUSPEND, '\0') => return Action::Run,

            (0, SCAN_F1, '\0') | (0, 0, 'h' | 'H' | '?') => self.status = Some(self.help()),
            (0, 0, 'Q') => return Action::Quit,
            (0, 0, 'd') => self.toggle_default(true),
            (0, 0, 'D') => self.toggle_default(false),
            (0, 0, '-' | 'T') => self.status = Some(update_timeout_efivar(self.config, false)),
            (0, 0, '+' | 't') => self.status = Some(update_timeout_efivar(self.config, true)),
            (0, 0, 'e' | 'E') => {
                if self.edit() {
                    return Action::Run;
                }
            }
            (0, 0, 'v') => self.status = Some(self.version()),
            (0, 0, 'p' | 'P') => {
                print_status(self.config, self.loaded_image_path);
                self.clear = true;
            }
            // Not 'l', that is the first Linux.
            (CTRL, 0, 'l' | '\x0c') | (0, 0, 'L') => self.clear = true,
            (0, 0, 'r') => self.change_console_mode(false),
            (0, 0, 'R') => self.change_console_mode(true),

            // The keys that manufacturers use for this
            (0, 0, 'f' | 'F') | (0, SCAN_F2 | SCAN_F10 | SCAN_DELETE | SCAN_ESC, '\0') => {
                if get_os_indications_supported() & EFI_OS_INDICATIONS_BOOT_TO_FW_UI != 0 {
                    self.say(u!("Press Enter to reboot into firmware interface."));
                    return Action::FirmwareSetup;
                }
                self.say(u!("Reboot into firmware interface not supported."));
            }

            // Only as capital letters, so that nobody hits them by accident.
            (0, 0, 'O') => return Action::Poweroff,
            (0, 0, 'B') => return Action::Reboot,

            _ => {
                let start = self.idx_highlight + 1;
                if let Some(i) = entry_lookup_key(self.config, start, key.unicode) {
                    self.idx_highlight = i;
                    self.refresh = true;
                }
            }
        }
        Action::Continue
    }

    /// Scrolls so that the highlighted entry is visible.
    fn scroll(&mut self) {
        if self.idx_highlight > self.idx_last {
            self.idx_last = self.idx_highlight;
            self.idx_first = 1 + self.idx_highlight - self.visible_max;
            self.refresh = true;
        } else if self.idx_highlight < self.idx_first {
            self.idx_first = self.idx_highlight;
            self.idx_last = self.idx_highlight + self.visible_max - 1;
            self.refresh = true;
        }
    }

    /// Draws and waits for keys until there is something to do. The timer ends with the first key.
    fn run(&mut self, mut timeout_remain: u64) -> Action {
        let mut action = Action::Continue;
        let mut highlight_prev = None;
        while [Action::Continue, Action::FirmwareSetup].contains(&action) {
            if self.new_mode {
                self.layout();
            }
            if self.clear {
                clear_screen(COLOR_NORMAL);
                self.clear = false;
                self.refresh = true;
            }
            if self.refresh {
                let end = (self.idx_last + 1).min(self.n_entries());
                for i in self.idx_first..end {
                    self.draw_entry(i);
                    self.draw_mark(i);
                }
                self.refresh = false;
            } else if let Some(prev) = highlight_prev {
                self.draw_entry(prev);
                self.draw_entry(self.idx_highlight);
                self.draw_mark(prev);
                self.draw_mark(self.idx_highlight);
            }
            highlight_prev = None;

            if timeout_remain > 0 {
                self.status = Some(xasprintf!("Boot in {timeout_remain}s."));
            }
            self.draw_status();

            // So many times that one can hear which entry it is.
            if self.config.beep {
                beep(u32::try_from(self.idx_highlight + 1).unwrap_or(u32::MAX));
            }

            let second = 1000 * 1000;
            let timeout = if timeout_remain > 0 { second } else { u64::MAX };
            let key = match console_key_read(timeout) {
                Ok(key) => key,
                // This should not happen.
                Err(EFI_NOT_READY) => continue,
                Err(EFI_TIMEOUT) if timeout_remain > 1 => {
                    timeout_remain -= 1;
                    continue;
                }
                Err(_) => return Action::Run,
            };
            timeout_remain = 0;
            self.status = None;

            if action == Action::FirmwareSetup {
                if matches!(key.parts(), (0, 0, '\r' | '\n')) && set_reboot_into_firmware().is_ok()
                {
                    return action;
                }
                action = Action::Continue;
                continue;
            }

            let prev = self.idx_highlight;
            action = self.handle_key(key);
            self.scroll();
            if !self.refresh && self.idx_highlight != prev {
                highlight_prev = Some(prev);
            }
        }
        action
    }
}

/// Writes what the user has changed, only once at the end, since each time wears out the memory of the firmware.
fn save_changes(config: &Config, saved: (Option<usize>, i64, u64)) {
    let set = |name, value: Option<&CStr16>| {
        let _ = match value {
            Some(value) => efivar_set_str16(&LOADER_GUID, name, value, EFI_VARIABLE_NON_VOLATILE),
            None => efivar_unset(&LOADER_GUID, name, EFI_VARIABLE_NON_VOLATILE),
        };
    };
    let (default_efivar, console_mode_efivar, timeout_efivar) = saved;
    if default_efivar != config.idx_default_efivar {
        let preferred = config.entry_preferred_efivar.as_deref();
        set(u!("LoaderEntryPreferred"), preferred);
        set(
            u!("LoaderEntryDefault"),
            config.entry_default_efivar.as_deref(),
        );
    }
    if console_mode_efivar != config.console_mode_efivar {
        let mode = config.console_mode_efivar;
        let mode = (mode != CONSOLE_MODE_KEEP).then(|| xasprintf!("{mode}"));
        set(u!("LoaderConfigConsoleMode"), mode.as_deref());
    }
    if timeout_efivar != config.timeout_sec_efivar {
        let timeout = match config.timeout_sec_efivar {
            TIMEOUT_UNSET => None,
            TIMEOUT_MENU_FORCE => Some(u!("menu-force").to_cstring16()),
            TIMEOUT_MENU_HIDDEN => Some(u!("menu-hidden").to_cstring16()),
            t => Some(xasprintf!("{t}")),
        };
        set(u!("LoaderConfigTimeout"), timeout.as_deref());
    }
}

/// Lets the user choose an entry. None if they want to leave.
pub fn menu_run(config: &mut Config, loaded_image_path: Option<&CStr16>) -> Option<usize> {
    let saved = (
        config.idx_default_efivar,
        config.console_mode_efivar,
        config.timeout_sec_efivar,
    );
    let console_mode_initial = con_out().mode().Mode.into();

    let _ = graphics_mode(false);
    con_in().reset(false);
    con_out().enable_cursor(false);
    // Some firmware does not clear the screen unless there is something on it.
    printf!("\r \r");

    let mode = if config.console_mode_efivar == CONSOLE_MODE_KEEP {
        config.console_mode
    } else {
        config.console_mode_efivar
    };
    if let Err(err) = console_set_mode(mode) {
        clear_screen(COLOR_NORMAL);
        log_error_status!(err, "Error switching console mode");
    }

    let timeout = match config.timeout_sec {
        TIMEOUT_MENU_FORCE => 0,
        t => t,
    };
    let mut menu = Menu {
        idx_highlight: config.idx_default,
        config,
        loaded_image_path,
        console_mode_initial,
        x_max: 0,
        visible_max: 0,
        x_start: 0,
        y_start: 0,
        y_status: 0,
        line_width: 0,
        lines: Vec::new(),
        clearline: CString16::new(),
        separator: CString16::new(),
        idx_first: 0,
        idx_last: 0,
        status: None,
        new_mode: true,
        clear: true,
        refresh: true,
    };
    let action = menu.run(timeout);
    let chosen = menu.idx_highlight;
    save_changes(config, saved);

    match action {
        Action::Poweroff => reset(EfiResetShutdown),
        Action::Reboot | Action::FirmwareSetup => reset(EfiResetCold),
        Action::Run | Action::Quit | Action::Continue => {}
    }
    clear_screen(COLOR_NORMAL);
    (action == Action::Run).then_some(chosen)
}

#[cfg(test)]
#[path = "../tests/boot/menu.rs"]
mod tests;
