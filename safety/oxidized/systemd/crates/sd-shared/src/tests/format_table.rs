//! `src/test/test-format-table.c`, and from [`every_type`] on every type of cell, with what the C functions do for it.

use std::os::fd::AsFd;

use nix::pty::openpty;
use nix::unistd::dup2_stdout;
use sd_basic::ansi_color::{ANSI_HIGHLIGHT_RED, ANSI_RED};
use sd_basic::json::json;
use sd_basic::terminal_util::{FALLBACK_TERM, reset_terminal_feature_caches};
use sd_basic::time::now;

use super::*;

const ANSI_ADD_UNDERLINE: &str = "\x1b[4m";
const ANSI_ADD_UNDERLINE_GREY: &str = "\x1b[4m\x1b[58:5:245m";
const ANSI_BRIGHT_BLUE: &str = "\x1b[0;94m";
const ANSI_GREY: &str = "\x1b[0;38:5:245m";
const ANSI_HIGHLIGHT_GREEN: &str = "\x1b[0;1;32m";

/// True in a process that runs nothing but the given test, with the environment upstream's tests have and the given
/// one: colors, width and character set are looked up once per process. Everybody else starts such a process, checks
/// that it succeeded and gets false.
fn alone(test: &str, environment: &[(&str, &str)]) -> bool {
    const MARK: &str = "SD_SHARED_TEST_ALONE";
    let module = module_path!();
    let name = format!(
        "{}::{test}",
        module.split_once("::").map_or(module, |(_crate, m)| m)
    );
    if std::env::var(MARK).is_ok_and(|m| m == name) {
        return true;
    }
    let o = std::process::Command::new("/proc/self/exe")
        .args([&name, "--exact", "--test-threads=1", "--nocapture"])
        .env_remove("SYSTEMD_URLIFY")
        .envs([
            ("SYSTEMD_COLORS", "0"),
            ("COLUMNS", "40"),
            ("SYSTEMD_UTF8", "1"),
        ])
        .envs(environment.iter().copied())
        .env(MARK, &name)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&o.stdout);
    // The filter matches nothing if the name is misspelt, which would be a success too.
    assert!(
        o.status.success() && text.contains("1 passed"),
        "{text}{}",
        String::from_utf8_lossy(&o.stderr)
    );
    false
}

/// Only for tests that are [`alone`].
fn with_stdout<T>(fd: impl AsFd, f: impl FnOnce() -> T) -> T {
    let saved = sd_basic::stdio::stdout()
        .as_fd()
        .try_clone_to_owned()
        .unwrap();
    dup2_stdout(fd).unwrap();
    let r = f();
    dup2_stdout(saved).unwrap();
    r
}

#[track_caller]
fn assert_format(t: &Table, expected: &str) {
    let formatted = t.format_to_string().unwrap();
    assert!(
        formatted == expected,
        "is:\n{formatted}\nshould be:\n{expected}\n{formatted:?}"
    );
}

#[track_caller]
fn assert_json(t: &Table, expected: Value) {
    let v = t.to_json();
    assert!(json::equal(&v, &expected), "{v}\n{expected}");
}

#[test]
fn issue_9549() {
    if !alone("issue_9549", &[]) {
        return;
    }
    let mut table = Table::new(&["name", "type", "ro", "usage", "created", "modified"]);
    table.set_align_percent(3, 100);
    table.add_many([
        Cell::string("foooo"),
        Cell::string("raw"),
        Cell::boolean(false),
        Cell::new(CellData::Size((673.7 * 1024.0 * 1024.0) as u64)),
        Cell::string("Wed 2018-07-11 00:10:33 JST"),
        Cell::string("Wed 2018-07-11 00:16:00 JST"),
    ]);

    table.set_width(75);
    assert_format(
        &table,
        "NAME  TYPE RO  USAGE CREATED                    MODIFIED\n\
         foooo raw  no 673.6M Wed 2018-07-11 00:10:33 J… Wed 2018-07-11 00:16:00 JST\n",
    );
}

/// Of upstream's vectors only the noncharacter can be in a `String`.
#[test]
fn invalid_utf8_cell() {
    for w in (8..=64).step_by(8) {
        let mut table = Table::new(&["name", "value"]);
        table.add_many([
            Cell::string("aaaaaaaaaaaaaaaa\u{fdd0}aaaaaaaaaaaaaaaa"),
            Cell::string("second"),
        ]);
        table.set_width(w);
        assert_eq!(table.format_to_string(), Err(Errno::EINVAL));
    }
}

#[test]
fn tab_in_cell() {
    if !alone("tab_in_cell", &[]) {
        return;
    }
    let mut table = Table::new(&["name", "value"]);
    table.add_many([Cell::string("aaaaaaaa\tb"), Cell::string("1")]);
    table.add_many([
        Cell::string("wide enough to pad the tab cell"),
        Cell::string("2"),
    ]);
    table.set_width(40);
    assert_format(
        &table,
        "NAME                             VALUE\n\
         aaaaaaaa\tb                1\n\
         wide enough to pad the tab cell  2\n",
    );

    // The cell with the tab is the widest of a column that is too narrow for it.
    let mut narrow = Table::new(&["name", "value"]);
    narrow.add_many([Cell::string("aaaaaaaa\tbbbbbbbb"), Cell::string("1")]);
    narrow.add_many([Cell::string("short"), Cell::string("2")]);
    narrow.set_width(20);
    for l in narrow.format_to_string().unwrap().lines() {
        assert!(utf8_console_width(l).unwrap() <= 20, "{l:?}");
    }
}

/// What [`multiline`] and [`strv`] have in common, first with one row and then with three.
fn check_heights(table: &mut Table, more: [Cell; 4]) {
    let unlimited = "FOO         BAR\n\
                     three       two\n\
                     different lines\n\
                     lines     \n";
    for (height, expected) in [
        (
            1,
            "FOO     BAR\n\
             three… two…\n",
        ),
        (
            2,
            "FOO          BAR\n\
             three        two\n\
             different… lines\n",
        ),
        (3, unlimited),
        (usize::MAX, unlimited),
    ] {
        table.set_cell_height_max(height);
        assert_format(table, expected);
    }

    table.add_many(more);
    for (height, expected) in [
        (
            1,
            "FOO     BAR\n\
             three… two…\n\
             short    a…\n\
             short2   a…\n",
        ),
        (
            2,
            "FOO          BAR\n\
             three        two\n\
             different… lines\n\
             short          a\n            pair\n\
             short2         a\n           four…\n",
        ),
        (
            3,
            "FOO         BAR\n\
             three       two\n\
             different lines\n\
             lines     \n\
             short         a\n           pair\n\
             short2        a\n           four\n          line…\n",
        ),
        (
            usize::MAX,
            "FOO         BAR\n\
             three       two\n\
             different lines\n\
             lines     \n\
             short         a\n           pair\n\
             short2        a\n           four\n           line\n           cell\n",
        ),
    ] {
        table.set_cell_height_max(height);
        assert_format(table, expected);
    }
}

