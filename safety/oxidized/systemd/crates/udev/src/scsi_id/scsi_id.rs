//! scsi_id: `src/udev/scsi_id/scsi_id.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::fs::File;
use std::io::{BufReader, Write};
use std::process::ExitCode;

use sd_basic::device_nodes::encode_devnode_name;
use sd_basic::errno::errno_of;
use sd_basic::extract_word::{ExtractFlags, extract_many_words};
use sd_basic::fileio::read_line;
use sd_basic::log::{LOG_DEBUG, LogTarget, log_open, log_set_max_level, log_set_target};
use sd_basic::parse_util::safe_atoi;
use sd_basic::string_util::string_has_cc;
use sd_basic::strv::strv_split;
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field};
use sd_device::{udev_replace_chars, udev_replace_whitespace};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option, option_short};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

mod scsi_serial;
#[path = "../sg_io_hdr.rs"]
mod sg_io_hdr;
#[path = "../sg_io_v4.rs"]
mod sg_io_v4;
#[path = "../udev_parse_config.rs"]
mod udev_parse_config;

use scsi_serial::{PageCode, ScsiIdDevice};
use udev_parse_config::udev_parse_config;

/// How long a line in the configuration file may be.
const MAX_BUFFER_LEN: usize = 256;

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["scsi_id"],
    abstract_: "Identify SCSI devices.",
    argspec: &["[DEVICE]"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    // Accepted, but not documented.
    option_short("V", "", ""),
    option("d", "device", "PATH", "Device node for SG_IO commands"),
    option("f", "config", "PATH", "Location of config file"),
    option("p", "page", "0x80|0x83|pre-spc3-83", "SCSI page"),
    option("s", "sg-version", "3|4", "Use SGv3 or SGv4"),
    option("b", "denylisted", "", "Treat device as denylisted"),
    option("b", "blacklisted", "", ""),
    option("g", "allowlisted", "", "Treat device as allowlisted"),
    option("g", "whitelisted", "", ""),
    option(
        "u",
        "replace-whitespace",
        "",
        "Replace all whitespace by underscores",
    ),
    option("v", "verbose", "", "Verbose logging"),
    option("x", "export", "", "Print values as environment keys"),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// From the configuration file and the command line.
#[derive(Debug)]
struct Settings {
    config_file: String,
    device: Option<String>,
    /// Whether a device that the configuration file does not mention is allowed.
    all_good: bool,
    page_code: PageCode,
    sg_version: i32,
    reformat_serial: bool,
    export: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            config_file: "/etc/scsi_id.config".to_string(),
            device: None,
            all_good: false,
            page_code: PageCode::Unspecified,
            sg_version: 4,
            reformat_serial: false,
            export: false,
        }
    }
}

fn type_to_string(type_: u8) -> &'static str {
    match type_ {
        0 | 0xe => "disk",
        1 => "tape",
        4 | 7 | 0xf => "optical",
        5 => "cd",
        // Brief and consistent with the "lsscsi" command. "sg3_utils" says "host managed zoned block".
        0x14 => "zbc",
        _ => "generic",
    }
}

/// The options of a device with this vendor and model, or without them of a line that has only "OPTIONS=". They look
/// like a command line. None if there are none.
fn get_file_options(
    config_file: &str,
    device: Option<(&str, &str)>,
) -> Result<Option<Vec<OsString>>> {
    let mut f = match File::open(config_file).map_err(|e| errno_of(&e)) {
        Ok(f) => BufReader::new(f),
        Err(Errno::ENOENT) => return Ok(None),
        Err(e) => return Err(log_error_errno!(e, "Cannot open {config_file}")),
    };

    let mut lineno = 0;
    loop {
        let line = read_line(&mut f, MAX_BUFFER_LEN).map_err(|e| {
            log_error_errno!(e, "read_line() on line {lineno} of {config_file} failed")
        })?;
        let Some(line) = line else { return Ok(None) };
        lineno += 1;

        let words = line.trim_ascii_start();
        if words.is_empty() || words.starts_with('#') {
            continue;
        }
        let (vendor, model, options) = parse_config_line(words).ok_or_else(|| {
            log_error_synthetic!(
                Errno::EINVAL,
                "Error parsing config file line {lineno} '{line}'"
            )
        })?;

        // A match may be partial, i.e. FOO matches FOOBAR.
        let matches = match (device, vendor) {
            (None, vendor) => vendor.is_none(),
            (Some(_), None) => false,
            (Some((v, m)), Some(vendor)) => {
                v.starts_with(&vendor) && model.is_none_or(|model| m.starts_with(&model))
            }
        };
        if matches {
            // The first argument is the name of a program.
            let options = strv_split(&options, Some(" \t")).into_iter();
            return Ok(Some(
                std::iter::once(String::new())
                    .chain(options)
                    .map(Into::into)
                    .collect(),
            ));
        }
    }
}

