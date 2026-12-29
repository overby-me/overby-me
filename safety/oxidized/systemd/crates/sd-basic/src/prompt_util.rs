//! `src/shared/prompt-util.c`, except for `mute_console()`, which needs Varlink.

use std::io::Write;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::ansi_color::ANSI_NORMAL;
use crate::errno::{Errno, Result};
use crate::fd_util::stdio_fds;
use crate::glyph_util::{Glyph, emoji_enabled, glyph};
use crate::os_util::{
    os_release_pretty_name, parse_os_release, unescape_fancy_name, use_fancy_name,
};
use crate::parse_util::{parse_boolean, safe_atou};
use crate::strv::{strv_contains, strv_find_closest};
use crate::terminal_util::{
    ANSI_ERASE_TO_END_OF_LINE, GetCompletionsFlags, ask_string_full, lines, show_menu,
    terminal_get_cursor_position, terminal_is_dumb,
};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct PromptFlags: u32 {
        /// The question need not be answered.
        const MAY_SKIP = 1 << 0;
        /// Show the menu when "list" is entered.
        const SHOW_MENU = 1 << 1;
        /// Show it right away, too.
        const SHOW_MENU_NOW = 1 << 2;
        const HIDE_MENU_HINT = 1 << 3;
        const HIDE_SKIP_HINT = 1 << 4;
        /// `is_valid` logs on its own.
        const SILENT_VALIDATE = 1 << 5;
    }
}

/// New lists for `menu` and `accepted`.
pub type RefreshCallback<'a> = &'a mut dyn FnMut() -> Result<(Vec<String>, Option<Vec<String>>)>;

pub type IsValidCallback<'a> = &'a mut dyn FnMut(&str) -> Result<bool>;

/// The parameters of `prompt_loop()`.
#[derive(Default)]
pub struct Prompt<'a> {
    pub text: &'a str,
    pub emoji: Option<Glyph>,
    pub prefill: Option<&'a str>,
    /// Choices to suggest.
    pub menu: &'a [String],
    /// Choices to accept, usually more than there are in the menu. `None` for anything.
    pub accepted: Option<&'a [String]>,
    pub ellipsize_percentage: usize,
    pub n_columns: Option<usize>,
    pub column_width: Option<usize>,
    pub is_valid: Option<IsValidCallback<'a>>,
    /// Called before the menu is shown again.
    pub refresh: Option<RefreshCallback<'a>>,
    pub flags: PromptFlags,
}