#[test]
fn multiline() {
    if !alone("multiline", &[]) {
        return;
    }
    let mut table = Table::new(&["foo", "bar"]);
    table.set_align_percent(1, 100);
    table.add_many(["three\ndifferent\nlines", "two\nlines\n"].map(Cell::string));
    check_heights(
        &mut table,
        ["short", "a\npair", "short2\n", "a\nfour\nline\ncell"].map(Cell::string),
    );
}

#[test]
fn strv() {
    if !alone("strv", &[]) {
        return;
    }
    let mut table = Table::new(&["foo", "bar"]);
    table.set_align_percent(1, 100);
    table.add_many([
        Cell::strv(["three", "different", "lines"]),
        Cell::strv(["two", "lines"]),
    ]);
    check_heights(
        &mut table,
        [
            Cell::string("short"),
            Cell::strv(["a", "pair"]),
            Cell::strv(["short2"]),
            Cell::strv(["a", "four", "line", "cell"]),
        ],
    );
}

#[test]
fn strv_wrapped() {
    if !alone("strv_wrapped", &[]) {
        return;
    }
    let mut table = Table::new(&["foo", "bar"]);
    table.set_align_percent(1, 100);
    table.add_many([
        Cell::strv_wrapped(["three", "different", "lines"]),
        Cell::strv_wrapped(["two", "lines"]),
    ]);
    for height in [1, 2, 3, usize::MAX] {
        table.set_cell_height_max(height);
        assert_format(
            &table,
            "FOO                         BAR\n\
             three different lines two lines\n",
        );
    }

    table.add_many([Cell::string("short"), Cell::strv_wrapped(["a", "pair"])]);
    table.add_many([
        Cell::strv_wrapped(["short2"]),
        Cell::strv_wrapped([
            "a", "eight", "line", "ćęłł", "___5___", "___6___", "___7___", "___8___",
        ]),
    ]);

    table.set_cell_height_max(1);
    assert_format(
        &table,
        "FOO                             BAR\n\
         three different…          two lines\n\
         short                        a pair\n\
         short2           a eight line ćęłł…\n",
    );
    table.set_cell_height_max(2);
    assert_format(
        &table,
        "FOO                           BAR\n\
         three different         two lines\n\
         lines           \n\
         short                      a pair\n\
         short2          a eight line ćęłł\n                 ___5___ ___6___…\n",
    );
    for height in [3, usize::MAX] {
        table.set_cell_height_max(height);
        assert_format(
            &table,
            "FOO                           BAR\n\
             three different         two lines\n\
             lines           \n\
             short                      a pair\n\
             short2          a eight line ćęłł\n                  ___5___ ___6___\n                  \
             ___7___ ___8___\n",
        );
    }
}

#[test]
fn json() {
    let header = |s: &str| Cell::new(CellData::Header(s.into()));
    let mut t = Table::new_raw(4);
    t.add_many(["foo bar", "quux", "piep miau", "asdf"].map(header));
    t.set_json_field_name(3, "asdf-custom");
    t.set_json_field_name(2, "ZZZ");
    t.unset_json_field_name(2);
    t.set_json_field_name(2, "zzz");

    t.add_many([
        Cell::string("v1"),
        Cell::uint(4711u32),
        Cell::boolean(true),
        Cell::empty(),
    ]);
    t.add_many([
        Cell::strv(["a", "b", "c"]),
        Cell::empty(),
        Cell::new(CellData::Mode(0o755)),
        Cell::empty(),
    ]);
    assert_json(
        &t,
        json!([
            {"foo_bar": "v1", "quux": 4711, "zzz": true, "asdf-custom": null},
            {"foo_bar": ["a", "b", "c"], "quux": null, "zzz": 0o755, "asdf-custom": null},
        ]),
    );
}

#[test]
fn json_mangling() {
    const ALPHANUMERICAL: &str = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    for (name, expected) in [
        ("foo", "foo"),
        ("foo_bar", "foo_bar"),
        ("fooBar", "fooBar"),
        ("fooBar123", "fooBar123"),
        ("foo_bar123", "foo_bar123"),
        (ALPHANUMERICAL, ALPHANUMERICAL),
        ("_123", "_123"),
        ("Foo Bar", "foo_bar"),
        ("Foo-Bar", "foo_bar"),
        ("Foo@Bar", "foo_bar"),
        ("Foo (Bar)", "foo__bar_"),
        ("MixedCase ALLCAPS", "mixedCase_ALLCAPS"),
        ("_X", "_x"),
        ("_Foo", "_foo"),
    ] {
        assert_eq!(table_mangle_to_json_field_name(name), expected);
    }
}

