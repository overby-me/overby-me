//! `src/xdg-autostart-generator/xdg-autostart-service.c`

use std::io::Write;

use sd_basic::conf_parser::{
    ConfigItem, ConfigParseFlags, ConfigTableItem, ParseContext, config_item_table_lookup,
    config_parse,
};
use sd_basic::config::LIBEXECDIR;
use sd_basic::escape::{ShellEscapeFlags, UnescapeFlags, cescape, cunescape, quote_command_line};
use sd_basic::extract_word::ExtractFlags;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_WARNING};
use sd_basic::parse_util::parse_boolean;
use sd_basic::path_util::{find_executable, path_is_absolute, path_join};
use sd_basic::specifier::specifier_escape;
use sd_basic::strv::strv_split_full;
use sd_basic::unit_name::unit_name_escape;
use sd_basic::user_util::get_home_dir;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno, log_info_errno,
    log_syntax, log_warning, log_warning_errno_field,
};
use sd_shared::generator::{UnitFile, generator_add_symlink, generator_open_unit_file};
use sd_shared::{log_full_synthetic, unit_write};

/// What we use of a desktop file.
#[derive(Default)]
pub struct XdgAutostartService {
    pub name: String,
    pub path: String,
    /// Name=
    pub description: Option<String>,

    /// Purely as an assertion check.
    pub type_: Option<String>,
    pub exec_string: Option<String>,
    pub working_directory: Option<String>,

    pub only_show_in: Option<Vec<String>>,
    pub not_show_in: Option<Vec<String>>,

    pub try_exec: Option<String>,
    /// Mostly specific to GNOME.
    pub autostart_condition: Option<String>,
    pub kde_autostart_condition: Option<String>,

    pub gnome_autostart_phase: Option<String>,

    pub hidden: bool,
    pub systemd_skip: bool,
}

pub fn xdg_autostart_service_translate_name(name: &str) -> String {
    let escaped = unit_name_escape(name.strip_suffix(".desktop").unwrap_or(name));
    format!("app-{escaped}@autostart.service")
}

fn xdg_config_parse_bool(c: &ParseContext<'_>, b: &mut bool) -> Result<bool> {
    *b = parse_boolean(c.rvalue).map_err(|_e| {
        log_syntax!(c.at(), LOG_ERR, "Invalid value for boolean: {}", c.rvalue);
        Errno::EINVAL
    })?;
    Ok(true)
}

fn xdg_unescape_string(c: &ParseContext<'_>, s: &str) -> Result<String> {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(char) = chars.next() {
        if char != '\\' {
            out.push(char);
            continue;
        }
        out.push(match chars.next() {
            Some('s') => ' ',
            Some('n') => '\n',
            Some('t') => '\t',
            Some('r') => '\r',
            Some('\\') => '\\',
            // Technically only permitted for lists.
            Some(';') => ';',
            other => {
                match other {
                    Some(other) => {
                        log_syntax!(c.at(), LOG_ERR, "Undefined escape sequence \\{other}.");
                    }
                    // As C, whose message ends with the string.
                    None => log_syntax!(c.at(), LOG_ERR, "Undefined escape sequence \\"),
                }
                return Err(Errno::EINVAL);
            }
        });
    }
    Ok(out)
}

fn xdg_config_parse_string(c: &ParseContext<'_>, out: &mut Option<String>) -> Result<bool> {
    // XDG does not allow duplicate definitions.
    if out.is_some() {
        log_syntax!(
            c.at(),
            LOG_WARNING,
            "Key {} was defined multiple times, ignoring.",
            c.lvalue
        );
        return Ok(false);
    }
    *out = Some(xdg_unescape_string(c, c.rvalue)?);
    Ok(true)
}

fn xdg_config_parse_strv(c: &ParseContext<'_>, ret_sv: &mut Option<Vec<String>>) -> Result<bool> {
    // XDG does not allow duplicate definitions.
    if ret_sv.is_some() {
        log_syntax!(
            c.at(),
            LOG_WARNING,
            "Key {} was already defined, ignoring.",
            c.lvalue
        );
        return Ok(false);
    }

    // The strv functions do not handle the escaping correctly.
    let mut sv = Vec::new();
    let mut push = |s: &str| -> Result {
        if !s.is_empty() {
            sv.push(xdg_unescape_string(c, s)?);
        }
        Ok(())
    };
    let mut start = 0;
    let mut chars = c.rvalue.char_indices();
    while let Some((i, char)) = chars.next() {
        match char {
            '\\' => match chars.next() {
                Some((_, e)) if !"sntr\\;".contains(e) => {
                    log_syntax!(c.at(), LOG_WARNING, "Undefined escape sequence \\{e}.");
                    return Ok(false);
                }
                _ => {}
            },
            ';' => {
                push(&c.rvalue[start..i])?;
                start = i + 1;
            }
            _ => {}
        }
    }
    // The last one needs no separator.
    push(&c.rvalue[start..])?;

    *ret_sv = Some(sv);
    Ok(true)
}