/// Asks until there is a valid answer, which may be the number of an item of the menu. `None` if the
/// question was skipped.
pub fn prompt_loop(prompt: Prompt<'_>) -> Result<Option<String>> {
    let Prompt {
        text,
        prefill,
        ellipsize_percentage,
        n_columns,
        column_width,
        mut is_valid,
        mut refresh,
        flags,
        ..
    } = prompt;
    let mut menu = prompt.menu.to_vec();
    let mut accepted = prompt.accepted.map(<[String]>::to_vec);

    // Simpler characters might work where emojis do not, for example on the Linux console.
    let emoji = if emoji_enabled() {
        prompt.emoji
    } else {
        Some(Glyph::TriangularBullet)
    };

    let show = |menu: &[String]| -> Result {
        show_menu(
            menu,
            n_columns,
            column_width,
            ellipsize_percentage,
            None,
            true,
        )
        .map_err(|e| log_error_errno!(e, "Failed to show menu"))?;
        println!();
        Ok(())
    };
    if flags.contains(PromptFlags::SHOW_MENU_NOW) && !menu.is_empty() {
        show(&menu)?;
    }

    loop {
        let mut hints = Vec::new();
        if !flags.contains(PromptFlags::HIDE_MENU_HINT) && !menu.is_empty() {
            hints.push("\"list\" to list options");
        }
        if flags.contains(PromptFlags::MAY_SKIP) && !flags.contains(PromptFlags::HIDE_SKIP_HINT) {
            hints.push("empty to skip");
        }
        let hints = if hints.is_empty() {
            String::new()
        } else {
            format!(" ({})", hints.join(", "))
        };
        let emoji = emoji.map(|e| format!("{} ", glyph(e))).unwrap_or_default();

        let mut get_completions = |_: &str, f: GetCompletionsFlags| {
            let preselect = f.contains(GetCompletionsFlags::PRESELECT);
            let mut l = accepted
                .as_ref()
                .filter(|_| !preselect)
                .unwrap_or(&menu)
                .clone();
            // Not offered as the answer, but one may type it.
            if !preselect && !l.is_empty() {
                l.push("list".into());
            }
            Ok(l)
        };
        let p = ask_string_full(
            prefill,
            Some(&mut get_completions),
            &format!("{emoji}{text}{hints}: "),
        )
        .map_err(|e| log_error_errno!(e, "Failed to query user"))?;

        if p.is_empty() {
            if flags.contains(PromptFlags::MAY_SKIP) {
                log_info!("No data entered, skipping.");
                return Ok(None);
            }
            log_info!("No data entered, try again.");
            continue;
        }

        if flags.contains(PromptFlags::SHOW_MENU) && p == "list" {
            println!();
            if let Some(refresh) = &mut refresh {
                (menu, accepted) = refresh()?;
            }
            if menu.is_empty() {
                log_warning!("No entries known.");
                continue;
            }
            show(&menu)?;
            continue;
        }

        if let Ok(u) = safe_atou(&p) {
            let Some(item) = (u as usize).checked_sub(1).and_then(|i| menu.get(i)) else {
                log_error!("Specified entry number out of range.");
                continue;
            };
            log_info!("Selected '{item}'.");
            return Ok(Some(item.clone()));
        }

        let mut good = accepted.as_ref().is_none_or(|l| strv_contains(l, &p));
        if good && let Some(is_valid) = &mut is_valid {
            good = is_valid(&p)?;
        }
        if good {
            return Ok(Some(p));
        }
        if !flags.contains(PromptFlags::SILENT_VALIDATE) {
            match strv_find_closest(accepted.as_ref().unwrap_or(&menu), &p) {
                Some(best_match) => log_error!("Invalid input '{p}', did you mean '{best_match}'?"),
                None => log_error!("Invalid input '{p}'."),
            }
        }
    }
}

/// `None` if nothing was entered, so that the default applies.
pub fn prompt_loop_yes_no(question: &str, prefill: Option<&str>) -> Result<Option<bool>> {
    let reply = prompt_loop(Prompt {
        text: question,
        emoji: Some(Glyph::WarningSign),
        prefill,
        menu: &["yes".into(), "no".into()],
        ellipsize_percentage: 20,
        n_columns: Some(2),
        column_width: Some(40),
        is_valid: Some(&mut |name| Ok(parse_boolean(name).is_ok())),
        flags: PromptFlags::SHOW_MENU
            | PromptFlags::MAY_SKIP
            | PromptFlags::HIDE_MENU_HINT
            | PromptFlags::HIDE_SKIP_HINT,
        ..Default::default()
    })?;
    // The menu does not have anything else, nor does is_valid() let it pass.
    reply.map(|reply| parse_boolean(&reply)).transpose()
}

/// Bright white on blue.
const ANSI_COLOR_CHROME: &str = "\x1b[0;44;1;37m";

/// The number of lines of the terminal while the bars are shown, else 0.
static CHROME_VISIBLE: AtomicU32 = AtomicU32::new(0);