#[test]
fn table() {
    if !alone("table", &[]) {
        return;
    }
    let mut t = Table::new(&["one", "two", "three", "four"]);
    t.set_align_percent(3, 100);
    t.add_many([
        Cell::string("xxx"),
        Cell::string("yyy"),
        Cell::boolean(true),
        Cell::int(-1),
    ]);
    t.add_many([
        Cell::string("a long field"),
        Cell::string("yyy").uppercase(),
        Cell::boolean(false),
        Cell::int(-999999),
    ]);
    assert_format(
        &t,
        "ONE          TWO THREE    FOUR\n\
         xxx          yyy yes        -1\n\
         a long field YYY no    -999999\n",
    );
    t.set_width(40);
    assert_format(
        &t,
        "ONE            TWO   THREE          FOUR\n\
         xxx            yyy   yes              -1\n\
         a long field   YYY   no          -999999\n",
    );
    t.set_width(15);
    assert_format(
        &t,
        "ONE TWO TH… FO…\n\
         xxx yyy yes  -1\n\
         a … YYY no  -9…\n",
    );
    for width in [5, 3] {
        t.set_width(width);
        assert_format(
            &t,
            "… … … …\n\
             … … … …\n\
             … … … …\n",
        );
    }
    t.set_width(usize::MAX);
    t.set_sort(&[0, 2]);
    assert_format(
        &t,
        "ONE          TWO THREE    FOUR\n\
         a long field YYY no    -999999\n\
         xxx          yyy yes        -1\n",
    );

    t.set_header(false);
    t.add_many([
        Cell::string("fäää"),
        Cell::string("uuu"),
        Cell::boolean(true),
        Cell::int(42),
    ]);
    t.add_many([
        Cell::string("fäää"),
        Cell::string("zzz"),
        Cell::boolean(false),
        Cell::int(0),
    ]);
    t.add_many([
        Cell::empty(),
        Cell::new(CellData::Size(4711)),
        Cell::new(CellData::Timespan(5 * 60 * 1_000_000)),
        Cell::int(-123456789),
    ]);
    assert_format(
        &t,
        "a long field YYY  no      -999999\n\
         fäää         zzz  no            0\n\
         fäää         uuu  yes          42\n\
         xxx          yyy  yes          -1\n             4.6K 5min -123456789\n",
    );

    t.set_display(&[2, 0, 2, 0, 0]);
    assert_format(
        &t,
        "no   a long field no   a long field a long field\n\
         no   fäää         no   fäää         fäää\n\
         yes  fäää         yes  fäää         fäää\n\
         yes  xxx          yes  xxx          xxx\n\
         5min              5min              \n",
    );
    let pty = openpty(None, None).unwrap();
    let formatted = with_stdout(&pty.slave, || t.format_to_string());
    assert_eq!(
        formatted.unwrap(),
        "no   a long f… no   a long f… a long fi…\n\
         no   fäää      no   fäää      fäää\n\
         yes  fäää      yes  fäää      fäää\n\
         yes  xxx       yes  xxx       xxx\n\
         5min           5min           \n"
    );
}

#[test]
fn mixed_type_sort() {
    if !alone("mixed_type_sort", &[]) {
        return;
    }
    let mut table = Table::new(&["key"]);
    table.set_header(false);
    table.set_ersatz_string(TableErsatz::Dash);
    table.add_many([
        Cell::uint(1u32),
        Cell::string("b"),
        Cell::opt_string(None::<String>),
        Cell::string("a"),
    ]);
    table.set_sort(&[0]);
    assert_format(&table, "a\nb\n1\n-\n");
    table.set_reverse(0, true);
    assert_format(&table, "-\n1\nb\na\n");
}

#[test]
fn empty_primary_sort() {
    if !alone("empty_primary_sort", &[]) {
        return;
    }
    let mut table = Table::new(&["primary", "secondary"]);
    table.set_header(false);
    table.set_ersatz_string(TableErsatz::Dash);
    table.add_many([Cell::empty(), Cell::string("b")]);
    table.add_many([Cell::empty(), Cell::string("a")]);
    table.set_sort(&[0, 1]);
    assert_format(&table, "- a\n- b\n");
}

#[test]
fn tristate() {
    if !alone("tristate", &[]) {
        return;
    }
    let mut t = Table::new(&["name", "flag"]);
    for (name, flag) in [("neg", None), ("zero", Some(false)), ("pos", Some(true))] {
        t.add_many([Cell::string(name), Cell::new(CellData::Tristate(flag))]);
    }
    assert_format(&t, "NAME FLAG\nneg  \nzero no\npos  yes\n");
    t.set_ersatz_string(TableErsatz::Dash);
    assert_format(&t, "NAME FLAG\nneg  -\nzero no\npos  yes\n");
    t.set_sort(&[1]);
    assert_format(&t, "NAME FLAG\nneg  -\nzero no\npos  yes\n");
    assert_json(
        &t,
        json!([
            {"name": "neg", "flag": null},
            {"name": "zero", "flag": false},
            {"name": "pos", "flag": true},
        ]),
    );
}

#[test]
fn signed_integers() {
    if !alone("signed_integers", &[]) {
        return;
    }
    let mut t = Table::new(&["int", "int8", "int16", "int32", "int64"]);
    t.set_width(0);
    let rows: [[i64; 5]; 3] = [
        [-1; 5],
        [
            i32::MAX.into(),
            i8::MAX.into(),
            i16::MAX.into(),
            i32::MAX.into(),
            i64::MAX,
        ],
        [
            i32::MIN.into(),
            i8::MIN.into(),
            i16::MIN.into(),
            i32::MIN.into(),
            i64::MIN,
        ],
    ];
    for row in rows {
        t.add_many(row.map(Cell::int));
    }
    assert_format(
        &t,
        "INT         INT8 INT16  INT32       INT64\n\
         -1          -1   -1     -1          -1\n\
         2147483647  127  32767  2147483647  9223372036854775807\n\
         -2147483648 -128 -32768 -2147483648 -9223372036854775808\n",
    );
    t.print_json(FormatFlags::NEWLINE).unwrap();
    assert_json(
        &t,
        rows.map(
            |[a, b, c, d, e]| json!({"int": a, "int8": b, "int16": c, "int32": d, "int64": e}),
        )
        .to_vec()
        .into(),
    );
}

#[test]
fn unsigned_integers() {
    if !alone("unsigned_integers", &[]) {
        return;
    }
    let mut t = Table::new(&[
        "uint", "uint8", "uint16", "uint32", "uhex32", "uint64", "uhex64",
    ]);
    t.set_width(0);
    let small = u64::from(u32::MAX);
    let rows: [[u64; 7]; 2] = [
        [0; 7],
        [small, 255, 65535, small, small, u64::MAX, u64::MAX],
    ];
    for [a, b, c, d, e, f, g] in rows {
        t.add_many([a, b, c, d].map(Cell::uint));
        t.add_many([
            Cell::new(CellData::Uint32Hex(e as u32)),
            Cell::uint(f),
            Cell::new(CellData::Uint64Hex(g)),
        ]);
    }
    assert_format(
        &t,
        "UINT       UINT8 UINT16 UINT32     UHEX32   UINT64               UHEX64\n\
         0          0     0      0          0        0                    0\n\
         4294967295 255   65535  4294967295 ffffffff 18446744073709551615 ffffffffffffffff\n",
    );
    t.print_json(FormatFlags::NEWLINE).unwrap();
    assert_json(
        &t,
        rows.map(|[a, b, c, d, e, f, g]| {
            json!({
                "uint": a, "uint8": b, "uint16": c, "uint32": d, "uhex32": e, "uint64": f, "uhex64": g,
            })
        })
        .to_vec()
        .into(),
    );
}

