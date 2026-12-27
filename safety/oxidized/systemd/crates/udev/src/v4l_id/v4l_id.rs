//! v4l_id: `src/udev/v4l_id/v4l_id.c`

#[macro_use(print)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::{CStr, OsString};
use std::fmt::Write;
use std::os::fd::AsRawFd;
use std::process::ExitCode;

use nix::fcntl::OFlag;
use sd_basic::string_util::string_has_cc;
use sd_basic::{Errno, Result};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::main_function;
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

#[path = "../device_node.rs"]
mod device_node;

use device_node::open_device_node;

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["v4l_id"],
    abstract_: "Identify Video4Linux devices.",
    argspec: &["DEVICE"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[HELP, VERSION, INTROSPECT_CLI];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

const V4L2_CAP_VIDEO_CAPTURE: u32 = 0x00000001;
const V4L2_CAP_VIDEO_OUTPUT: u32 = 0x00000002;
const V4L2_CAP_VIDEO_OVERLAY: u32 = 0x00000004;
const V4L2_CAP_VIDEO_CAPTURE_MPLANE: u32 = 0x00001000;
const V4L2_CAP_VIDEO_OUTPUT_MPLANE: u32 = 0x00002000;
const V4L2_CAP_TUNER: u32 = 0x00010000;
const V4L2_CAP_AUDIO: u32 = 0x00020000;
const V4L2_CAP_RADIO: u32 = 0x00040000;
/// What the opened node can do is in a field of its own.
const V4L2_CAP_DEVICE_CAPS: u32 = 0x80000000;

/// `struct v4l2_capability`
#[repr(C)]
#[derive(Default)]
struct V4l2Capability {
    driver: [u8; 16],
    card: [u8; 32],
    bus_info: [u8; 32],
    version: u32,
    capabilities: u32,
    device_caps: u32,
    reserved: [u32; 3],
}

nix::ioctl_read!(vidioc_querycap, b'V', 0, V4l2Capability);

fn properties(v2cap: &V4l2Capability) -> String {
    let mut out = String::from("ID_V4L_VERSION=2\n");
    if let Ok(card) = CStr::from_bytes_until_nul(&v2cap.card)
        .unwrap_or_default()
        .to_str()
        && !string_has_cc(card, "")
    {
        let _ = writeln!(out, "ID_V4L_PRODUCT={card}");
    }

    let capabilities = match v2cap.capabilities {
        c if c & V4L2_CAP_DEVICE_CAPS != 0 => v2cap.device_caps,
        c => c,
    };
    out.push_str("ID_V4L_CAPABILITIES=:");
    for (mask, name) in [
        (
            V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_VIDEO_CAPTURE_MPLANE,
            "capture:",
        ),
        (
            V4L2_CAP_VIDEO_OUTPUT | V4L2_CAP_VIDEO_OUTPUT_MPLANE,
            "video_output:",
        ),
        (V4L2_CAP_VIDEO_OVERLAY, "video_overlay:"),
        (V4L2_CAP_AUDIO, "audio:"),
        (V4L2_CAP_TUNER, "tuner:"),
        (V4L2_CAP_RADIO, "radio:"),
    ] {
        if capabilities & mask != 0 {
            out.push_str(name);
        }
    }
    out.push('\n');
    out
}

#[expect(
    clippy::unreachable,
    reason = "the parser knows no options but those that are declared"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    let mut opts = CLI.option_parser(argv);
    if let Some(c) = opts.option_parse()? {
        return match c {
            "help" => CLI.command_print_help(None),
            "version" => {
                sd_shared::build::version();
                Ok(0)
            }
            "introspect-cli" => CLI.introspect_cli(FormatFlags::OFF),
            _ => unreachable!(),
        };
    }
    let args = opts.args();
    let [device] = &args[..] else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Need exactly one DEVICE argument."
        ));
    };

    let Some(fd) = open_device_node(device, OFlag::empty())? else {
        return Ok(0);
    };
    let mut v2cap = V4l2Capability::default();
    // SAFETY: the kernel fills in the structure.
    if unsafe { vidioc_querycap(fd.as_raw_fd(), &raw mut v2cap) }.is_ok() {
        print!("{}", properties(&v2cap));
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v2cap(card: &[u8], capabilities: u32, device_caps: u32) -> String {
        let mut v2cap = V4l2Capability {
            capabilities,
            device_caps,
            ..Default::default()
        };
        v2cap.card[..card.len()].copy_from_slice(card);
        properties(&v2cap)
    }

    #[test]
    fn layout() {
        assert_eq!(size_of::<V4l2Capability>(), 104);
        assert_eq!(
            nix::request_code_read!(b'V', 0, size_of::<V4l2Capability>()),
            0x80685600
        );
    }

    #[test]
    fn capabilities() {
        assert_eq!(
            v2cap(b"Integrated Camera: Integrated C", 0x84a00001, 0x04200001),
            "ID_V4L_VERSION=2\nID_V4L_PRODUCT=Integrated Camera: Integrated C\nID_V4L_CAPABILITIES=:capture:\n"
        );
        assert_eq!(
            v2cap(b"\xff", 0x84a00001, 0),
            "ID_V4L_VERSION=2\nID_V4L_CAPABILITIES=:\n"
        );
        assert_eq!(
            v2cap(b"a\nb", 0x00073007, 0),
            "ID_V4L_VERSION=2\nID_V4L_CAPABILITIES=:capture:video_output:video_overlay:audio:tuner:radio:\n"
        );
    }
}