macro_rules! items {
    ($($lvalue:literal => $function:ident($field:ident);)*) => {
        [$(ConfigTableItem {
            section: Some("Desktop Entry"),
            lvalue: $lvalue,
            parse: |c, s: &mut XdgAutostartService| $function(c, &mut s.$field),
            ltype: 0,
        }),*]
    };
}

/// All others are ignored, as CONFIG_PARSE_RELAXED asks for, and need not be listed.
static ITEMS: [ConfigTableItem<XdgAutostartService>; 12] = items! {
    "Name" => xdg_config_parse_string(description);
    "Exec" => xdg_config_parse_string(exec_string);
    "Path" => xdg_config_parse_string(working_directory);
    "TryExec" => xdg_config_parse_string(try_exec);
    "Type" => xdg_config_parse_string(type_);
    "OnlyShowIn" => xdg_config_parse_strv(only_show_in);
    "NotShowIn" => xdg_config_parse_strv(not_show_in);
    "Hidden" => xdg_config_parse_bool(hidden);
    "AutostartCondition" => xdg_config_parse_string(autostart_condition);
    "X-KDE-autostart-condition" => xdg_config_parse_string(kde_autostart_condition);
    "X-GNOME-Autostart-Phase" => xdg_config_parse_string(gnome_autostart_phase);
    "X-systemd-skip" => xdg_config_parse_bool(systemd_skip);
};

pub fn xdg_autostart_service_parse_desktop(path: &str) -> XdgAutostartService {
    let mut service = XdgAutostartService {
        path: path.into(),
        ..XdgAutostartService::default()
    };
    let lookup = |section: Option<&str>, lvalue: &str| -> Option<ConfigItem<XdgAutostartService>> {
        config_item_table_lookup(&ITEMS)(section, lvalue)
    };
    let r = config_parse(
        None,
        path,
        None,
        Some(&["Desktop Entry"]),
        &lookup,
        ConfigParseFlags::RELAXED | ConfigParseFlags::WARN,
        &mut service,
    );
    // Only hidden, so that it still masks others.
    if let Err(e) = r {
        log_warning_errno_field!(e, "Failed to parse {path}, ignoring it");
        service.hidden = true;
    }
    service
}

/// These are assumed to never be part of another argument, as that does not make any sense when they can be empty.
const FIELD_CODES: &[&str] = &[
    "%f", "%F", "%u", "%U", "%d", "%D", "%n", "%N", "%i", "%c", "%k", "%v", "%m",
];

/// Makes the path of the program absolute, since the `$PATH` of the manager may be another one, and strips the fields that
/// XDG defines. That needs parsing the command line. Unlike in XDG ' quotes as well as ".
pub fn xdg_autostart_format_exec_start(exec: &str) -> Result<String> {
    let exec_split = strv_split_full(exec, None, ExtractFlags::UNQUOTE | ExtractFlags::RELAX)?;
    if exec_split.is_empty() {
        return Err(log_full_synthetic!(
            LOG_WARNING,
            Errno::EINVAL,
            "Exec line is empty"
        ));
    }

    let mut args = Vec::new();
    for (i, word) in exec_split.iter().enumerate() {
        let c = cunescape(word, UnescapeFlags::empty())
            .map_err(|e| log_debug_errno!(e, "Failed to unescape '{word}'"))?;
        if i == 0 {
            args.push(
                find_executable(&c)
                    .map_err(|e| log_info_errno!(e, "Exec binary '{c}' does not exist"))?,
            );
            continue;
        }
        if FIELD_CODES.contains(&c.as_str()) {
            continue;
        }

        // "%%" is a %, and so is what is left over of invalid fields. All of them get quoted.
        let percent = c.replace("%%", "%").replace('%', "%%");

        // The specification does not say so, but older KDE code had a more shell-like syntax.
        match percent.strip_prefix('~') {
            Some(rest) if rest.is_empty() || path_is_absolute(rest) => {
                args.push(path_join(&[&get_home_dir()?, rest]));
            }
            _ => args.push(percent),
        }
    }
    Ok(quote_command_line(&args, ShellEscapeFlags::EMPTY))
}