#[test]
fn vertical() {
    if !alone("vertical", &[]) {
        return;
    }
    let mut t = Table::new_vertical();
    t.add_many([Cell::field("pfft aa"), Cell::string("foo")]);
    t.add_many([Cell::field("uuu o"), Cell::new(CellData::Size(1024))]);
    t.add_many([Cell::field("quux"), Cell::string("asdf")]);
    t.set_json_field_name(2, "custom-quux");
    t.add_many([
        Cell::field("lllllllllllo"),
        Cell::string("jjjjjjjjjjjjjjjjj"),
    ]);
    t.set_json_field_name(1, "DIMPFELMOSER");
    t.unset_json_field_name(1);
    t.set_json_field_name(1, "dimpfelmoser");
    assert_format(
        &t,
        concat!(
            "     pfft aa: foo\n",
            "       uuu o: 1K\n",
            "        quux: asdf\n",
            "lllllllllllo: jjjjjjjjjjjjjjjjj\n",
        ),
    );
    assert_json(
        &t,
        json!({
            "pfft_aa": "foo",
            "dimpfelmoser": 1024,
            "custom-quux": "asdf",
            "lllllllllllo": "jjjjjjjjjjjjjjjjj",
        }),
    );
}

#[test]
fn path_basename() {
    if !alone("path_basename", &[]) {
        return;
    }
    let mut t = Table::new(&["x"]);
    t.set_header(false);
    for path in ["/foo/bar", "/quux/bar", "/foo/baz"] {
        t.add(Cell::new(CellData::PathBasename(path.into())));
    }
    assert_format(&t, "bar\nbar\nbaz\n");
}

#[test]
fn dup_cell() {
    if !alone("dup_cell", &[]) {
        return;
    }
    let row = |name: &str, a: u32, b: u32, c: u32, percent, path: &str| {
        [
            Cell::string(name),
            Cell::uint(a),
            Cell::uint(b),
            Cell::uint(c),
            Cell::new(CellData::Percent(percent)),
            Cell::new(CellData::PathBasename(path.into())),
        ]
    };
    let mut t = Table::new(&["foo", "bar", "x", "baz", ".", "%", "!", "~", "+"]);
    t.set_width(75);
    t.add_many(row("hello", 42, 666, 253, 0, "/foo/bar"));
    t.add_many(["aaa", "bbb", "ccc"].map(Cell::string));
    for column in 0..9 {
        t.dup_cell(1, column).unwrap();
    }
    t.add_many(row("aaa", 0, 65535, 4294967295, 100, "../"));
    for _ in 6..9 {
        t.dup_cell(2, 0).unwrap();
    }
    assert_format(
        &t,
        "FOO     BAR   X       BAZ          .      %      !        ~        +\n\
         hello   42    666     253          0%     bar    aaa      bbb      ccc\n\
         hello   42    666     253          0%     bar    aaa      bbb      ccc\n\
         aaa     0     65535   4294967295   100%   ../    hello    hello    hello\n",
    );
}

#[test]
fn table_bps() {
    if !alone("table_bps", &[]) {
        return;
    }
    let mut table = Table::new(&["uint64", "size", "bps"]);
    for v in [
        2500, 10000000, 20000000, 25000000, 1000000000, 2000000000, 2500000000,
    ] {
        table.add_many([CellData::Uint(v), CellData::Size(v), CellData::Bps(v)].map(Cell::new));
    }
    table.set_width(50);
    assert_format(
        &table,
        "UINT64             SIZE           BPS\n\
         2500               2.4K           2.5Kbps\n\
         10000000           9.5M           10Mbps\n\
         20000000           19M            20Mbps\n\
         25000000           23.8M          25Mbps\n\
         1000000000         953.6M         1Gbps\n\
         2000000000         1.8G           2Gbps\n\
         2500000000         2.3G           2.5Gbps\n",
    );
}

#[test]
fn table_ansi() {
    let environment = [
        ("COLUMNS", "200"),
        ("SYSTEMD_COLORS", "24bit"),
        ("TERM", FALLBACK_TERM),
    ];
    if !alone("table_ansi", &environment) {
        return;
    }
    let mut table = Table::new(&["foo", "bar", "baz", "kkk"]);
    table.add(Cell::string("hallo"));
    table.add_many(
        [
            format!("knuerz{ANSI_HIGHLIGHT_RED}red{ANSI_HIGHLIGHT_GREEN}green"),
            "noansi".into(),
            format!("{ANSI_GREY}thisisgrey"),
        ]
        .map(|s| Cell::new(CellData::StringWithAnsi(s))),
    );

    let underlined = |s: &str| format!("{ANSI_ADD_UNDERLINE}{s}{ANSI_NORMAL}");
    let header = ["FOO  ", "BAR           ", "BAZ   ", "KKK       "].map(underlined);
    assert_format(
        &table,
        &format!(
            "{}\nhallo knuerz{ANSI_HIGHLIGHT_RED}red{ANSI_HIGHLIGHT_GREEN}green{ANSI_NORMAL} \
             noansi{ANSI_NORMAL} {ANSI_GREY}thisisgrey{ANSI_NORMAL}\n",
            header.join(&underlined(" "))
        ),
    );

    // SAFETY: this process runs only this test, and no other thread of it looks at the environment.
    unsafe { std::env::set_var("SYSTEMD_COLORS", "0") };
    reset_terminal_feature_caches();
    assert_format(
        &table,
        "FOO   BAR            BAZ    KKK\n\
         hallo knuerzredgreen noansi thisisgrey\n",
    );
    table.print().unwrap();
    let v = table.to_json();
    assert_eq!(
        v,
        json!([{"foo": "hallo", "bar": "knuerzredgreen", "baz": "noansi", "kkk": "thisisgrey"}])
    );
    json::dump_stdout(Some(&v), FormatFlags::COLOR_AUTO | FormatFlags::PRETTY_AUTO).unwrap();
}

