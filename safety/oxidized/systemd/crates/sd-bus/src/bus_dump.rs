//! Messages and credentials as text, and as packets for network analyzers (bus-dump.c).

use crate::bus_creds::*;
use crate::bus_message::{Basic, HEADER_SIZE, Message, MessageType};
use crate::bus_type::*;
use sd_basic::ansi_color::{ansi_highlight, ansi_highlight_green, ansi_highlight_red, ansi_normal};
use sd_basic::capability_util::{cap_last_cap, capability_to_name};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::string_util::strna;
use sd_basic::time::{TimestampStyle, format_timestamp_style, now};
use sd_basic::{Errno, Result};
use std::fmt::Write;
use std::os::fd::AsRawFd;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct DumpFlags: u32 {
        const WITH_HEADER = 1 << 0;
        /// Only what the current container holds.
        const SUBTREE_ONLY = 1 << 1;
    }
}

fn indent(mut level: usize, flags: DumpFlags) -> String {
    if flags.contains(DumpFlags::SUBTREE_ONLY) {
        level = level.saturating_sub(1);
    }
    let n = level * 8
        + if flags.contains(DumpFlags::WITH_HEADER) {
            2
        } else {
            0
        };
    " ".repeat(n)
}

/// `%g`, which goes by the locale of the program, if it has set one.
pub fn format_g(d: f64) -> String {
    if !d.is_finite() {
        return if d.is_nan() {
            if d.is_sign_negative() { "-nan" } else { "nan" }
        } else if d > 0.0 {
            "inf"
        } else {
            "-inf"
        }
        .into();
    }

    // SAFETY: it has no arguments.
    let conv = unsafe { libc::localeconv() };
    // SAFETY: the result is a valid struct, which only setlocale() and its own kind change.
    let point = unsafe { (*conv).decimal_point };
    // SAFETY: a terminated string, valid for as long as the struct is.
    let point = unsafe { std::ffi::CStr::from_ptr(point) };
    let point = point.to_str().unwrap_or(".");

    let trim = |s: &str| match s.contains('.') {
        true => s.trim_end_matches('0').trim_end_matches('.').to_owned(),
        false => s.to_owned(),
    };
    let e = format!("{d:.5e}");
    let (mantissa, exponent) = e.split_once('e').unwrap_or((&e, "0"));
    let x: i32 = exponent.parse().unwrap_or(0);
    let s = if (-4..6).contains(&x) {
        trim(&format!("{d:.*}", (5 - x) as usize))
    } else {
        let sign = if x < 0 { '-' } else { '+' };
        format!("{}e{sign}{:02}", trim(mantissa), x.abs())
    };
    s.replace('.', point)
}

impl Message {
    /// `sd_bus_message_dump()`: a readable description of the content.
    pub fn dump(&self, flags: DumpFlags) -> Result<String> {
        let mut out = String::new();
        if flags.contains(DumpFlags::WITH_HEADER) {
            self.dump_header(&mut out);
        }

        let complete = !flags.contains(DumpFlags::SUBTREE_ONLY);
        self.rewind(complete)?;
        if complete {
            let _ = writeln!(
                out,
                "{}MESSAGE \"{}\" {{",
                indent(0, flags),
                self.signature(true)
            );
        }
        self.dump_container(&mut out, 1, flags)?;
        if complete {
            let _ = write!(out, "{}}};\n\n", indent(0, flags));
        }
        Ok(out)
    }

    fn dump_header(&self, out: &mut String) {
        let (h, n) = (ansi_highlight(), ansi_normal());
        let ts = self
            .realtime_usec()
            .unwrap_or_else(|| now(libc::CLOCK_REALTIME));

        let bullet = match self.type_() {
            MessageType::MethodError => ansi_highlight_red(),
            MessageType::MethodReturn => ansi_highlight_green(),
            MessageType::Signal => "",
            _ => h,
        };
        let _ = write!(
            out,
            "{bullet}{}{n} Type={h}{}{n}  Endian={}  Flags={}  Version={}",
            glyph(Glyph::TriangularBullet),
            self.type_().as_str().unwrap_or("(unknown)"),
            self.endian() as char,
            self.flags(),
            self.version()
        );
        // The number of all messages that were made up here.
        if self.cookie() == u64::from(u32::MAX) {
            out.push_str(" Cookie=-1");
        } else {
            let _ = write!(out, " Cookie={}", self.cookie());
        }
        if self.reply_cookie() != 0 {
            let _ = write!(out, "  ReplyCookie={}", self.reply_cookie());
        }
        let _ = writeln!(
            out,
            "  Timestamp=\"{}\"",
            strna(format_timestamp_style(ts, TimestampStyle::UsUtc).as_deref())
        );

        let fields = [
            ("Sender", self.sender()),
            ("Destination", self.destination()),
            ("Path", self.path()),
            ("Interface", self.interface()),
            ("Member", self.member()),
        ];
        for (name, value) in fields {
            if let Some(value) = value {
                let _ = write!(out, "  {name}={h}{value}{n}");
            }
        }
        if fields.iter().any(|(_, v)| v.is_some()) {
            out.push('\n');
        }

        if let Some(e) = self.error() {
            let r = ansi_highlight_red();
            let message = strna(Some(e.message.as_str()).filter(|m| !m.is_empty()));
            let _ = writeln!(
                out,
                "  ErrorName={r}{}{n}  ErrorMessage={r}\"{message}\"{n}",
                e.name
            );
        }

        let stamps = [
            ("Monotonic", self.monotonic_usec()),
            ("Realtime", self.realtime_usec()),
            ("SequenceNumber", self.seqnum()),
        ];
        for (name, value) in stamps {
            if let Some(value) = value {
                let _ = write!(out, "  {name}={value}");
            }
        }
        if stamps.iter().any(|(_, v)| v.is_some()) {
            out.push('\n');
        }

        if let Some(c) = self.creds() {
            out.push_str(&bus_creds_dump(&c, true));
        }
    }