fn xdg_autostart_generate_desktop_condition(
    service: &XdgAutostartService,
    f: &mut UnitFile,
    test_binary: &str,
    condition: Option<&str>,
) {
    let Some(condition) = condition.filter(|c| !c.is_empty()) else {
        return;
    };
    let binary = match find_executable(test_binary) {
        Ok(binary) => binary,
        Err(e) => {
            log_full_errno!(
                if e == Errno::ENOENT {
                    LOG_DEBUG
                } else {
                    LOG_WARNING
                },
                e,
                "{}: ExecCondition executable {test_binary} not found, unit will not be started automatically",
                service.path
            );
            unit_write!(
                f,
                "# ExecCondition using {test_binary} skipped due to missing binary.\n"
            );
            return;
        }
    };
    let e_condition = cescape(condition);
    log_debug!(
        "{}: ExecCondition converted to {binary} --condition \"{e_condition}\"{}",
        service.path,
        glyph(Glyph::Ellipsis)
    );
    unit_write!(f, "ExecCondition={binary} --condition \"{e_condition}\"\n");
}

/// Whether there should be a unit. If so, returns its command line.
fn check_service(service: &XdgAutostartService) -> Option<String> {
    let path = &service.path;
    if service.hidden {
        log_debug!("{path}: not generating unit, entry is hidden.");
        return None;
    }
    if service.systemd_skip {
        log_debug!("{path}: not generating unit, marked as skipped by generator.");
        return None;
    }
    if service.type_.as_deref() != Some("Application") {
        log_debug!(
            "{path}: not generating unit, Type={} is not supported.",
            service.type_.as_deref().unwrap_or("(null)")
        );
        return None;
    }
    let Some(exec_string) = &service.exec_string else {
        log_warning!("{path}: not generating unit, no Exec= line.");
        return None;
    };

    // A unit could not check this properly.
    if let Some(try_exec) = &service.try_exec
        && let Err(e) = find_executable(try_exec)
    {
        log_full_errno!(
            if e == Errno::ENOENT {
                LOG_DEBUG
            } else {
                LOG_WARNING
            },
            e,
            "{path}: not generating unit, could not find TryExec= binary {try_exec}"
        );
        return None;
    }

    match xdg_autostart_format_exec_start(exec_string) {
        Ok(exec_start) => Some(exec_start),
        Err(Errno::ENOENT) => {
            log_full_synthetic!(
                LOG_INFO,
                Errno::ENOENT,
                "{path}: not generating unit, executable specified in Exec= does not exist."
            );
            None
        }
        Err(e) => {
            log_full_errno!(
                LOG_WARNING,
                e,
                "{path}: not generating unit, error parsing Exec= line"
            );
            None
        }
    }
}

