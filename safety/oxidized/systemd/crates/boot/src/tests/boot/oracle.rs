//! Random input for upstream's functions and for ours. `$BOOT_LOADER` is `unit-tests/boot-loader.c`, compiled as in `default.nix` there:
//! `BOOT_LOADER=.../boot-loader.so cargo test -p boot oracle -- --ignored`

use core::ffi::{CStr, c_char, c_int, c_void};
use std::sync::Mutex;

use super::config::*;
use super::entries::*;
use crate::efi::*;
use crate::efi_string::*;
use crate::secure_boot::*;
use crate::{bcd, chid, devicetree, efi_firmware, pe, smbios, util};

unsafe extern "C" {
    fn dlopen(name: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(library: *mut c_void, name: *const c_char) -> *mut c_void;
}

/// Upstream's part has global variables.
static LOCK: Mutex<()> = Mutex::new(());

fn symbol<F: Copy>(name: &CStr) -> F {
    let path = std::env::var("BOOT_LOADER").expect("$BOOT_LOADER is the library");
    let path = std::ffi::CString::new(path).unwrap();
    // SAFETY: a library that does nothing when it is loaded.
    let library = unsafe { dlopen(path.as_ptr(), 2) };
    // SAFETY: NULL is allowed, too: then the symbol is looked for in this program.
    let p = unsafe { dlsym(library, name.as_ptr()) };
    assert!(!p.is_null(), "{name:?} is not in $BOOT_LOADER");
    assert_eq!(size_of::<F>(), size_of::<*mut c_void>());
    // SAFETY: the callers know the types in boot-loader.c.
    unsafe { core::mem::transmute_copy(&p) }
}

/// Takes what a function of C returns.
unsafe fn text(p: *const u16) -> String {
    // SAFETY: the caller promises that it is a string.
    unsafe { CStr16::from_ptr(p) }.to_string()
}

struct Random(u64);

impl Random {
    fn next(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) as usize % n
    }

    fn pick<'a, T>(&mut self, from: &'a [T]) -> &'a T {
        &from[self.next(from.len())]
    }

    /// Up to `n` of these pieces
    fn string(&mut self, pieces: &[&[u8]], n: usize) -> Vec<u8> {
        (0..self.next(n + 1))
            .flat_map(|_| self.pick(pieces).to_vec())
            .collect()
    }

    /// Changes a few bytes.
    fn damage(&mut self, data: &mut [u8], within: usize) {
        for _ in 0..=self.next(3) {
            let at = self.next(within.min(data.len()));
            data[at] = match self.next(4) {
                0 => 0,
                1 => 0xff,
                2 => data[at].wrapping_add(1),
                _ => self.next(256) as u8,
            };
        }
    }
}

fn u(s: &[u8]) -> CString16 {
    xstr8_to_16(s)
}

/// With a NUL, for C.
fn c(s: &[u8]) -> Vec<u8> {
    [cut(s), b"\0"].concat()
}

const TEXT: &[&[u8]] = &[
    b"a",
    b"b",
    b"key",
    b" ",
    b"\t",
    b"\n",
    b"\r",
    b"=",
    b"\"",
    b"'",
    b"#",
    b"/",
    b"\\",
    b"+",
    b"-",
    b"1",
    b"23",
    b".conf",
    b"0",
    b"0x",
    b"18446744073709551615",
    b"9999999999",
    b"true",
    b"no",
    b".",
    b":",
    b"?",
    b"http://",
    b"\xc3\xa4",
    b"\xf0\x9f\x98\xba",
    b"\xff",
    b"\xe2\x82",
    b"\x01",
    b"\x7f",
    b"\xc0\x80",
];

