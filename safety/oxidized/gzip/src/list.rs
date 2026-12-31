//! `gzip -l`: a line for each file under one heading, and the sum if there are several.

use std::cell::RefCell;
use std::io::{self, Write};

use crate::cli::Options;
use crate::names;

#[derive(Default)]
struct Sum {
    files: u32,
    compressed: u64,
    uncompressed: u64,
    header: u64,
}

thread_local! {
    static SUM: RefCell<Sum> = RefCell::default();
}

/// The size of what is not data, and the time, from the start of a file with one member.
fn header(start: &[u8]) -> Option<(u64, u32)> {
    let flags = *start.get(3)?;
    let time = u32::from_le_bytes(start.get(4..8)?.try_into().ok()?);
    let mut at = 10;
    if flags & 4 != 0 {
        at += 2 + usize::from(u16::from_le_bytes(start.get(at..at + 2)?.try_into().ok()?));
    }
    // A name and a comment, each up to a zero byte.
    for flag in [8, 16] {
        if flags & flag != 0 {
            at += start.get(at..)?.iter().position(|&byte| byte == 0)? + 1;
        }
    }
    if flags & 2 != 0 {
        at += 2;
    }
    // The checksum and the size at the end count as well.
    Some((at as u64 + 8, time))
}

fn ratio(compressed: u64, uncompressed: u64, header: u64) -> String {
    let saved = uncompressed as f64 - (compressed as f64 - header as f64);
    if uncompressed == 0 {
        return " -Inf%".to_string();
    }
    format!("{:5.1}%", 100.0 * saved / uncompressed as f64)
}

fn date(time: i64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&(time as libc::time_t), &mut tm) };
    format!(
        "{} {:2} {:02}:{:02}",
        MONTHS[tm.tm_mon as usize % 12],
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

pub struct Listed<'a> {
    pub name: &'a str,
    /// At least the header.
    pub start: &'a [u8],
    pub crc: u32,
    pub compressed: u64,
    pub uncompressed: u64,
    pub members: u64,
    /// For files that do not have the time in them.
    pub modified: i64,
}

pub fn show(file: &Listed, options: &Options) {
    let (header, time) = header(file.start).unwrap_or_default();
    let header = if file.members > 1 { 0 } else { header };
    let Listed {
        name,
        compressed,
        uncompressed,
        ..
    } = *file;
    SUM.with_borrow_mut(|sum| {
        if sum.files == 0 && !options.quiet {
            if options.verbose {
                print!("method  crc     date  time  ");
            }
            println!("         compressed        uncompressed  ratio uncompressed_name");
        }
        sum.files += 1;
        sum.compressed += compressed;
        sum.uncompressed += uncompressed;
        sum.header = header;
    });
    if options.verbose {
        let time = if time == 0 {
            file.modified
        } else {
            i64::from(time)
        };
        print!("defla {:08x} {} ", file.crc, date(time));
    }
    let ratio = ratio(compressed, uncompressed, header);
    let line = format!("{compressed:19} {uncompressed:19} {ratio} {name}\n");
    let _ = io::stdout().write_all(&names::encode(&line));
}

pub fn show_sum(options: &Options) {
    SUM.with_borrow(|sum| {
        if sum.files < 2 || options.quiet {
            return;
        }
        if options.verbose {
            print!("{:28}", "");
        }
        println!(
            "{:19} {:19} {} (totals)",
            sum.compressed,
            sum.uncompressed,
            ratio(sum.compressed, sum.uncompressed, sum.header)
        );
    });
}