    fn dump_container(&self, out: &mut String, level: usize, flags: DumpFlags) -> Result {
        let prefix = indent(level, flags);
        let (h, n) = (ansi_highlight(), ansi_normal());
        while let Some((type_, contents)) = self.peek_type()? {
            if let Some(contents) = contents {
                let name = match type_ {
                    SD_BUS_TYPE_ARRAY => "ARRAY",
                    SD_BUS_TYPE_VARIANT => "VARIANT",
                    SD_BUS_TYPE_STRUCT => "STRUCT",
                    _ => "DICT_ENTRY",
                };
                self.enter_container(type_, Some(&contents))?;
                let _ = writeln!(out, "{prefix}{name} \"{contents}\" {{");
                self.dump_container(out, level + 1, flags)?;
                self.exit_container()?;
                let _ = writeln!(out, "{prefix}}};");
                continue;
            }

            let _ = match self.read_basic(type_)?.ok_or(Errno::ENXIO)? {
                Basic::Byte(x) => writeln!(out, "{prefix}BYTE {h}{x}{n};"),
                Basic::Boolean(x) => writeln!(out, "{prefix}BOOLEAN {h}{x}{n};"),
                Basic::Int16(x) => writeln!(out, "{prefix}INT16 {h}{x}{n};"),
                Basic::Uint16(x) => writeln!(out, "{prefix}UINT16 {h}{x}{n};"),
                Basic::Int32(x) => writeln!(out, "{prefix}INT32 {h}{x}{n};"),
                Basic::Uint32(x) => writeln!(out, "{prefix}UINT32 {h}{x}{n};"),
                Basic::Int64(x) => writeln!(out, "{prefix}INT64 {h}{x}{n};"),
                Basic::Uint64(x) => writeln!(out, "{prefix}UINT64 {h}{x}{n};"),
                Basic::Double(x) => writeln!(out, "{prefix}DOUBLE {h}{}{n};", format_g(x)),
                Basic::String(s) => writeln!(out, "{prefix}STRING \"{h}{s}{n}\";"),
                Basic::ObjectPath(s) => writeln!(out, "{prefix}OBJECT_PATH \"{h}{s}{n}\";"),
                Basic::Signature(s) => writeln!(out, "{prefix}SIGNATURE \"{h}{s}{n}\";"),
                Basic::UnixFd(fd) => {
                    writeln!(out, "{prefix}UNIX_FD {h}{}{n};", fd.as_raw_fd())
                }
            };
        }
        Ok(())
    }

    /// `bus_message_pcap_frame()`: the message as a packet of a pcapng file, cut off after `snaplen`
    /// bytes.
    pub fn pcap_frame(&self, snaplen: usize) -> Vec<u8> {
        let ts = self
            .realtime_usec()
            .unwrap_or_else(|| now(libc::CLOCK_REALTIME));
        let caplen = self.size().min(snaplen);
        let length = 28 + caplen.next_multiple_of(4) + 4;

        let mut b = Vec::with_capacity(length);
        put_u32(&mut b, PCAPNG_ENHANCED_PACKET_BLOCK);
        put_u32(&mut b, length as u32);
        put_u32(&mut b, 0);
        put_u32(&mut b, (ts >> 32) as u32);
        put_u32(&mut b, ts as u32);
        put_u32(&mut b, caplen as u32);
        put_u32(&mut b, self.size() as u32);
        b.extend_from_slice(&self.blob()[..caplen]);
        b.resize(length - 4, 0);
        put_u32(&mut b, length as u32);
        b
    }
}