#[test]
#[ignore = "needs $BOOT_LOADER"]
fn strings() {
    let _guard = LOCK.lock();
    let o_text: extern "C" fn(c_int, *mut u8) -> *const u16 = symbol(c"o_text");
    let o_fnmatch: extern "C" fn(*const u16, *const u16) -> c_int = symbol(c"o_fnmatch");
    let o_strverscmp: extern "C" fn(*const u16, *const u16) -> c_int = symbol(c"o_strverscmp");
    let o_tries: extern "C" fn(*const u16) -> *const u16 = symbol(c"o_tries");
    let mut r = Random(1);
    for _ in 0..200_000 {
        let s = r.string(TEXT, 12);
        for op in 0..8 {
            let ours = match op {
                0 => u(&s),
                1 => util::xstr8_to_path(&s),
                2 => util::mangle_stub_cmdline(&u(&s)),
                3 => util::url_replace_last_component(&u(&s), u!("new"))
                    .unwrap_or(u!("(null)").to_cstring16()),
                4 => util::remove_boot_count(&u(&s)),
                7 => {
                    let text = u(&s);
                    let (n, tail) = parse_number_tail(&text).unwrap_or((0, u!("none")));
                    let alone = parse_number(&s).unwrap_or(0);
                    let boolean = parse_boolean(&s).map_or(-1, i32::from);
                    concat16!(
                        xasprintf!("{n} "),
                        CString16::from_units(tail),
                        xasprintf!(" {alone} {boolean}")
                    )
                }
                _ => {
                    let sep: &[u8] = if op == 5 { b"=" } else { b" \t" };
                    let (mut pos, mut all) = (0, CString16::new());
                    while let Some((k, v)) = line_get_key_value(&s, sep, &mut pos) {
                        all = concat16!(all, "<", u(k), "|", u(v), ">");
                    }
                    all
                }
            };
            // SAFETY: it returns a string.
            let theirs = unsafe { text(o_text(op, c(&s).as_mut_ptr())) };
            assert_eq!(ours.to_string(), theirs, "{op} {}", s.escape_ascii());
        }

        let pattern: &[&[u8]] = &[b"a", b"b", b"c", b"*", b"?", b"[", b"]", b"-", b"\\", b"!"];
        let (p, h) = (u(&r.string(pattern, 9)), u(&r.string(&pattern[..8], 9)));
        let theirs = o_fnmatch(p.as_ptr(), h.as_ptr());
        assert_eq!(i32::from(efi_fnmatch(&p, &h)), theirs, "{p} {h}");

        let version: &[&[u8]] = &[
            b"1",
            b"0",
            b"12",
            b"a",
            b"rc",
            b"~",
            b"-",
            b"^",
            b".",
            b"_",
            b"\xc3\xa4",
        ];
        let (a, b) = (u(&r.string(version, 6)), u(&r.string(version, 6)));
        let theirs = o_strverscmp(a.as_ptr(), b.as_ptr());
        assert_eq!(strverscmp_improved(&a, &b) as i32, theirs, "{a} {b}");

        let file: &[&[u8]] = &[
            b"x",
            b"+",
            b"-",
            b"1",
            b"07",
            b"2147483647",
            b"99999999999",
            b".conf",
            b".CONF",
        ];
        let f = u(&r.string(file, 7));
        let ours = match boot_entry_parse_tries(u!("dir"), &f, u!(".conf")) {
            Some((id, t)) => format!("{id} {} {} {}", t.left, t.done, t.next_name),
            None => "none".into(),
        };
        // SAFETY: it returns a string.
        assert_eq!(ours, unsafe { text(o_tries(f.as_ptr())) }, "{f}");
    }
}

#[test]
#[ignore = "needs $BOOT_LOADER"]
fn config_file() {
    let _guard = LOCK.lock();
    let o_config: extern "C" fn(*mut u8) -> *const u16 = symbol(c"o_config");
    let mut r = Random(2);
    let keys: &[&[u8]] = &[
        b"timeout",
        b"default",
        b"preferred",
        b"editor",
        b"auto-entries",
        b"auto-firmware",
        b"auto-poweroff",
        b"auto-reboot",
        b"beep",
        b"reboot-for-bitlocker",
        b"reboot-on-error",
        b"secure-boot-enroll",
        b"secure-boot-enroll-action",
        b"secure-boot-enroll-timeout-sec",
        b"console-mode",
        b"log-level",
        b"#x",
        b"other",
    ];
    let values: &[&[u8]] = &[
        b"yes",
        b"no",
        b"1",
        b"0",
        b"17",
        b"on",
        b"\"off\"",
        b"auto",
        b"menu-force",
        b"menu-hidden",
        b"menu-disabled",
        b"@saved",
        b"@foo",
        b"max",
        b"keep",
        b"manual",
        b"force",
        b"if-safe",
        b"off",
        b"reboot",
        b"shutdown",
        b"hidden",
        b"debug",
        b"err",
        b"4294967295",
        b"4294967296",
        b"2147483647",
        b"2147483648",
        b"99999999999999999999",
        b"",
        b"a b",
    ];
    let separators: &[&[u8]] = &[b" ", b"\t", b"  ", b"", b"="];
    let ends: &[&[u8]] = &[b"\n", b"\r\n", b" \n"];
    for _ in 0..100_000 {
        let mut s = Vec::new();
        for _ in 0..r.next(12) {
            for pieces in [separators, keys, separators, values, ends] {
                s.extend(*r.pick(pieces));
            }
        }
        let mut c_ = Config::default();
        crate::efi_log::log_set_max_level(crate::efi_log::LOG_INFO);
        config_defaults_load_from_file(&mut c_, &s);
        let none = CString16::from_units(&[b'-'.into()]);
        let flags = [
            c_.editor,
            c_.auto_entries,
            c_.auto_firmware,
            c_.auto_poweroff,
            c_.auto_reboot,
            c_.beep,
            c_.reboot_for_bitlocker,
        ];
        let flags: String = flags.iter().map(|f| if *f { '1' } else { '0' }).collect();
        let ours = format!(
            "{} {} {} {} {flags} {} {} {} {} {} {}",
            c_.timeout_sec,
            c_.timeout_sec_config,
            c_.entry_default_config.as_ref().unwrap_or(&none),
            c_.entry_preferred_config.as_ref().unwrap_or(&none),
            reboot_on_error_to_string(c_.reboot_on_error),
            secure_boot_enroll_to_string(c_.secure_boot_enroll),
            secure_boot_enroll_action_to_string(c_.secure_boot_enroll_action),
            c_.secure_boot_enroll_timeout_sec,
            c_.console_mode,
            crate::efi_log::log_level_to_string(crate::efi_log::log_get_max_level()),
        );
        // SAFETY: it returns a string.
        let theirs = unsafe { text(o_config(c(&s).as_mut_ptr())) };
        assert_eq!(ours, theirs, "{}", s.escape_ascii());
    }
}