/// Vendor, model and options: `[vendor=foo[,model=bar],]options=stuff`
fn parse_config_line(line: &str) -> Option<(Option<String>, Option<String>, String)> {
    let mut rest = Some(line);
    let mut next = || match extract_many_words(&mut rest, Some("=\",\n"), ExtractFlags::empty()) {
        Ok([Some(key), Some(value)]) => Some((key, value)),
        _ => None,
    };

    let (mut vendor, mut model) = (None, None);
    let (mut key, mut value) = next()?;
    if key.eq_ignore_ascii_case("VENDOR") {
        vendor = Some(value);
        (key, value) = next()?;
        if key.eq_ignore_ascii_case("MODEL") {
            model = Some(value);
            (key, value) = next()?;
        }
    }
    key.eq_ignore_ascii_case("OPTIONS")
        .then_some((vendor, model, value))
}

fn parse_page_code(value: &str) -> Result<PageCode> {
    match value {
        "0x80" => Ok(PageCode::Page80),
        "0x83" => Ok(PageCode::Page83),
        "pre-spc3-83" => Ok(PageCode::Page83PreSpc3),
        _ => Err(log_error_synthetic!(
            Errno::EINVAL,
            "Unknown page code '{value}'"
        )),
    }
}

/// Returns whether to go on.
#[expect(
    clippy::unreachable,
    reason = "the parser knows no options but those that are declared"
)]
fn set_options(argv: Vec<OsString>, settings: &mut Settings) -> Result<bool> {
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| false),
            "version" | "V" => {
                sd_shared::build::version();
                return Ok(false);
            }
            "device" => settings.device = Some(opts.arg().to_string()),
            "config" => settings.config_file = opts.arg().to_string(),
            "page" => settings.page_code = parse_page_code(opts.arg())?,
            "sg-version" => {
                settings.sg_version = safe_atoi(opts.arg()).inspect_err(|e| {
                    log_error_errno_field!(e, "Invalid SG version '{}'", opts.arg());
                })?;
                if ![3, 4].contains(&settings.sg_version) {
                    return Err(log_error_synthetic!(
                        Errno::ERANGE,
                        "Unknown SG version '{}'",
                        opts.arg()
                    ));
                }
            }
            "denylisted" | "blacklisted" => settings.all_good = false,
            "allowlisted" | "whitelisted" => settings.all_good = true,
            "replace-whitespace" => settings.reformat_serial = true,
            "verbose" => {
                log_set_target(LogTarget::Console);
                log_set_max_level(LOG_DEBUG);
                let _ = log_open();
            }
            "export" => settings.export = true,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| false),
            _ => unreachable!(),
        }
    }
    if settings.device.is_none() {
        settings.device = opts.args().into_iter().next();
    }
    Ok(true)
}

/// Whether the device is allowed, and the page to look at. The file has a subset of the options.
fn per_dev_options(settings: &Settings, vendor: &str, model: &str) -> Result<(bool, PageCode)> {
    let mut good = settings.all_good;
    let mut page_code = settings.page_code;
    if let Some(argv) = get_file_options(&settings.config_file, Some((vendor, model)))? {
        let mut opts = CLI.option_parser(argv);
        while let Some(c) = opts.option_parse()? {
            match c {
                "denylisted" | "blacklisted" => good = false,
                "allowlisted" | "whitelisted" => good = true,
                "page" => page_code = parse_page_code(opts.arg())?,
                _ => {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Option {} not supported in the config file.",
                        opts.opt().synopsis("/", false)
                    ));
                }
            }
        }
    }
    Ok((good, page_code))
}

/// As the value of a property, without spaces and special characters.
fn reformat(s: &[u8]) -> String {
    let mut s = udev_replace_whitespace(s, s.len());
    udev_replace_chars(&mut s, "");
    String::from_utf8_lossy(&s).into_owned()
}

fn valid_string(s: &[u8]) -> Option<&str> {
    std::str::from_utf8(s)
        .ok()
        .filter(|s| !s.is_empty() && !string_has_cc(s, ""))
}

fn properties(dev: &ScsiIdDevice) -> String {
    let (vendor, model, serial) = (
        dev.vendor.as_bytes(),
        dev.model.as_bytes(),
        dev.serial.as_bytes(),
    );
    let mut out = vec![
        "ID_SCSI=1".to_string(),
        format!("ID_VENDOR={}", reformat(vendor)),
        format!("ID_VENDOR_ENC={}", encode_devnode_name(vendor)),
        format!("ID_MODEL={}", reformat(model)),
        format!("ID_MODEL_ENC={}", encode_devnode_name(model)),
        format!("ID_REVISION={}", reformat(dev.revision.as_bytes())),
        format!("ID_TYPE={}", type_to_string(dev.type_)),
    ];
    if !serial.is_empty() {
        out.push(format!("ID_SERIAL={}", reformat(serial)));
        out.push(format!(
            "ID_SERIAL_SHORT={}",
            reformat(dev.serial_short.as_bytes())
        ));
    }
    if let Some(wwn) = valid_string(dev.wwn.as_bytes()) {
        let extension = valid_string(dev.wwn_vendor_extension.as_bytes());
        out.push(format!("ID_WWN=0x{wwn}"));
        if let Some(extension) = extension {
            out.push(format!("ID_WWN_VENDOR_EXTENSION=0x{extension}"));
        }
        out.push(format!(
            "ID_WWN_WITH_EXTENSION=0x{wwn}{}",
            extension.unwrap_or_default()
        ));
    }
    if !dev.tgpt_group.is_empty() {
        out.push(format!("ID_TARGET_PORT={}", dev.tgpt_group));
    }
    if let Some(serial) = valid_string(dev.unit_serial_number.as_bytes()) {
        out.push(format!("ID_SCSI_SERIAL={serial}"));
    }
    out.join("\n")
}