const PCAPNG_SECTION_BLOCK: u32 = 0x0A0D_0D0A;
const PCAPNG_INTERFACE_BLOCK: u32 = 1;
const PCAPNG_ENHANCED_PACKET_BLOCK: u32 = 6;
const PCAPNG_BYTE_ORDER_MAGIC: u32 = 0x1A2B_3C4D;
const PCAPNG_SHB_OS: u16 = 3;
const PCAPNG_SHB_USERAPPL: u16 = 4;
const PCAPNG_LINK_TYPE_DBUS: u16 = 231;

fn put_u32(b: &mut Vec<u8>, x: u32) {
    b.extend_from_slice(&x.to_ne_bytes());
}

fn put_u16(b: &mut Vec<u8>, x: u16) {
    b.extend_from_slice(&x.to_ne_bytes());
}

/// Fills in the length of a block, which is in front and at the end.
fn finish_block(mut b: Vec<u8>) -> Vec<u8> {
    let length = b.len() as u32 + 4;
    b[4..8].copy_from_slice(&length.to_ne_bytes());
    put_u32(&mut b, length);
    b
}

/// `bus_pcap_header()`: what a pcapng file starts with.
pub fn bus_pcap_header(snaplen: usize, os: Option<&str>, info: Option<&str>) -> Vec<u8> {
    let mut section = Vec::new();
    put_u32(&mut section, PCAPNG_SECTION_BLOCK);
    put_u32(&mut section, 0);
    put_u32(&mut section, PCAPNG_BYTE_ORDER_MAGIC);
    put_u16(&mut section, 1);
    put_u16(&mut section, 0);
    section.extend_from_slice(&u64::MAX.to_ne_bytes());
    for (code, text) in [(PCAPNG_SHB_OS, os), (PCAPNG_SHB_USERAPPL, info)] {
        if let Some(text) = text {
            put_u16(&mut section, code);
            put_u16(&mut section, text.len() as u16);
            section.extend_from_slice(text.as_bytes());
            section.resize(section.len().next_multiple_of(4), 0);
        }
    }
    put_u32(&mut section, 0);

    let mut interface = Vec::new();
    put_u32(&mut interface, PCAPNG_INTERFACE_BLOCK);
    put_u32(&mut interface, 0);
    put_u16(&mut interface, PCAPNG_LINK_TYPE_DBUS);
    put_u16(&mut interface, 0);
    put_u32(&mut interface, snaplen as u32);

    [finish_block(section), finish_block(interface)].concat()
}

fn dump_capabilities(
    out: &mut String,
    c: &Creds,
    name: &str,
    terse: bool,
    has: fn(&Creds, u32) -> Result<bool>,
) {
    if has(c, 0).is_err() {
        return;
    }

    let _ = write!(
        out,
        "{}{name}={}",
        if terse { "  " } else { "" },
        if terse { "" } else { ansi_highlight() }
    );
    let set = (0..=cap_last_cap()).filter(|i| has(c, *i) == Ok(true));
    for (n, i) in set.enumerate() {
        if n > 0 {
            out.push(' ');
        }
        if n % 4 == 3 {
            out.push_str(if terse { "\n          " } else { "\n        " });
        }
        out.push_str(strna(capability_to_name(i).as_deref()));
    }
    out.push('\n');
    if !terse {
        out.push_str(ansi_normal());
    }
}