/// The order of entries, their titles, and the default one.
#[test]
#[ignore = "needs $BOOT_LOADER"]
fn menu() {
    let _guard = LOCK.lock();
    let o_menu: extern "C" fn(*mut u8, *mut u8, c_int) -> *const u16 = symbol(c"o_menu");
    let mut r = Random(3);
    let ids: &[&str] = &[
        "a.conf",
        "b.conf",
        "a-1.conf",
        "a-1.10.conf",
        "a-1.9.conf",
        "a-1~rc.conf",
        "Z.conf",
    ];
    for _ in 0..50_000 {
        let lines: Vec<[&str; 8]> = (0..=r.next(7))
            .map(|_| {
                let left = *r.pick(&["", "", "0", "1", "3"]);
                [
                    *r.pick(&["", "", "k", "l"]),
                    *r.pick(&["", "1", "1.10", "1.9", "1~rc"]),
                    *r.pick(&["", "0123456789", "0123456788", "f"]),
                    *r.pick(&["", "T", "T", "U"]),
                    left,
                    if left.is_empty() {
                        ""
                    } else {
                        *r.pick(&["0", "1"])
                    },
                    *r.pick(&["0", "0", "0", "1", "2"]),
                    *r.pick(ids),
                ]
            })
            .collect();
        let conf = format!(
            "{} {}\n{} {}\n",
            r.pick(&["default", "#"]),
            r.pick(&["a*", "*@1", "b.conf", "z*", "nothing"]),
            r.pick(&["preferred", "#", "#"]),
            r.pick(&["a*", "[bz].conf", "*"]),
        );

        let mut config = Config::default();
        config_defaults_load_from_file(&mut config, conf.as_bytes());
        for f in &lines {
            let opt = |i: usize| (!f[i].is_empty()).then(|| u(f[i].as_bytes()));
            let id = u(f[7].as_bytes());
            let mut e = BootEntry::new(LoaderType::Linux, id.clone(), |_, _, _| Ok(()));
            (e.sort_key, e.version, e.machine_id, e.title) = (opt(0), opt(1), opt(2), opt(3));
            e.profile = f[6].parse().unwrap();
            if e.profile > 0 {
                e.id = u(format!("{}@{}", f[7], e.profile).as_bytes());
                e.id_without_profile = Some(id);
            }
            e.tries = f[4].parse().ok().map(|left| Tries {
                left,
                done: f[5].parse().unwrap(),
                directory: CString16::new(),
                current_name: CString16::new(),
                next_name: CString16::new(),
            });
            config.entries.push(e);
        }
        util::sort_pointer_array(&mut config.entries, boot_entry_compare);
        generate_boot_entry_titles(&mut config);
        config_select_default_entry(&mut config);
        let mut ours = config.idx_default.to_string();
        for e in &config.entries {
            ours += &format!("\r\n{}={}", e.id, e.title_show);
        }
        let input: String = lines.iter().map(|f| f.join("|") + "\n").collect();
        let (mut a, mut b) = (c(input.as_bytes()), c(conf.as_bytes()));
        // SAFETY: it returns a string.
        let theirs = unsafe { text(o_menu(a.as_mut_ptr(), b.as_mut_ptr(), 0)) };
        assert_eq!(ours, theirs, "{input}{conf}");
    }
}