/// Tries to get an id, and prints it.
fn scsi_id(settings: &Settings, device: &str) -> Result {
    let mut dev = ScsiIdDevice {
        use_sg: settings.sg_version,
        ..Default::default()
    };
    dev.scsi_std_inquiry(device)?;

    let (vendor, model) = (
        reformat(dev.vendor.as_bytes()),
        reformat(dev.model.as_bytes()),
    );
    let (good, page_code) = per_dev_options(settings, &vendor, &model)?;
    if !good {
        return Err(Errno::EIO);
    }

    // There is none for optical drives.
    dev.scsi_get_serial(device, page_code);

    if settings.export {
        println!("{}", properties(&dev));
        return Ok(());
    }
    match dev.serial.as_bytes() {
        [] => Err(Errno::ENODATA),
        serial if settings.reformat_serial => {
            println!("{}", reformat(serial));
            Ok(())
        }
        serial => {
            // Not necessarily UTF-8, and errors do not matter, as for println!().
            let _ = sd_basic::stdio::stdout().write_all(&[serial, b"\n"].concat());
            Ok(())
        }
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    let _ = udev_parse_config();
    log_setup();

    // The command line overrides what the file has for all devices.
    let mut settings = Settings::default();
    if let Some(argv) = get_file_options(&settings.config_file, None)?
        && !set_options(argv, &mut settings)?
    {
        return Ok(0);
    }
    if !set_options(argv, &mut settings)? {
        return Ok(0);
    }

    let Some(device) = &settings.device else {
        return Err(log_error_synthetic!(Errno::EINVAL, "No device specified."));
    };
    scsi_id(&settings, device)?;
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_line() {
        let parse = |line| {
            parse_config_line(line).map(|(v, m, o)| {
                [
                    v.unwrap_or("-".to_string()),
                    m.unwrap_or("-".to_string()),
                    o,
                ]
            })
        };
        let words = |w: [&str; 3]| Some(w.map(String::from));
        assert_eq!(parse("options=-g"), words(["-", "-", "-g"]));
        assert_eq!(
            parse("vendor=FOO,options=-b -p 0x80"),
            words(["FOO", "-", "-b -p 0x80"])
        );
        assert_eq!(
            parse("VENDOR=\"FOO\", Model=\"b a r\",OPTIONS=\"-g\""),
            None
        );
        assert_eq!(
            parse("VENDOR=\"FOO\",Model=\"b a r\",OPTIONS=\"-g\""),
            words(["FOO", "b a r", "-g"])
        );
        assert_eq!(parse("model=x,options=-g"), None);
        assert_eq!(parse("vendor=FOO"), None);
        assert_eq!(parse("vendor=FOO,model=x"), None);
        assert_eq!(parse("options"), None);
    }

    #[test]
    fn config_file() {
        let dir = sd_basic::tmpfile_util::mkdtemp_malloc(None).unwrap();
        let _cleanup = sd_basic::rm_rf::RemoveOnDrop(Some(dir.clone()));
        let path = format!("{dir}/scsi_id.config");
        let get = |device| {
            get_file_options(&path, device).map(|o| {
                o.map(|o| {
                    o.iter()
                        .map(|w| w.to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                })
            })
        };
        assert_eq!(get(None), Ok(None));

        std::fs::write(
            &path,
            "# comment\n \nvendor=FOO,model=BAR,options=-b\nvendor=FOO,options=-p 0x80  -g\noptions=-g\n",
        )
        .unwrap();
        let words = |w: &[&str]| Ok(Some(w.iter().map(|w| w.to_string()).collect::<Vec<_>>()));
        assert_eq!(get(None), words(&["", "-g"]));
        assert_eq!(get(Some(("FOOBAR", "BARE"))), words(&["", "-b"]));
        assert_eq!(get(Some(("FOO", "B"))), words(&["", "-p", "0x80", "-g"]));
        assert_eq!(get(Some(("OTHER", "BAR"))), Ok(None));

        std::fs::write(&path, format!("options=-g{}\n", " ".repeat(MAX_BUFFER_LEN))).unwrap();
        assert_eq!(get(None), Err(Errno::ENOBUFS));
    }
}