/// Everything that is known, `terse` with several values on a line.
pub fn bus_creds_dump(c: &Creds, terse: bool) -> String {
    let (prefix, color, suffix) = if terse {
        ("  ", "", String::new())
    } else {
        ("", ansi_highlight(), format!("{}\n", ansi_normal()))
    };

    /// Appends the fields that are there, returns whether there was any.
    struct Out<'a> {
        s: String,
        prefix: &'a str,
        color: &'a str,
        suffix: &'a str,
        any: bool,
    }
    impl Out<'_> {
        fn field(&mut self, name: &str, value: impl std::fmt::Display) {
            let _ = write!(
                self.s,
                "{}{name}={}{value}{}",
                self.prefix, self.color, self.suffix
            );
            self.any = true;
        }

        /// ENODATA means that it is not known, any other error that there is none.
        fn optional(&mut self, name: &str, value: Result<impl std::fmt::Display>) {
            match value {
                Ok(v) => self.field(name, v),
                Err(Errno::ENODATA) => (),
                Err(_) => self.field(name, "n/a"),
            }
        }

        fn end_line(&mut self, terse: bool) {
            if terse && self.any {
                self.s.push('\n');
            }
            self.any = false;
        }
    }
    let mut o = Out {
        s: String::new(),
        prefix,
        color,
        suffix: &suffix,
        any: false,
    };
    let join = |l: &[String]| l.join(" ");

    o.optional("PID", c.pid());
    if c.mask & SD_BUS_CREDS_PIDFD != 0 {
        let any = o.any;
        o.field("PIDFD", "yes");
        // Upstream does not count this one.
        o.any = any;
    }
    o.optional("TID", c.tid());
    o.optional("PPID", c.ppid());
    o.optional("TTY", c.tty());
    o.end_line(terse);

    o.optional("UID", c.uid());
    o.optional("EUID", c.euid());
    o.optional("SUID", c.suid());
    o.optional("FSUID", c.fsuid());
    if let Ok(uid) = c.owner_uid() {
        o.field("OwnerUID", uid);
    }
    o.optional("GID", c.gid());
    o.optional("EGID", c.egid());
    o.optional("SGID", c.sgid());
    o.optional("FSGID", c.fsgid());
    if let Ok(l) = c.supplementary_gids() {
        let l: Vec<String> = l.iter().map(u32::to_string).collect();
        o.field("SupplementaryGIDs", join(&l));
    }
    o.end_line(terse);

    o.optional("Comm", c.comm());
    o.optional("TIDComm", c.tid_comm());
    o.optional("Exe", c.exe());
    o.end_line(terse);

    let any = o.any;
    o.optional("CommandLine", c.cmdline().map(join));
    o.any = any;
    o.optional("Label", c.selinux_context());
    if c.mask & SD_BUS_CREDS_DESCRIPTION != 0 {
        o.field("Description", c.description.as_deref().unwrap_or(""));
    }
    o.end_line(terse);

    o.optional("CGroup", c.cgroup());
    o.optional("Unit", c.unit());
    o.optional("Slice", c.slice());
    o.optional("UserUnit", c.user_unit());
    o.optional("UserSlice", c.user_slice());
    o.optional("Session", c.session());
    o.end_line(terse);

    o.optional("AuditLoginUID", c.audit_login_uid());
    o.optional("AuditSessionID", c.audit_session_id());
    o.end_line(terse);

    o.optional("UniqueName", c.unique_name());
    if let Ok(l) = c.well_known_names() {
        o.field("WellKnownNames", join(l));
    }
    o.end_line(terse);

    let mut s = o.s;
    for (name, has) in [
        (
            "EffectiveCapabilities",
            Creds::has_effective_cap as fn(&Creds, u32) -> Result<bool>,
        ),
        ("PermittedCapabilities", Creds::has_permitted_cap),
        ("InheritableCapabilities", Creds::has_inheritable_cap),
        ("BoundingCapabilities", Creds::has_bounding_cap),
    ] {
        dump_capabilities(&mut s, c, name, terse, has);
    }
    s
}

const _: () = assert!(
    HEADER_SIZE == 16,
    "the header is dumped field by field, look at that if it changes"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_as_c() {
        let blob = include_bytes!("../testdata/marshal.bin").to_vec();
        let m = Message::from_buffer(blob, vec![], false, None).unwrap();
        assert_eq!(
            m.dump(DumpFlags::empty()).unwrap(),
            include_str!("../testdata/marshal.dump")
        );

        let expected = include_str!("../testdata/marshal-header.dump");
        let expected = expected.split_once("Timestamp=").unwrap();
        let ours = m.dump(DumpFlags::WITH_HEADER).unwrap();
        let ours = ours.split_once("Timestamp=").unwrap();
        assert_eq!(
            ours.0.trim_start_matches(['‣', '>']),
            expected.0.trim_start_matches('‣')
        );
        assert_eq!(
            ours.1.split_once('\n').unwrap().1,
            expected.1.split_once('\n').unwrap().1
        );
    }

    #[test]
    fn like_printf() {
        for (d, s) in [
            (47.0, "47"),
            (0.0, "0"),
            (-0.0, "-0"),
            (0.1, "0.1"),
            (1.0 / 3.0, "0.333333"),
            (123456.0, "123456"),
            (1234567.0, "1.23457e+06"),
            (999999.5, "1e+06"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (1e100, "1e+100"),
            (f64::INFINITY, "inf"),
        ] {
            assert_eq!(format_g(d), s);
        }
    }

    #[test]
    fn pcap() {
        let blob = include_bytes!("../testdata/marshal.bin").to_vec();
        let m = Message::from_buffer(blob.clone(), vec![], false, None).unwrap();
        let f = m.pcap_frame(4096);
        assert_eq!(f.len(), 28 + 536 + 4);
        assert_eq!(f[28..28 + 534], blob);
        assert_eq!(f[4..8], f[f.len() - 4..]);
        assert_eq!(m.pcap_frame(100).len(), 28 + 100 + 4);

        let h = bus_pcap_header(4096, Some("Linux"), None);
        assert_eq!(h.len(), 24 + 4 + 8 + 4 + 4 + 20);
    }
}