/// Copies to memory that is aligned like that of the firmware.
fn aligned(data: &[u8]) -> Vec<u64> {
    let mut words = vec![0u64; data.len().div_ceil(8) + 1];
    // SAFETY: there is room for it.
    unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), words.as_mut_ptr().cast(), data.len()) };
    words
}

/// The same input for a function of C with a pointer and a length, and for ours.
fn compare_blobs(
    seed: u64,
    n: usize,
    good: &[Vec<u8>],
    within: usize,
    theirs: impl Fn(*const u8, usize) -> *const u16,
    ours: impl Fn(&[u8]) -> String,
) {
    let mut r = Random(seed);
    let mut different = std::collections::BTreeMap::new();
    for i in 0..n {
        let mut data = r.pick(good).clone();
        if i >= good.len() {
            r.damage(&mut data, within);
            if r.next(4) == 0 {
                data.truncate(r.next(data.len()));
            }
        }
        if data.is_empty() {
            continue;
        }
        let (mine, memory) = (aligned(&data), aligned(&data));
        // SAFETY: the same memory.
        let mine = unsafe { core::slice::from_raw_parts(mine.as_ptr().cast(), data.len()) };
        // SAFETY: it returns a string.
        let theirs = unsafe { text(theirs(memory.as_ptr().cast(), data.len())) };
        let ours = ours(mine);
        assert_eq!(ours, theirs, "input {i}");
        *different.entry(theirs).or_insert(0) += 1;
    }
    println!(
        "{} results, for example {:?}",
        different.len(),
        different.iter().take(3).collect::<Vec<_>>()
    );
}

#[test]
#[ignore = "needs $BOOT_LOADER"]
fn bcd() {
    let _guard = LOCK.lock();
    let o_bcd: extern "C" fn(*mut u8, usize) -> *const u16 = symbol(c"o_bcd");
    let good: Vec<Vec<u8>> = ["win10", "corrupt", "description-empty"]
        .map(crate::bcd::tests::load_bcd)
        .map(|b| b[..b.iter().rposition(|b| *b != 0).unwrap() + 1].to_vec())
        .to_vec();
    compare_blobs(
        4,
        60_000,
        &good[..1],
        6000,
        |p, n| o_bcd(p.cast_mut(), n),
        |b| bcd::get_bcd_title(b).map_or("(null)".into(), |t| t.to_string()),
    );
}

#[test]
#[ignore = "needs $BOOT_LOADER"]
fn pe_files() {
    let _guard = LOCK.lock();
    let o_pe: extern "C" fn(*const u8, usize, u32) -> *const u16 = symbol(c"o_pe");
    let ours = |image: &[u8], profile: Option<u32>| {
        let names = [".osrel", ".cmdline", ".profile", ".linux"];
        let mut s = match pe::pe_section_table_from_base(image) {
            Err(err) => err.to_string(),
            Ok((table, size)) => {
                let mut v = [pe::PeSectionVector::default(); 4];
                let mut locate = |p| {
                    pe::pe_locate_profile_sections(&table, &names, p, Some(image), size, &mut v)
                };
                let _ = locate(None);
                let r: EFI_STATUS = locate(profile).into();
                let vectors = v.iter().map(|v| {
                    format!(
                        " {}+{} {}+{}",
                        v.memory_offset, v.memory_size, v.file_offset, v.file_size
                    )
                });
                format!("{size} {r}") + &vectors.collect::<String>()
            }
        };
        s += " kernel ";
        s += &match pe::pe_kernel_info(image) {
            Err(err) => err.to_string(),
            Ok(k) => format!(
                "Success {} {} {} {}",
                k.entry_point, k.compat_entry_point, k.size_in_memory, k.section_alignment
            ),
        };
        s
    };
    for (seed, profile) in [(5, None), (6, Some(0)), (7, Some(1)), (8, Some(3))] {
        compare_blobs(
            seed,
            60_000,
            &[crate::pe::tests::uki()],
            800,
            |p, n| o_pe(p, n, profile.unwrap_or(u32::MAX)),
            |image| ours(image, profile),
        );
    }
}

