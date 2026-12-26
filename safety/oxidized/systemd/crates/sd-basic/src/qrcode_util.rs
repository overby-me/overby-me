//! `src/shared/qrcode-util.c`, with an encoder of our own instead of libqrencode.

use std::io::Write;

use crate::ansi_color::{ANSI_NORMAL, colors_enabled};
use crate::errno::{Errno, Result, errno_of};
use crate::locale_util::is_locale_utf8;
use crate::qrencode::{QrCode, qrcode_encode_bytes};

const ANSI_WHITE_ON_BLACK: &str = "\x1b[40;37;1m";
const UNICODE_FULL_BLOCK: &str = "█";
const UNICODE_LOWER_HALF_BLOCK: &str = "▄";
const UNICODE_UPPER_HALF_BLOCK: &str = "▀";

/// Where to put it on which terminal; `None` for the current position and the size of the terminal.
#[derive(Clone, Copy, Debug, Default)]
pub struct QrcodePosition {
    pub row: Option<u32>,
    pub column: Option<u32>,
    pub tty_width: Option<u32>,
    pub tty_height: Option<u32>,
}

fn cursor_position(row: u32, column: u32) -> String {
    format!("\x1b[{row};{column}H")
}

/// Each line shows two rows, since characters are twice as high as wide.
fn lines(qr: &QrCode) -> Vec<String> {
    let border = UNICODE_FULL_BLOCK.repeat(qr.width + 8);
    let mut lines = vec![border.clone(), border.clone()];
    for y in (0..qr.width).step_by(2) {
        let side = UNICODE_FULL_BLOCK.repeat(4);
        let line: String = (0..qr.width)
            .map(|x| {
                match (
                    qr.data[y * qr.width + x],
                    y + 1 < qr.width && qr.data[(y + 1) * qr.width + x],
                ) {
                    (true, true) => " ",
                    (true, false) => UNICODE_LOWER_HALF_BLOCK,
                    (false, true) => UNICODE_UPPER_HALF_BLOCK,
                    (false, false) => UNICODE_FULL_BLOCK,
                }
            })
            .collect();
        lines.push(format!("{side}{line}{side}"));
    }
    lines.extend([border.clone(), border]);
    lines
}

/// Shows the string as a QR code, `EOPNOTSUPP` if that is not possible with the locale or without colors, which callers
/// ignore.
pub fn print_qrcode_full(
    out: &mut dyn Write,
    header: Option<&str>,
    string: &str,
    position: QrcodePosition,
    check_tty: bool,
) -> Result {
    if !is_locale_utf8() {
        log_debug!("Not an UTF-8 system, cannot print qrcode");
        return Err(Errno::EOPNOTSUPP);
    }
    if check_tty && !colors_enabled() {
        log_debug!("Colors are disabled, cannot print qrcode");
        return Err(Errno::EOPNOTSUPP);
    }
    let qr = qrcode_encode_bytes(string.as_bytes()).ok_or(Errno::ENOMEM)?;

    let mut text = String::new();
    let mut at = position.row.zip(position.column);
    if let Some((row, column)) = &mut at {
        let size = qr.width as u32 + 8;
        let (tty_width, tty_height) = (
            position.tty_width.unwrap_or(u32::MAX),
            position.tty_height.unwrap_or(u32::MAX),
        );
        if column.saturating_add(size) > tty_width {
            *column = tty_width.saturating_sub(size);
        }
        if row.saturating_add(size) > tty_height {
            *row = tty_height.saturating_sub(size / 2 + 1);
        }
        if let Some(header) = header {
            text += &cursor_position(row.saturating_sub(2), tty_width.saturating_sub(size + 2));
            text += &format!("{header}:\n\n");
        }
    } else if let Some(header) = header {
        text += &format!("\n{header}:\n\n");
    }

    for (n, line) in (0u32..).zip(lines(&qr)) {
        if let Some((row, column)) = at {
            text += &cursor_position(row + n, column);
        }
        text += &format!("{ANSI_WHITE_ON_BLACK}{line}{ANSI_NORMAL}\n");
    }
    text.push('\n');
    out.write_all(text.as_bytes())
        .and_then(|()| out.flush())
        .map_err(|e| errno_of(&e))
}

pub fn print_qrcode(out: &mut dyn Write, header: Option<&str>, string: &str) -> Result {
    print_qrcode_full(out, header, string, QrcodePosition::default(), true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_rows_make_a_line() {
        let qr = QrCode {
            width: 3,
            data: vec![true, true, false, true, false, true, true, false, false],
        };
        let lines = lines(&qr);
        assert_eq!(lines.len(), 6);
        assert_eq!(lines[2], "████ ▄▀████");
        assert_eq!(lines[3], "████▄██████");
        assert_eq!(lines[0].chars().count(), 11);
    }
}