/// A cell, the text (the ersatz string for None), the JSON, and the escape sequences before the text, which are those
/// of table_data_color() and table_data_underline().
type Row = (CellData, Option<String>, Value, &'static str);

/// All types in C's order, except that `Int` and `Uint` are there once for all sizes.
fn every_type(utf8: bool) -> Vec<Row> {
    use CellData::*;

    const HOUR: Usec = 3_600_000_000;
    const FAR: Usec = 3 * USEC_PER_DAY + HOUR;
    const FRIDAY: Usec = 1_234_567_890_123_456;
    const SPAN: Usec = HOUR + 123_456_789;

    let id = sd_basic::id128::Id128 {
        bytes: [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab,
            0xcd, 0xef,
        ],
    };
    let null_id = sd_basic::id128::Id128 { bytes: [0; 16] };
    let strings = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let (check, cross) = if utf8 { ("✓", "✗") } else { ("+", "-") };
    let past = now(libc::CLOCK_REALTIME) - FAR;
    let future = now(libc::CLOCK_REALTIME) + FAR;
    let monotonic = now(libc::CLOCK_MONOTONIC) + FAR;

    let mut rows: Vec<Row> = Vec::new();
    let mut add = |data: CellData, text: &str, json: Value| {
        rows.push((data, Some(text.into()), json, ""));
    };

    add(String("text".into()), "text", json!("text"));
    add(String("".into()), "", json!(""));
    add(
        StringWithAnsi("a\x1b[0;31mred\x1b[0m\tb".into()),
        "ared        b",
        json!("ared        b"),
    );
    add(Strv(strings(&["a", "bc"])), "a\nbc", json!(["a", "bc"]));
    add(
        StrvWrapped(strings(&["a", "bc"])),
        "a bc",
        json!(["a", "bc"]),
    );
    add(
        Path("/foo//../b/".into()),
        "/foo//../b/",
        json!("/foo//../b/"),
    );
    add(Path("".into()), "", json!(""));
    add(PathBasename("/foo/bar/".into()), "bar", json!("/foo/bar/"));
    // Without a filename the path is shown as it is.
    for path in ["/", "foo/..", ".", ""] {
        add(PathBasename(path.into()), path, json!(path));
    }
    add(Version("1.2~rc1".into()), "1.2~rc1", json!("1.2~rc1"));
    add(Boolean(false), "no", json!(false));
    add(Boolean(true), "yes", json!(true));
    add(BooleanCheckmark(false), cross, json!(false));
    add(BooleanCheckmark(true), check, json!(true));
    add(Tristate(Some(false)), "no", json!(false));
    add(Tristate(Some(true)), "yes", json!(true));

    for (make, usec, text) in [
        (
            Timestamp as fn(Usec) -> CellData,
            FRIDAY,
            "Sat 2009-02-14 01:31:30 XYZ",
        ),
        (TimestampUtc, FRIDAY, "Fri 2009-02-13 23:31:30 UTC"),
        (TimestampRelative, past, "3 days ago"),
        (TimestampRelative, future, "3 days left"),
        (TimestampRelativeMonotonic, monotonic, "3 days left"),
        (TimestampLeft, past, "3 days ago"),
        (TimestampLeft, future, "3 days"),
        (TimestampDate, FRIDAY, "Fri 2009-02-13"),
    ] {
        add(make(usec), text, json!(usec));
        // Not the ersatz string, and only one of them is null.
        add(make(0), "-", json!(0));
        add(make(USEC_INFINITY), "-", Value::NULL);
    }
    for (make, text) in [
        (Timespan as fn(Usec) -> CellData, "1h 2min 3.456789s"),
        (TimespanMsec, "1h 2min 3.456s"),
        // One unit is always shown.
        (TimespanDay, "1h"),
    ] {
        add(make(SPAN), text, json!(SPAN));
        add(make(0), "0", json!(0));
        add(make(USEC_INFINITY), "infinity", Value::NULL);
    }
    add(TimespanDay(FAR), "3d", json!(FAR));

    add(Size(1536), "1.5K", json!(1536));
    add(Size(0), "0B", json!(0));
    add(Bps(1_500_000), "1.5Mbps", json!(1_500_000));
    add(Bps(0), "0bps", json!(0));
    add(Int(-5), "-5", json!(-5));
    add(Uint(u64::MAX), "18446744073709551615", json!(u64::MAX));
    add(Uint32Hex(0xabc), "abc", json!(0xabc));
    add(Uint32Hex0x(u32::MAX), "0xffffffff", json!(u32::MAX));
    add(Uint64Hex(u64::MAX), "ffffffffffffffff", json!(u64::MAX));
    add(Uint64Hex0x(0), "0x0", json!(0));
    add(Percent(-1), "-1%", json!(-1));
    add(Ifindex(1), "lo", json!(1));
    add(Ifindex(i32::MAX), "2147483647", json!(i32::MAX));

    add(
        InAddr("1.2.3.4".parse().unwrap()),
        "1.2.3.4",
        json!([1, 2, 3, 4]),
    );
    add(
        InAddr("0.0.0.0".parse().unwrap()),
        "0.0.0.0",
        json!([0, 0, 0, 0]),
    );
    add(
        InAddr("fe80::1".parse().unwrap()),
        "fe80::1",
        json!([0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
    );
    // inet_ntop() has these two in decimal.
    add(
        InAddr("::ffff:1.2.3.4".parse().unwrap()),
        "::ffff:1.2.3.4",
        json!([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 1, 2, 3, 4]),
    );
    add(
        InAddr("::1.2.3.4".parse().unwrap()),
        "::1.2.3.4",
        json!([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4]),
    );
    add(InAddr("::".parse().unwrap()), "::", json!(vec![0; 16]));

    let zeros = "00000000000000000000000000000000";
    let hex = "0123456789abcdef0123456789abcdef";
    let uuid = "01234567-89ab-cdef-0123-456789abcdef";
    let null_uuid = "00000000-0000-0000-0000-000000000000";
    add(Id128(id), hex, json!(hex));
    add(Id128(null_id), zeros, json!(zeros));
    add(Uuid(id), uuid, json!(uuid));
    add(Uuid(null_id), null_uuid, json!(null_uuid));

    for make in [Uid as fn(u32) -> CellData, Gid] {
        add(make(0), "0", json!(0));
        add(make(65534), "65534", json!(65534));
    }
    add(Pid(1), "1", json!(1));
    add(Signal(libc::SIGTERM), "SIGTERM", json!(libc::SIGTERM));
    add(
        Signal(libc::SIGRTMIN() + 2),
        "SIGRTMIN+2",
        json!(libc::SIGRTMIN() + 2),
    );
    // There is always a text for these.
    add(Signal(0), "SIG0", Value::NULL);
    add(Signal(-1), "SIG-1", Value::NULL);
    add(Signal(65), "SIG65", Value::NULL);
    add(Mode(0o104755), "4755", json!(0o104755));
    add(Mode(0), "0000", json!(0));
    for (kind, text) in [
        (libc::S_IFREG, "reg"),
        (libc::S_IFDIR, "dir"),
        (libc::S_IFLNK, "lnk"),
        (libc::S_IFCHR, "chr"),
        (libc::S_IFBLK, "blk"),
        (libc::S_IFIFO, "fifo"),
        (libc::S_IFSOCK, "sock"),
    ] {
        add(ModeInodeType(kind | 0o644), text, json!(kind | 0o644));
    }
    add(Devnum(libc::makedev(8, 300)), "8:300", json!([8, 300]));
    add(
        Json(json!({"a": [1, "b"]})),
        r#"{"a":[1,"b"]}"#,
        json!({"a": [1, "b"]}),
    );

    let nothing = |data, json| (data, None, json, "");
    rows.extend([
        nothing(Tristate(None), Value::NULL),
        nothing(Size(u64::MAX), Value::NULL),
        nothing(Bps(u64::MAX), Value::NULL),
        nothing(Uid(u32::MAX), Value::NULL),
        nothing(Uid(65535), Value::NULL),
        nothing(Gid(u32::MAX), Value::NULL),
        nothing(Gid(65535), Value::NULL),
        nothing(Pid(0), Value::NULL),
        nothing(Pid(-1), Value::NULL),
        nothing(Mode(u32::MAX), Value::NULL),
        nothing(ModeInodeType(u32::MAX), Value::NULL),
        // As that of an eventfd, which has no name.
        nothing(ModeInodeType(0o644), json!(0o644)),
        nothing(Devnum(0), Value::NULL),
    ]);
    // Only these are "empty", and thus grey.
    rows.extend([
        (Empty, None, Value::NULL, ANSI_GREY),
        (Strv(Vec::new()), None, json!([]), ANSI_GREY),
        (StrvWrapped(Vec::new()), None, json!([]), ANSI_GREY),
        (
            Json(Value::NULL),
            Some("null".into()),
            Value::NULL,
            ANSI_GREY,
        ),
    ]);
    rows.push((
        Header("Some naMe".into()),
        Some("SOME NAME".into()),
        json!("Some naMe"),
        ANSI_ADD_UNDERLINE,
    ));
    rows.push((
        Field("Some naMe".into()),
        Some("Some naMe:".into()),
        json!("Some naMe"),
        ANSI_BRIGHT_BLUE,
    ));
    rows
}

/// The cell on its own, so that nothing pads it.
fn format_cell(cell: Cell, ersatz: TableErsatz) -> Result<String> {
    let mut t = Table::new(&["x"]);
    t.set_header(false);
    t.set_ersatz_string(ersatz);
    t.add(cell);
    t.format_to_string()
}

fn check_every_type(utf8: bool) {
    for (data, text, ..) in every_type(utf8) {
        for (ersatz, ersatz_text) in [
            (TableErsatz::Empty, ""),
            (TableErsatz::Dash, "-"),
            (TableErsatz::Unset, "(unset)"),
            (TableErsatz::Na, "n/a"),
        ] {
            let text = text.as_deref().unwrap_or(ersatz_text);
            let formatted = format_cell(Cell::new(data.clone()), ersatz);
            assert_eq!(formatted, Ok(format!("{text}\n")), "{data:?}");
        }
    }
}

#[test]
fn text_of_every_type() {
    if alone("text_of_every_type", &[("TZ", "XYZ-2")]) {
        check_every_type(true);
    }
}

#[test]
fn text_of_every_type_without_utf8() {
    let environment = [("TZ", "XYZ-2"), ("SYSTEMD_UTF8", "0")];
    if !alone("text_of_every_type_without_utf8", &environment) {
        return;
    }
    check_every_type(false);

    // Three characters for the ellipsis, but one is forced where the text is not ASCII either.
    for (text, width, percent, expected) in [
        ("abcdefghij", 8, 100, "abcde...\n"),
        ("abcdefghij", 8, 50, "abc...ij\n"),
        ("abcdefghij", 8, 0, "...fghij\n"),
        ("abcdefghij", 3, 50, "...\n"),
        ("abcdefghij", 2, 50, "..\n"),
        ("abcdefghij", 1, 50, ".\n"),
        ("äbcdefghij", 8, 100, "äbcdefg…\n"),
    ] {
        let mut t = Table::new(&["x"]);
        t.set_header(false);
        t.set_width(width);
        t.add(Cell::string(text).ellipsize_percent(percent));
        assert_format(&t, expected);
    }
    let mut t = Table::new(&["x"]);
    t.add_many(["three\nlines", "a\nb"].map(Cell::string));
    t.set_cell_height_max(1);
    assert_format(&t, "X\nthree...\na...\n");
}

#[test]
fn every_type_in_color() {
    let environment = [
        ("TZ", "XYZ-2"),
        ("SYSTEMD_COLORS", "24bit"),
        ("TERM", FALLBACK_TERM),
    ];
    if !alone("every_type_in_color", &environment) {
        return;
    }
    for (data, text, _, before) in every_type(true) {
        let (text, after) = match &data {
            // Has to be reset, as it may end in color.
            CellData::StringWithAnsi(s) => (s.clone(), ANSI_NORMAL),
            _ if before.is_empty() => (text.unwrap_or("n/a".into()), ""),
            _ => (text.unwrap_or("n/a".into()), ANSI_NORMAL),
        };
        let formatted = format_cell(Cell::new(data.clone()), TableErsatz::Na);
        assert_eq!(
            formatted,
            Ok(format!("{before}{text}{after}\n")),
            "{data:?}"
        );

        // A cell is at least one wide, and this padding is only cut off where nobody would see it.
        let text = if text.is_empty() { " " } else { &text };
        // An explicit color takes the place of the implied one, unless it is empty. An underline is added.
        for (color, expected) in [(ANSI_RED, ANSI_RED), ("", before)] {
            if text.contains('\n') || before == ANSI_ADD_UNDERLINE {
                continue;
            }
            for cell in [
                Cell::new(data.clone()).color(color),
                Cell::new(data.clone()).color_string(color.into()),
            ] {
                let formatted = format_cell(cell.underline(), TableErsatz::Na);
                let expected = format!("{expected}{ANSI_ADD_UNDERLINE_GREY}{text}{ANSI_NORMAL}\n");
                assert_eq!(formatted, Ok(expected), "{data:?}");
            }
        }
    }
    let header = Cell::new(CellData::Header("a".into())).color(ANSI_RED);
    assert_eq!(
        format_cell(header.clone(), TableErsatz::Na),
        Ok(format!("{ANSI_RED}{ANSI_ADD_UNDERLINE}A{ANSI_NORMAL}\n"))
    );
    assert_eq!(
        format_cell(header.underline(), TableErsatz::Na),
        Ok(format!(
            "{ANSI_RED}{ANSI_ADD_UNDERLINE_GREY}A{ANSI_NORMAL}\n"
        ))
    );
}

#[test]
fn gaps_in_color() {
    let environment = [("SYSTEMD_COLORS", "24bit"), ("TERM", FALLBACK_TERM)];
    if !alone("gaps_in_color", &environment) {
        return;
    }
    let mut t = Table::new(&["x", "y", "z"]);
    t.set_header(false);
    t.add_many([
        Cell::string("a").both_colors(ANSI_RED).both_underlines(),
        Cell::string("b").rgap_color(ANSI_RED),
        // Nothing is right of it.
        Cell::string("c").rgap_color(ANSI_RED),
    ]);
    t.add_many([
        Cell::string("d").both_underlines(),
        Cell::string("e").url("http://f/"),
        Cell::empty().underline(),
    ]);
    let both = format!("{ANSI_RED}{ANSI_ADD_UNDERLINE_GREY}");
    let line = ANSI_ADD_UNDERLINE_GREY;
    let link = "\x1b]8;;http://f/\x1b\\e\x1b]8;;\x1b\\";
    assert_format(
        &t,
        &format!(
            "{both}a{ANSI_NORMAL}{both} {ANSI_NORMAL}b{ANSI_RED} {ANSI_NORMAL}c\n\
             {line}d{ANSI_NORMAL}{line} {ANSI_NORMAL}{link} {ANSI_GREY}{line} {ANSI_NORMAL}\n"
        ),
    );
}

#[test]
fn json_of_every_type() {
    let rows = every_type(true);
    let mut t = Table::new(&["x"]);
    for (data, ..) in &rows {
        t.add(Cell::new(data.clone()));
    }
    let v = t.to_json();
    let objects = v.as_array().unwrap();
    assert_eq!(objects.len(), rows.len());
    for ((data, _, json, _), object) in rows.iter().zip(objects) {
        assert_eq!(object, &json!({"x": json}), "{data:?}");
    }
}

/// if_indextoname() is not even asked, and upstream makes ENOMEM of any missing text.
#[test]
fn interfaces_without_number() {
    for ifindex in [0, -1] {
        let mut t = Table::new(&["x"]);
        t.add(Cell::new(CellData::Ifindex(ifindex)));
        assert_eq!(t.format_to_string(), Err(Errno::ENOMEM));
        assert_eq!(t.to_json(), json!([{"x": null}]));
    }
}

/// All types in the order in which TableDataType declares them, with the values of each type in ascending order.
fn ascending() -> Vec<CellData> {
    use CellData::*;

    let id = |first, last| {
        let mut bytes = [0; 16];
        (bytes[0], bytes[15]) = (first, last);
        sd_basic::id128::Id128 { bytes }
    };
    let mut l = Vec::new();
    for make in [String as fn(_) -> _, StringWithAnsi, Header, Field] {
        l.extend(["", "Z", "a", "aa", "b", "ä"].map(|s| make(s.into())));
    }
    for make in [Strv as fn(_) -> _, StrvWrapped] {
        let words: [&[&str]; 5] = [&[], &[""], &["a"], &["a", "b"], &["b"]];
        l.extend(words.map(|w| make(w.iter().map(|s| s.to_string()).collect())));
    }
    let long = format!("/foo/{}", "x".repeat(256));
    for make in [Path as fn(_) -> _, PathBasename] {
        // By component, relative ones first, and after a component that is too long nothing is compared any more.
        l.extend(
            [
                "z",
                "/",
                "/foo",
                "/foo//a",
                "/foo/aaa",
                "/foo/./b",
                "/foo/b/../a",
                &long,
                "/foo-bar",
            ]
            .map(|s| make(s.into())),
        );
    }
    l.extend(["", "1~rc1", "1", "1.9", "1.10", "10"].map(|s| Version(s.into())));
    for make in [Boolean as fn(_) -> _, BooleanCheckmark] {
        l.extend([false, true].map(make));
    }
    l.extend([None, Some(false), Some(true)].map(Tristate));
    for make in [
        Timestamp as fn(_) -> _,
        TimestampUtc,
        TimestampRelative,
        TimestampRelativeMonotonic,
        TimestampLeft,
        TimestampDate,
        Timespan,
        TimespanMsec,
        TimespanDay,
        Size,
        Bps,
    ] {
        l.extend([0, 9, 10, u64::MAX].map(make));
    }
    l.extend([i64::MIN, -1, 0, i64::MAX].map(Int));
    l.extend([0, 9, 10, u64::MAX].map(Uint));
    for make in [Uint32Hex as fn(_) -> _, Uint32Hex0x] {
        l.extend([0, 9, 10, u32::MAX].map(make));
    }
    for make in [Uint64Hex as fn(_) -> _, Uint64Hex0x] {
        l.extend([0, 9, 10, u64::MAX].map(make));
    }
    for make in [Percent as fn(_) -> _, Ifindex] {
        l.extend([-1, 0, 9, 10].map(make));
    }
    // IPv4 addresses are compared as numbers in network byte order, which is not that of the CPU.
    let mut v4 = ["10.0.0.1", "9.0.0.2", "9.0.0.10"].map(|a| InAddr(a.parse().unwrap()));
    if cfg!(target_endian = "big") {
        v4 = ["9.0.0.2", "9.0.0.10", "10.0.0.1"].map(|a| InAddr(a.parse().unwrap()));
    }
    l.extend(v4);
    l.extend(["::1", "9::", "9::1", "10::"].map(|a| InAddr(a.parse().unwrap())));
    for make in [Id128 as fn(_) -> _, Uuid] {
        l.extend([id(0, 0), id(0, 2), id(1, 1)].map(make));
    }
    for make in [Uid as fn(_) -> _, Gid] {
        l.extend([0, 1000, 65535, u32::MAX].map(make));
    }
    for make in [Pid as fn(_) -> _, Signal] {
        l.extend([-1, 0, 9, 10].map(make));
    }
    for make in [Mode as fn(_) -> _, ModeInodeType] {
        l.extend([0, 0o644, 0o40755, 0o100644, u32::MAX].map(make));
    }
    // The dev_t of the second one is a greater number than that of the third.
    l.extend([(8, 1), (8, 300), (9, 0)].map(|(major, minor)| Devnum(libc::makedev(major, minor))));
    l.extend([json!(null), json!([1, 2]), json!([1, 3]), json!([2])].map(Json));
    l.push(Empty);
    l
}

#[test]
fn order_of_every_type() {
    if !alone("order_of_every_type", &[]) {
        return;
    }
    let cells = ascending();
    let mut t = Table::new(&["value", "number"]);
    for (i, data) in cells.iter().enumerate().rev() {
        t.add_many([Cell::new(data.clone()), Cell::uint(i as u64)]);
    }
    t.set_sort(&[0]);
    let order = |t: &Table| {
        t.to_json()
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["number"].as_u64().unwrap() as usize)
            .collect::<Vec<_>>()
    };
    let show = |l: &[usize]| {
        l.iter()
            .map(|i| format!("{:?}\n", cells[*i]))
            .collect::<String>()
    };

    let sorted = order(&t);
    let expected: Vec<usize> = (0..cells.len()).collect();
    assert!(sorted == expected, "{}", show(&sorted));

    t.set_reverse(0, true);
    let sorted = order(&t);
    let expected: Vec<usize> = expected.into_iter().rev().collect();
    assert!(sorted == expected, "{}", show(&sorted));
}

/// Rows that compare as equal stay as they were added, also in reverse.
#[test]
fn order_of_equal_cells() {
    if !alone("order_of_equal_cells", &[]) {
        return;
    }
    let mut t = Table::new(&["path"]);
    t.set_header(false);
    for path in ["/foo//bar/", "/foo/bar", "/./foo/bar/."] {
        t.add(Cell::path(path));
    }
    t.set_sort(&[0]);
    for reverse in [false, true] {
        t.set_reverse(0, reverse);
        assert_format(&t, "/foo//bar/\n/foo/bar\n/./foo/bar/.\n");
    }
}

/// table_print_full() adds the maximum of a column to SIZE_MAX if one before it has none, which wraps around.
#[test]
fn maximum_width() {
    if !alone("maximum_width", &[]) {
        return;
    }
    let format = |cells: &[Cell]| {
        let mut t = Table::new_raw(cells.len());
        t.add_many(cells.iter().cloned());
        t.format_to_string().unwrap()
    };
    let unlimited = Cell::string("aaaaaaaaaa");
    let limited = Cell::string("bbbbbb").maximum_width(3);
    let c = Cell::string("c");
    assert_eq!(format(&[limited.clone(), limited.clone()]), "bb… bb…\n");
    assert_eq!(
        format(&[limited.clone(), unlimited.clone()]),
        "bb… aaaaaaaaaa\n"
    );
    assert_eq!(
        format(&[unlimited.clone(), limited.clone(), c]),
        "aaaaaaaaaa bb… c\n"
    );
    assert_eq!(format(&[unlimited, limited]), "… …\n");
}

#[test]
fn sync_all_column_widths() {
    if !alone("sync_all_column_widths", &[]) {
        return;
    }
    let make = |name: &str| {
        let mut t = Table::new(&["name", "value"]);
        t.set_header(false);
        t.set_cell_height_max(1);
        t.add_many([name, "x"].map(Cell::string));
        t
    };
    // The room for an ellipsis is not part of what is made equal.
    let (mut a, mut b) = (make("abcdef\ng"), make("a"));
    table_sync_all_column_widths(0, vec![&mut a, &mut b]).unwrap();
    assert_format(&a, "abcdef… x\n");
    assert_format(&b, "a      x\n");

    let mut invalid = make("\u{fdd0}");
    let r = table_sync_all_column_widths(0, vec![&mut b, &mut invalid]);
    assert_eq!(r, Err(Errno::EINVAL));
}

#[test]
fn incomplete_rows() {
    if !alone("incomplete_rows", &[]) {
        return;
    }
    let mut t = Table::new(&["a", "b", "c"]);
    t.set_ersatz_string(TableErsatz::Dash);
    t.add(Cell::string("x"));
    t.fill_empty(2);
    t.add(Cell::string("y"));
    // Adds a whole row, since there is nothing to complete.
    t.fill_empty(0);
    assert_format(&t, "A B C\nx - y\n- - -\n");
    assert!(matches!(t.data(1, 2), Some(CellData::String(s)) if s == "y"));
    assert!(t.data(1, 3).is_none());
    assert!(t.cell(3, 0).is_none());
    assert_eq!(t.dup_cell(3, 0), Err(Errno::ENXIO));
}

#[test]
fn columns_of_any_width() {
    let long = "x".repeat(70_000);
    let mut t = Table::new(&["a", "b"]);
    t.set_width(0);
    t.set_header(false);
    t.add_many([
        Cell::string(long.as_str()),
        Cell::string("y"),
        Cell::string("z"),
        Cell::string("y"),
    ]);
    let padding = " ".repeat(long.len() - 1);
    assert_format(&t, &format!("{long} y\nz{padding} y\n"));
}

#[test]
fn errors_of_the_output() {
    if !alone("errors_of_the_output", &[]) {
        return;
    }
    let mut t = Table::new(&["a"]);
    t.add(Cell::string("x"));
    let full = std::fs::File::options()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let results = with_stdout(&full, || {
        [
            t.print(),
            t.print_full(true),
            t.print_json(FormatFlags::OFF),
            t.print_json(FormatFlags::NEWLINE),
        ]
    });
    let failed = Err(Errno::ENOSPC);
    assert_eq!(results, [Ok(()), failed, failed, failed]);
}