/// The default for the bar at the bottom, and its color if os-release has one.
fn chrome_bottom(urlify: impl Fn(&str, &str) -> String) -> (String, Option<String>) {
    let [
        pretty_name,
        fancy_name,
        os_name,
        ansi_color,
        ansi_color_reverse,
        documentation_url,
    ] = parse_os_release(
        None,
        [
            "PRETTY_NAME",
            "FANCY_NAME",
            "NAME",
            "ANSI_COLOR",
            "ANSI_COLOR_REVERSE",
            "DOCUMENTATION_URL",
        ],
    )
    .unwrap_or_else(|e| {
        if e == Errno::ENOENT {
            log_debug_errno!(e, "Failed to read os-release file, ignoring");
        } else {
            log_warning_errno!(e, "Failed to read os-release file, ignoring");
        }
        Default::default()
    });

    let color = ansi_color_reverse.map(|c| format!("\x1b[0;{c}m"));
    let bar = color.as_deref().unwrap_or(ANSI_COLOR_CHROME);
    let c = ansi_color.as_deref().unwrap_or("0");
    let fancy_name = fancy_name.and_then(|name| unescape_fancy_name(&name));
    let mut b = match &fancy_name {
        Some(name) if use_fancy_name(Some(name)) => {
            format!("\x1b[0;{c}m \x1b[0m{name}\x1b[0;{c}m {bar}")
        }
        _ => {
            let name = os_release_pretty_name(pretty_name.as_deref(), os_name.as_deref());
            format!("\x1b[0;{c}m {name} {bar}")
        }
    };
    if let Some(url) = documentation_url {
        b += &format!(
            " - See {} for more information.",
            urlify(&url, "documentation")
        );
    }
    (b, color)
}

/// Clears the screen, puts a blue bar at the top and at the bottom, and keeps the output in between.
/// `None` for the bottom shows the name of the operating system, with a link made by `urlify`, which
/// is `terminal_urlify()`. Returns false if the terminal is not suitable.
pub fn chrome_show(top: &str, bottom: Option<&str>, urlify: impl Fn(&str, &str) -> String) -> bool {
    if terminal_is_dumb() {
        return false;
    }
    let n = lines();
    if n < 12 {
        return false;
    }

    let (bottom, color) = match bottom {
        Some(bottom) => (bottom.to_owned(), None),
        None => chrome_bottom(urlify),
    };
    let color = color.as_deref().unwrap_or(ANSI_COLOR_CHROME);
    const EOL: &str = ANSI_ERASE_TO_END_OF_LINE;

    let mut out = String::from("\x1b[H\x1b[2J");
    // Three blue lines at the top, followed by an empty one.
    out +=
        &format!("\x1b[1;1H{color}{EOL}\n{color}     {top}{EOL}\n{color}{EOL}\n{ANSI_NORMAL}{EOL}");
    // Three blue lines at the bottom, preceded by an empty one.
    out += &format!(
        "\x1b[{};1H{ANSI_NORMAL}{EOL}\n{color}{EOL}\n{color}    {bottom}{EOL}\n{color}{EOL}{ANSI_NORMAL}",
        n - 3
    );
    // Scroll only what is in between, and begin there.
    out += &format!("\x1b[5;{}r\x1b[5;1H", n - 4);
    let mut stdout = crate::stdio::stdout();
    let _ = stdout
        .write_all(out.as_bytes())
        .and_then(|()| stdout.flush());

    CHROME_VISIBLE.store(n, Ordering::Relaxed);
    true
}

/// Undoes `chrome_show()`.
pub fn chrome_hide() {
    let n = CHROME_VISIBLE.swap(0, Ordering::Relaxed);
    if n == 0 {
        return;
    }
    let [stdin, stdout, _] = stdio_fds();
    let saved_row = match terminal_get_cursor_position(stdin, stdout) {
        Ok((row, _)) => row,
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to get terminal cursor position, skipping chrome hiding"
            );
            return;
        }
    };

    const CLEAR: &str = "\x1b[0m\x1b[K";
    let out = format!(
        "\x1b[{};1H{CLEAR}\n{CLEAR}\n{CLEAR}\x1b[r\n\x1b[{};1H",
        n - 2,
        // Where it was, but not in what were the bars.
        saved_row.clamp(5, n - 4)
    );
    let mut stdout = crate::stdio::stdout();
    let _ = stdout
        .write_all(out.as_bytes())
        .and_then(|()| stdout.flush());
}

#[cfg(test)]
#[path = "tests/prompt_util.rs"]
mod tests;