#[test]
#[ignore = "needs $BOOT_LOADER"]
fn device_trees_and_firmware() {
    let _guard = LOCK.lock();
    type Match = extern "C" fn(*const u8, usize, *const u8) -> *const u16;
    let o_devicetree: Match = symbol(c"o_devicetree");
    let o_efifw: Match = symbol(c"o_efifw");
    let status = |r: Result| EFI_STATUS::from(r).to_string();
    let tree =
        crate::devicetree::tests::blob(&[("model", b"x\0"), ("compatible", b"first\0second\0")]);
    compare_blobs(
        9,
        200_000,
        &[tree],
        200,
        |p, n| o_devicetree(p, n, c"first".as_ptr().cast()),
        |b| status(devicetree::devicetree_match_by_compatible(b, b"first")),
    );
    let mut fw = Vec::new();
    for n in [efi_firmware::FWHEADERMAGIC, 16, 4, 8] {
        fw.extend(n.to_le_bytes());
    }
    fw.extend(b"abc\x0012345678");
    compare_blobs(
        10,
        100_000,
        &[fw],
        24,
        |p, n| o_efifw(p, n, c"abc".as_ptr().cast()),
        |b| status(efi_firmware::efi_firmware_match_by_fwid(b, b"abc")),
    );
}

#[test]
#[ignore = "needs $BOOT_LOADER"]
fn smbios_tables() {
    let _guard = LOCK.lock();
    let o_smbios: extern "C" fn(*const u8, usize) -> *const u16 = symbol(c"o_smbios");
    let latin1 = |s: &[u8]| Str8(s).to_string();
    let ours = |table: &[u8]| {
        let i = smbios::raw_info(table);
        let fields = [
            i.manufacturer,
            i.product_name,
            i.product_sku,
            i.family,
            i.baseboard_product,
            i.baseboard_manufacturer,
        ];
        let mut s = format!("{}|", u8::from(smbios::in_hypervisor(table)));
        for f in fields {
            s += &latin1(f.unwrap_or(b"-"));
            s += "|";
        }
        let mut after = None;
        while let Some(next) = smbios::find_oem_string(table, b"a=", after) {
            s += &format!("<{}>", latin1(next));
            after = Some(next);
        }
        smbios::foreach(table, |t| {
            s += &format!(" {}:{}", t.kind(), t.bytes().len());
            true
        });
        s
    };
    let good = crate::smbios::tests::table();
    let mut r = Random(11);
    for i in 0..200_000 {
        let mut data = good.clone();
        if i > 0 {
            r.damage(&mut data, good.len());
        }
        // Bytes beyond ASCII are printed differently, and structures that are shorter than their header are refused here.
        data.iter_mut()
            .filter(|b| **b > 0x7f)
            .for_each(|b| *b = b'x');
        let mut short = false;
        smbios::foreach(&data, |t| {
            short = false;
            t.bytes().len() < 1000
        });
        short |= has_short_structure(&data);
        if short {
            continue;
        }
        // SAFETY: it returns a string.
        let theirs = unsafe { text(o_smbios(data.as_ptr(), data.len())) };
        assert_eq!(ours(&data), theirs, "{}", data.escape_ascii());
    }
}

fn has_short_structure(mut table: &[u8]) -> bool {
    while let [_, length, ..] = table {
        if *length < 4 {
            return true;
        }
        let Some(strings) = table.get(usize::from(*length)..) else {
            return false;
        };
        let Some(end) = strings.windows(2).position(|w| w == [0, 0]) else {
            return false;
        };
        table = &strings[end + 2..];
    }
    false
}

#[test]
#[ignore = "needs $BOOT_LOADER"]
fn hardware_ids() {
    let _guard = LOCK.lock();
    type ChidMatch = extern "C" fn(*const u8, usize, u32, *const u8, usize) -> *const u16;
    let o_chid: ChidMatch = symbol(c"o_chid");
    // The third of upstream's machines, for which no screen is needed. C reads the table once, so there is only this one.
    let table = crate::smbios::tests::structures(&[
        (
            1,
            27,
            &[(4, 1), (5, 2), (25, 3), (26, 4)],
            &["First Vendor", "Device 3", "KD03", "Tablet Y"],
        ),
        (2, 8, &[(4, 1), (5, 2)], &["First ODM", "FODM2"]),
        (127, 4, &[], &[]),
    ]);
    let raw = smbios::raw_info(&table);
    for kind in [chid::DEVICE_TYPE_DEVICETREE, chid::DEVICE_TYPE_UEFI_FW] {
        compare_blobs(
            12,
            60_000,
            &[crate::chid::tests::hwids_section()],
            400,
            |p, n| o_chid(p, n, kind, table.as_ptr(), table.len()),
            |hwids| match chid::chid_match_board(hwids, kind, &raw, None) {
                Err(err) => err.to_string(),
                Ok(d) => {
                    let at = hwids.chunks(28).position(|e| {
                        let e = e.first_chunk().and_then(chid::Device::parse);
                        e == Some(d)
                    });
                    at.unwrap().to_string()
                }
            },
        );
    }
}