pub fn xdg_autostart_service_generate_unit(service: &XdgAutostartService, dest: &str) -> Result {
    let Some(exec_start) = check_service(service) else {
        return Ok(());
    };
    let path = &service.path;

    let mut only_show_in = service.only_show_in.clone().unwrap_or_default();
    let mut not_show_in = service.not_show_in.clone().unwrap_or_default();
    // GNOME starts entries with a phase by other means, those without have none of the phase "Application". If nobody is
    // left who would load the unit, there is no need for one.
    if service.gnome_autostart_phase.is_some() {
        let n = only_show_in.len();
        only_show_in.retain(|d| d != "GNOME");
        if only_show_in.is_empty() && n > 0 {
            log_debug!("{path}: GNOME startup phases are handled separately. Skipping.");
            return Ok(());
        }
        log_debug!(
            "{path}: GNOME startup phases are handled separately, marking as NotShowIn=GNOME."
        );
        not_show_in.push("GNOME".into());
    }

    let mut f = generator_open_unit_file(dest, None, &service.name)?;
    unit_write!(
        &mut f,
        "[Unit]\n\
         Documentation=man:systemd-xdg-autostart-generator(8)\n\
         SourcePath={}\n\
         PartOf=graphical-session.target\n\n",
        specifier_escape(path)
    );
    if let Some(description) = &service.description {
        unit_write!(&mut f, "Description={}\n", specifier_escape(description));
    }
    // Only start after the session is ready.
    unit_write!(&mut f, "After=graphical-session.target\n");

    unit_write!(
        &mut f,
        "\n[Service]\n\
         Type=exec\n\
         ExitType=cgroup\n\
         ExecStart=:{exec_start}\n\
         Restart=no\n\
         TimeoutStopSec=5s\n\
         Slice=app.slice\n"
    );
    if let Some(working_directory) = &service.working_directory {
        unit_write!(&mut f, "WorkingDirectory=-{}\n", cescape(working_directory));
    }

    if !only_show_in.is_empty() || !not_show_in.is_empty() {
        unit_write!(
            &mut f,
            "ExecCondition={LIBEXECDIR}/systemd-xdg-autostart-condition \"{}\" \"{}\"\n",
            cescape(only_show_in.join(":")),
            cescape(not_show_in.join(":"))
        );
    }
    xdg_autostart_generate_desktop_condition(
        service,
        &mut f,
        "gnome-systemd-autostart-condition",
        service.autostart_condition.as_deref(),
    );
    xdg_autostart_generate_desktop_condition(
        service,
        &mut f,
        "kde-systemd-start-condition",
        service.kde_autostart_condition.as_deref(),
    );

    let name = &service.name;
    f.flush()
        .map_err(|e| log_error_errno!(e, "Failed to write unit {name}"))?;

    log_debug!(
        "{path}: symlinking {name} in xdg-desktop-autostart.target/.wants{}",
        glyph(Glyph::Ellipsis)
    );
    generator_add_symlink(dest, "xdg-desktop-autostart.target", "wants", name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translate_name() {
        assert_eq!(
            xdg_autostart_service_translate_name("a-b.blub.desktop"),
            "app-a\\x2db.blub@autostart.service"
        );
    }

    #[test]
    fn xdg_format_exec_start() {
        let home = get_home_dir().unwrap();
        // The programs need not be in /bin here.
        let path = |name: &str| {
            let p = format!("/bin/{name}");
            find_executable(&p)
                .or_else(|_| find_executable(name))
                .unwrap()
        };
        let (sleep, ls) = (path("sleep"), path("ls"));
        for (exec, expected) in [
            (format!("{sleep} 100"), format!("{sleep} 100")),
            // All standardised % identifiers are stripped.
            (
                format!("{sleep} %f \"%F\" %u %U %d %D\t%n %N %i %c %k %v %m"),
                sleep.clone(),
            ),
            // Unknown ones currently remain, but are escaped.
            (format!("{sleep} %X \"%Y\""), format!("{sleep} %%X %%Y")),
            (format!("{sleep} \";\\\"\""), format!("{sleep} \";\\\"\"")),
            // The tilde is expanded only if standalone or at the start of a path.
            (format!("{ls} ~"), format!("{ls} {home}")),
            (format!("{ls} \"~/foo\""), format!("{ls} {home}/foo")),
            (format!("{ls} ~foo"), format!("{ls} ~foo")),
            (format!("{ls} foo~"), format!("{ls} foo~")),
        ] {
            assert_eq!(
                xdg_autostart_format_exec_start(&exec).as_deref(),
                Ok(expected.as_str()),
                "{exec}"
            );
        }
    }

    fn parse(i: usize, contents: &str) -> XdgAutostartService {
        let path = std::env::temp_dir().join(format!(
            "test-xdg-autostart-parser.{}.{i}",
            std::process::id()
        ));
        std::fs::write(&path, contents).unwrap();
        let service = xdg_autostart_service_parse_desktop(path.to_str().unwrap());
        std::fs::remove_file(&path).unwrap();
        service
    }

    #[test]
    fn xdg_desktop_parse() {
        let strv = |l: &[&str]| Some(l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>());

        // Whitespace around = is ignored. The entries are "C", "", "D\;" and "E".
        let s = parse(
            0,
            "[Desktop Entry]\n\
             Exec\t =\t /bin/sleep 100\n\
             OnlyShowIn = A;B;\n\
             NotShowIn=C;;D\\\\\\;;E\n",
        );
        assert_eq!(s.exec_string.as_deref(), Some("/bin/sleep 100"));
        assert_eq!(s.only_show_in, strv(&["A", "B"]));
        assert_eq!(s.not_show_in, strv(&["C", "D\\;", "E"]));
        assert!(!s.hidden);

        // The second entry is not permissible and will be ignored (and an error logged).
        let s = parse(1, "[Desktop Entry]\nExec=a\nExec=b\n");
        assert_eq!(s.exec_string.as_deref(), Some("a"));

        assert!(parse(2, "[Desktop Entry]\nHidden=\t true\n").hidden);
        assert!(parse(3, "[Desktop Entry]\nHidden=\t True\n").hidden);
    }

    #[test]
    fn broken_escapes_and_booleans_hide_the_entry() {
        for (i, line) in ["Name=\\x", "Name=\\ ", "OnlyShowIn=a;b\\ ", "Hidden=maybe"]
            .iter()
            .enumerate()
        {
            assert!(
                parse(10 + i, &format!("[Desktop Entry]\n{line}\n")).hidden,
                "{line}"
            );
        }
        // But for a list an unknown escape only drops the setting.
        let s = parse(20, "[Desktop Entry]\nOnlyShowIn=a;\\x\nOnlyShowIn=b\n");
        assert!(!s.hidden && s.only_show_in == Some(vec!["b".into()]));
        // An empty list is one that was set.
        let s = parse(21, "[Desktop Entry]\nOnlyShowIn=\nOnlyShowIn=b\n");
        assert_eq!(s.only_show_in, Some(Vec::new()));
    }
}
