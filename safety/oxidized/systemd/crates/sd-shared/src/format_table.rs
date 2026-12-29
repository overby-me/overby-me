//! `src/shared/format-table.c`: tables whose columns shrink and wrap to fit the
//! terminal, or that turn into JSON.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt::Write as _;
use std::io::Write as _;
use std::net::IpAddr;
use std::os::fd::AsFd;

use sd_basic::format_ifname::{FormatIfnameFlag, format_ifname_full};
use sd_basic::glyph_util::{Glyph, glyph, glyph_check_mark};
use sd_basic::id128::Id128;
use sd_basic::in_addr_util::in_addr_to_string;
use sd_basic::path_util::{path_compare, path_extract_filename};
use sd_basic::signal_util::signal_to_string;
pub use sd_basic::stat_util::inode_type_to_string;
use sd_basic::string_util::{
    ellipsize, string_extract_line, string_truncate_lines, strip_tab_ansi, strverscmp_improved,
    yes_no,
};
use sd_basic::time::{
    TimestampStyle, USEC_INFINITY, USEC_PER_DAY, USEC_PER_MSEC, Usec, format_timespan,
    format_timestamp, format_timestamp_relative_full, format_timestamp_style,
};
use sd_basic::utf8::utf8_console_width;
use sd_basic::{Errno, Result, log_error_errno};
use sd_varlink::json::{self, FormatFlags, Map, Value};

use crate::ansi_color::{
    ANSI_NORMAL, ansi_add_underline, ansi_add_underline_grey, ansi_bright_blue, ansi_grey,
    colors_enabled, underline_enabled,
};
use crate::pager::{PagerFlags, pager_have, pager_open};
use crate::pretty_print::{terminal_urlify, urlify_enabled};
use sd_basic::terminal_util::{columns, isatty_safe};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TableErsatz {
    #[default]
    Empty,
    Dash,
    Unset,
    Na,
}

impl TableErsatz {
    fn as_str(self) -> &'static str {
        match self {
            TableErsatz::Empty => "",
            TableErsatz::Dash => "-",
            TableErsatz::Unset => "(unset)",
            TableErsatz::Na => "n/a",
        }
    }
}

/// The content of a cell. Cells of different types sort in the order declared.
#[derive(Clone, Debug)]
pub enum CellData {
    Empty,
    String(String),
    /// May contain escape sequences, which JSON output goes without.
    StringWithAnsi(String),
    Header(String),
    /// The name in the first column of a vertical table.
    Field(String),
    Strv(Vec<String>),
    /// Words that are filled into the width available.
    StrvWrapped(Vec<String>),
    Path(String),
    /// Only the last component is shown, but JSON has all of it.
    PathBasename(String),
    Version(String),
    Boolean(bool),
    BooleanCheckmark(bool),
    Tristate(Option<bool>),
    Timestamp(Usec),
    TimestampUtc(Usec),
    TimestampRelative(Usec),
    TimestampRelativeMonotonic(Usec),
    TimestampLeft(Usec),
    TimestampDate(Usec),
    Timespan(Usec),
    TimespanMsec(Usec),
    TimespanDay(Usec),
    /// `u64::MAX` is no size.
    Size(u64),
    Bps(u64),
    Int(i64),
    Uint(u64),
    Uint32Hex(u32),
    Uint32Hex0x(u32),
    Uint64Hex(u64),
    Uint64Hex0x(u64),
    Percent(i32),
    Ifindex(i32),
    InAddr(IpAddr),
    Id128(Id128),
    Uuid(Id128),
    Uid(u32),
    Gid(u32),
    Pid(i32),
    Signal(i32),
    /// `u32::MAX` is no mode.
    Mode(u32),
    ModeInodeType(u32),
    Devnum(u64),
    Json(Value),
}

pub const FORMAT_BYTES_USE_IEC: u32 = 1 << 0;
pub const FORMAT_BYTES_BELOW_POINT: u32 = 1 << 1;
pub const FORMAT_BYTES_TRAILING_B: u32 = 1 << 2;

/// None for `u64::MAX`.
pub fn format_bytes_full(t: u64, flags: u32) -> Option<String> {
    if t == u64::MAX {
        return None;
    }
    let base: u64 = if flags & FORMAT_BYTES_USE_IEC != 0 {
        1024
    } else {
        1000
    };
    for (i, suffix) in ["E", "P", "T", "G", "M", "K"].iter().enumerate() {
        let factor = base.pow(6 - i as u32);
        if t >= factor {
            let whole = t / factor;
            let rest = if i != 5 {
                t / (factor / base) * 10 / base
            } else {
                t * 10 / factor
            } % 10;
            return Some(if flags & FORMAT_BYTES_BELOW_POINT != 0 && rest > 0 {
                format!("{whole}.{rest}{suffix}")
            } else {
                format!("{whole}{suffix}")
            });
        }
    }
    Some(format!(
        "{t}{}",
        if flags & FORMAT_BYTES_TRAILING_B != 0 {
            "B"
        } else {
            ""
        }
    ))
}

pub fn format_bytes(t: u64) -> Option<String> {
    format_bytes_full(
        t,
        FORMAT_BYTES_USE_IEC | FORMAT_BYTES_BELOW_POINT | FORMAT_BYTES_TRAILING_B,
    )
}

impl CellData {
    fn is_empty(&self) -> bool {
        match self {
            CellData::Empty => true,
            CellData::Strv(l) | CellData::StrvWrapped(l) => l.is_empty(),
            CellData::Json(v) => v.is_null(),
            _ => false,
        }
    }

    fn rank(&self) -> u32 {
        use CellData::*;
        match self {
            Empty => u32::MAX,
            String(_) => 1,
            StringWithAnsi(_) => 2,
            Header(_) => 3,
            Field(_) => 4,
            Strv(_) => 5,
            StrvWrapped(_) => 6,
            Path(_) => 7,
            PathBasename(_) => 8,
            Version(_) => 9,
            Boolean(_) => 10,
            BooleanCheckmark(_) => 11,
            Tristate(_) => 12,
            Timestamp(_) => 13,
            TimestampUtc(_) => 14,
            TimestampRelative(_) => 15,
            TimestampRelativeMonotonic(_) => 16,
            TimestampLeft(_) => 17,
            TimestampDate(_) => 18,
            Timespan(_) => 19,
            TimespanMsec(_) => 20,
            TimespanDay(_) => 21,
            Size(_) => 22,
            Bps(_) => 23,
            Int(_) => 24,
            Uint(_) => 25,
            Uint32Hex(_) => 26,
            Uint32Hex0x(_) => 27,
            Uint64Hex(_) => 28,
            Uint64Hex0x(_) => 29,
            Percent(_) => 30,
            Ifindex(_) => 31,
            InAddr(IpAddr::V4(_)) => 32,
            InAddr(IpAddr::V6(_)) => 33,
            Id128(_) => 34,
            Uuid(_) => 35,
            Uid(_) => 36,
            Gid(_) => 37,
            Pid(_) => 38,
            Signal(_) => 39,
            Mode(_) => 40,
            ModeInodeType(_) => 41,
            Devnum(_) => 42,
            Json(_) => 43,
        }
    }

    fn compare(&self, other: &Self) -> Ordering {
        use CellData::*;
        match (self, other) {
            (String(a), String(b)) | (StringWithAnsi(a), StringWithAnsi(b)) => a.cmp(b),
            (Field(a), Field(b)) | (Header(a), Header(b)) => a.cmp(b),
            (Path(a), Path(b)) | (PathBasename(a), PathBasename(b)) => path_compare(a, b),
            (Version(a), Version(b)) => strverscmp_improved(a, b),
            (Strv(a), Strv(b)) | (StrvWrapped(a), StrvWrapped(b)) => a.cmp(b),
            (Boolean(a), Boolean(b)) | (BooleanCheckmark(a), BooleanCheckmark(b)) => a.cmp(b),
            (Tristate(a), Tristate(b)) => a.cmp(b),
            (Timestamp(a), Timestamp(b))
            | (TimestampUtc(a), TimestampUtc(b))
            | (TimestampRelative(a), TimestampRelative(b))
            | (TimestampRelativeMonotonic(a), TimestampRelativeMonotonic(b))
            | (TimestampLeft(a), TimestampLeft(b))
            | (TimestampDate(a), TimestampDate(b))
            | (Timespan(a), Timespan(b))
            | (TimespanMsec(a), TimespanMsec(b))
            | (TimespanDay(a), TimespanDay(b))
            | (Size(a), Size(b))
            | (Bps(a), Bps(b))
            | (Uint(a), Uint(b))
            | (Uint64Hex(a), Uint64Hex(b))
            | (Uint64Hex0x(a), Uint64Hex0x(b)) => a.cmp(b),
            (Int(a), Int(b)) => a.cmp(b),
            (Uint32Hex(a), Uint32Hex(b))
            | (Uint32Hex0x(a), Uint32Hex0x(b))
            | (Uid(a), Uid(b))
            | (Gid(a), Gid(b))
            | (Mode(a), Mode(b))
            | (ModeInodeType(a), ModeInodeType(b)) => a.cmp(b),
            (Percent(a), Percent(b))
            | (Ifindex(a), Ifindex(b))
            | (Pid(a), Pid(b))
            | (Signal(a), Signal(b)) => a.cmp(b),
            // Upstream compares the number of an IPv4 address in network byte order.
            (InAddr(IpAddr::V4(a)), InAddr(IpAddr::V4(b))) => {
                u32::from_ne_bytes(a.octets()).cmp(&u32::from_ne_bytes(b.octets()))
            }
            (InAddr(IpAddr::V6(a)), InAddr(IpAddr::V6(b))) => a.octets().cmp(&b.octets()),
            (Id128(a), Id128(b)) | (Uuid(a), Uuid(b)) => a.bytes.cmp(&b.bytes),
            (Devnum(a), Devnum(b)) => {
                (libc::major(*a), libc::minor(*a)).cmp(&(libc::major(*b), libc::minor(*b)))
            }
            (Json(a), Json(b)) => json::json_variant_compare(Some(a), Some(b)),
            _ => self.rank().cmp(&other.rank()),
        }
    }

    fn to_json(&self) -> Value {
        use CellData::*;
        match self {
            Empty => Value::NULL,
            String(s) | Path(s) | PathBasename(s) | Field(s) | Header(s) | Version(s) => {
                s.as_str().into()
            }
            StringWithAnsi(s) => strip_tab_ansi(s, None).into(),
            Strv(l) | StrvWrapped(l) => l.clone().into(),
            Boolean(b) | BooleanCheckmark(b) | Tristate(Some(b)) => (*b).into(),
            Tristate(None) => Value::NULL,
            Timestamp(USEC_INFINITY)
            | TimestampUtc(USEC_INFINITY)
            | TimestampRelative(USEC_INFINITY)
            | TimestampRelativeMonotonic(USEC_INFINITY)
            | TimestampLeft(USEC_INFINITY)
            | TimestampDate(USEC_INFINITY)
            | Timespan(USEC_INFINITY)
            | TimespanMsec(USEC_INFINITY)
            | TimespanDay(USEC_INFINITY)
            | Size(u64::MAX)
            | Bps(u64::MAX)
            | Mode(u32::MAX)
            | ModeInodeType(u32::MAX)
            | Uid(u32::MAX | 0xffff)
            | Gid(u32::MAX | 0xffff)
            | Devnum(0) => Value::NULL,
            Timestamp(u)
            | TimestampUtc(u)
            | TimestampRelative(u)
            | TimestampRelativeMonotonic(u)
            | TimestampLeft(u)
            | TimestampDate(u)
            | Timespan(u)
            | TimespanMsec(u)
            | TimespanDay(u)
            | Size(u)
            | Bps(u)
            | Uint(u)
            | Uint64Hex(u)
            | Uint64Hex0x(u) => (*u).into(),
            Int(i) => (*i).into(),
            Uint32Hex(u) | Uint32Hex0x(u) | Uid(u) | Gid(u) | Mode(u) | ModeInodeType(u) => {
                (*u).into()
            }
            Percent(p) => (*p).into(),
            Ifindex(p) | Pid(p) if *p <= 0 => Value::NULL,
            Signal(p) if !(1..=64).contains(p) => Value::NULL,
            Ifindex(p) | Pid(p) | Signal(p) => (*p).into(),
            InAddr(IpAddr::V4(a)) => a.octets().to_vec().into(),
            InAddr(IpAddr::V6(a)) => a.octets().to_vec().into(),
            Id128(id) => id.to_string().into(),
            Uuid(id) => id.to_uuid_string().into(),
            Devnum(d) => vec![libc::major(*d), libc::minor(*d)].into(),
            Json(v) => v.clone(),
        }
    }
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct CellSettings: u8 {
        const MINIMUM_WIDTH = 1 << 0;
        const WEIGHT = 1 << 1;
        const ALIGN_PERCENT = 1 << 2;
        const ELLIPSIZE_PERCENT = 1 << 3;
    }
}

/// A cell with its looks, built by chaining.
#[derive(Clone, Debug)]
pub struct Cell {
    data: CellData,
    minimum_width: usize,
    maximum_width: usize,
    weight: u32,
    align_percent: u32,
    ellipsize_percent: u32,
    uppercase: bool,
    underline: bool,
    rgap_underline: bool,
    /// Empty for none, like the next one.
    color: Cow<'static, str>,
    rgap_color: &'static str,
    url: Option<String>,
    /// Which of the settings above were made. The cell above is where the others come from.
    set: CellSettings,
}

impl Cell {
    pub fn new(data: CellData) -> Self {
        Self {
            uppercase: matches!(data, CellData::Header(_)),
            data,
            minimum_width: 1,
            maximum_width: usize::MAX,
            weight: 100,
            align_percent: 0,
            ellipsize_percent: 100,
            underline: false,
            rgap_underline: false,
            color: Cow::Borrowed(""),
            rgap_color: "",
            url: None,
            set: CellSettings::empty(),
        }
    }

    pub fn empty() -> Self {
        Self::new(CellData::Empty)
    }

    pub fn string(s: impl Into<String>) -> Self {
        Self::new(CellData::String(s.into()))
    }

    /// An empty cell for None.
    pub fn opt_string(s: Option<impl Into<String>>) -> Self {
        s.map_or_else(Self::empty, Self::string)
    }

    pub fn field(s: impl Into<String>) -> Self {
        Self::new(CellData::Field(s.into()))
    }

    pub fn path(s: impl Into<String>) -> Self {
        Self::new(CellData::Path(s.into()))
    }

    pub fn strv<T: Into<String>>(l: impl IntoIterator<Item = T>) -> Self {
        Self::new(CellData::Strv(l.into_iter().map(Into::into).collect()))
    }

    pub fn strv_wrapped<T: Into<String>>(l: impl IntoIterator<Item = T>) -> Self {
        Self::new(CellData::StrvWrapped(
            l.into_iter().map(Into::into).collect(),
        ))
    }

    pub fn boolean(b: bool) -> Self {
        Self::new(CellData::Boolean(b))
    }

    pub fn uint(u: impl Into<u64>) -> Self {
        Self::new(CellData::Uint(u.into()))
    }

    pub fn int(i: impl Into<i64>) -> Self {
        Self::new(CellData::Int(i.into()))
    }

    pub fn minimum_width(mut self, w: usize) -> Self {
        self.minimum_width = w;
        self.set |= CellSettings::MINIMUM_WIDTH;
        self
    }

    pub fn maximum_width(mut self, w: usize) -> Self {
        self.maximum_width = w;
        self
    }

    pub fn weight(mut self, w: u32) -> Self {
        self.weight = w;
        self.set |= CellSettings::WEIGHT;
        self
    }

    pub fn align_percent(mut self, p: u32) -> Self {
        self.align_percent = p;
        self.set |= CellSettings::ALIGN_PERCENT;
        self
    }

    pub fn ellipsize_percent(mut self, p: u32) -> Self {
        self.ellipsize_percent = p;
        self.set |= CellSettings::ELLIPSIZE_PERCENT;
        self
    }

    pub fn color(mut self, color: &'static str) -> Self {
        self.color = color.into();
        self
    }

    pub fn color_string(mut self, color: String) -> Self {
        self.color = color.into();
        self
    }

    pub fn rgap_color(mut self, color: &'static str) -> Self {
        self.rgap_color = color;
        self
    }

    pub fn both_colors(self, color: &'static str) -> Self {
        self.color(color).rgap_color(color)
    }

    pub fn underline(mut self) -> Self {
        self.underline = true;
        self
    }

    pub fn both_underlines(mut self) -> Self {
        self.underline = true;
        self.rgap_underline = true;
        self
    }

    pub fn url(mut self, url: impl Into<String>) -> Self {
        self.url = Some(url.into());
        self
    }

    pub fn uppercase(mut self) -> Self {
        self.uppercase = true;
        self
    }

    fn color_sequence(&self) -> Option<&str> {
        if !self.color.is_empty() {
            return Some(&self.color);
        }
        if self.data.is_empty() {
            return Some(ansi_grey());
        }
        matches!(self.data, CellData::Field(_)).then(ansi_bright_blue)
    }

    fn underline_sequence(&self, underline: bool) -> Option<&'static str> {
        if underline {
            return Some(ansi_add_underline_grey());
        }
        matches!(self.data, CellData::Header(_)).then(ansi_add_underline)
    }
}

pub struct Table {
    n_columns: usize,
    cells: Vec<Cell>,
    header: bool,
    vertical: bool,
    ersatz: TableErsatz,
    /// 0: as wide as necessary. `usize::MAX`: at most as wide as the terminal.
    width: usize,
    cell_height_max: usize,
    display_map: Option<Vec<usize>>,
    sort_map: Vec<usize>,
    reverse_map: Vec<bool>,
    json_fields: Vec<Option<String>>,
}

fn format_strv_width(l: &[String], column_width: usize) -> String {
    let mut out = String::new();
    let mut position = 0usize;
    for word in l {
        let len = utf8_console_width(word).unwrap_or(usize::MAX);
        let next = position.saturating_add(1).saturating_add(len);
        if position == 0 {
            position = len;
        } else if next <= column_width {
            out.push(' ');
            position = next;
        } else {
            out.push('\n');
            position = len;
        }
        out.push_str(word);
    }
    out
}

/// The width of the longest line. `EINVAL` for characters that are none.
fn console_width(s: &str) -> Result<usize> {
    s.split('\n').try_fold(0, |width, line| {
        Ok(width.max(utf8_console_width(line).ok_or(Errno::EINVAL)?))
    })
}

fn align_string(s: &str, url: Option<&str>, new_length: usize, percent: u32) -> String {
    let clickable = url.map_or_else(|| s.to_string(), |url| terminal_urlify(url, s));
    let w = utf8_console_width(s).unwrap_or(0);
    if w >= new_length {
        return clickable;
    }
    let space = new_length - w;
    let left = space * percent as usize / 100;
    // Not as the width of a format, which must not be more than 65535.
    format!(
        "{}{clickable}{}",
        " ".repeat(left),
        " ".repeat(space - left)
    )
}

impl Table {
    pub fn new_raw(n_columns: usize) -> Self {
        Self {
            n_columns,
            cells: Vec::new(),
            header: true,
            vertical: false,
            ersatz: TableErsatz::Empty,
            width: usize::MAX,
            cell_height_max: usize::MAX,
            display_map: None,
            sort_map: Vec::new(),
            reverse_map: vec![false; n_columns],
            json_fields: Vec::new(),
        }
    }

    pub fn new(headers: &[&str]) -> Self {
        let mut t = Self::new_raw(headers.len());
        for h in headers {
            t.add(Cell::new(CellData::Header(h.to_string())));
        }
        t
    }

    pub fn new_vertical() -> Self {
        let mut t = Self::new_raw(2);
        t.vertical = true;
        t.header = false;
        t.add(Cell::new(CellData::Header("key".into())).align_percent(100));
        t.add(Cell::new(CellData::Header("value".into())));
        t
    }

    /// Appends a cell. Settings that were not made are those of the cell above.
    pub fn add(&mut self, mut cell: Cell) -> &mut Cell {
        if let Some(above) = self
            .cells
            .len()
            .checked_sub(self.n_columns)
            .map(|i| &self.cells[i])
        {
            if !cell.set.contains(CellSettings::MINIMUM_WIDTH) {
                cell.minimum_width = above.minimum_width;
            }
            if !cell.set.contains(CellSettings::WEIGHT) {
                cell.weight = above.weight;
            }
            if !cell.set.contains(CellSettings::ALIGN_PERCENT) {
                cell.align_percent = above.align_percent;
            }
            if !cell.set.contains(CellSettings::ELLIPSIZE_PERCENT) {
                cell.ellipsize_percent = above.ellipsize_percent;
            }
        }
        let i = self.cells.len();
        self.cells.push(cell);
        &mut self.cells[i]
    }

    pub fn add_many(&mut self, cells: impl IntoIterator<Item = Cell>) {
        for cell in cells {
            self.add(cell);
        }
    }

    /// Fills up the row to the given column, with one empty cell at least: 0 completes the row, or adds an empty one.
    ///
    /// # Panics
    /// If there is no such column.
    pub fn fill_empty(&mut self, until_column: usize) {
        assert!(until_column < self.n_columns, "no such column");
        loop {
            self.add(Cell::empty());
            if self.cells.len() % self.n_columns == until_column {
                break;
            }
        }
    }

    /// The header cell of a column, to change its looks.
    pub fn header_cell(&mut self, column: usize) -> &mut Cell {
        &mut self.cells[column]
    }

    fn index(&self, row: usize, column: usize) -> Option<usize> {
        let i = row * self.n_columns + column;
        (column < self.n_columns && i < self.cells.len()).then_some(i)
    }

    pub fn cell(&mut self, row: usize, column: usize) -> Option<&mut Cell> {
        self.index(row, column).map(|i| &mut self.cells[i])
    }

    pub fn data(&self, row: usize, column: usize) -> Option<&CellData> {
        self.index(row, column).map(|i| &self.cells[i].data)
    }

    /// Appends a cell once more, with all of its settings.
    pub fn dup_cell(&mut self, row: usize, column: usize) -> Result {
        let i = self.index(row, column).ok_or(Errno::ENXIO)?;
        self.cells.push(self.cells[i].clone());
        Ok(())
    }

    pub fn set_header(&mut self, b: bool) {
        self.header = b;
    }

    pub fn set_width(&mut self, width: usize) {
        self.width = width;
    }

    pub fn set_cell_height_max(&mut self, height: usize) {
        self.cell_height_max = height;
    }

    pub fn set_ersatz_string(&mut self, ersatz: TableErsatz) {
        self.ersatz = ersatz;
    }

    pub fn set_display(&mut self, columns: &[usize]) {
        self.display_map.get_or_insert_default().extend(columns);
    }

    pub fn set_sort(&mut self, columns: &[usize]) {
        self.sort_map.extend(columns);
    }

    pub fn set_reverse(&mut self, column: usize, b: bool) {
        self.reverse_map[column] = b;
    }

    pub fn hide_column_from_display(&mut self, columns: &[usize]) {
        let n = self.n_columns;
        self.display_map
            .get_or_insert_with(|| (0..n).collect())
            .retain(|c| !columns.contains(c));
    }

    pub fn set_align_percent(&mut self, column: usize, percent: u32) {
        self.cells[column].align_percent = percent;
    }

    pub fn set_json_field_name(&mut self, index: usize, name: &str) {
        if self.json_fields.len() <= index {
            self.json_fields.resize(index + 1, None);
        }
        self.json_fields[index] = Some(name.to_string());
    }

    /// Goes back to the name made from the header.
    pub fn unset_json_field_name(&mut self, index: usize) {
        if let Some(name) = self.json_fields.get_mut(index) {
            *name = None;
        }
    }

    /// The number of rows, the header included.
    pub fn rows(&self) -> usize {
        self.cells.len() / self.n_columns
    }

    pub fn is_empty(&self) -> bool {
        self.rows() <= 1
    }

    /// The indices of the first cells of all rows, in the order to show them.
    fn sorted_rows(&self) -> Vec<usize> {
        let mut rows: Vec<usize> = (0..self.rows()).map(|i| i * self.n_columns).collect();
        if !self.sort_map.is_empty() {
            rows[1..].sort_by(|a, b| {
                for c in &self.sort_map {
                    let r = self.cells[a + c].data.compare(&self.cells[b + c].data);
                    if r != Ordering::Equal {
                        return if self.reverse_map[*c] { r.reverse() } else { r };
                    }
                }
                a.cmp(b)
            });
        }
        rows
    }

    /// `ENOMEM` if there is no text for the cell, since upstream drops the actual error and takes it for that.
    fn format(&self, cell: &Cell, avoid_uppercasing: bool, column_width: usize) -> Result<String> {
        use CellData::*;

        let ersatz = || self.ersatz.as_str().to_string();
        let text = |s: &str| {
            let mut s = if cell.uppercase && !avoid_uppercasing {
                s.to_ascii_uppercase()
            } else {
                s.to_string()
            };
            if matches!(cell.data, Field(_)) {
                s.push(':');
            }
            s
        };
        Ok(match &cell.data {
            Empty => ersatz(),
            String(s) | StringWithAnsi(s) | Path(s) | Field(s) | Header(s) | Version(s) => text(s),
            PathBasename(s) => text(&path_extract_filename(s).unwrap_or_else(|_| s.clone())),
            Strv(l) | StrvWrapped(l) if l.is_empty() => ersatz(),
            Strv(l) => l.join("\n"),
            StrvWrapped(l) => format_strv_width(l, column_width),
            Boolean(b) | Tristate(Some(b)) => yes_no(*b).to_string(),
            BooleanCheckmark(b) => glyph_check_mark(*b).to_string(),
            Tristate(None) => ersatz(),
            Timestamp(u) => format_timestamp(*u).unwrap_or("-".into()),
            TimestampUtc(u) => {
                format_timestamp_style(*u, TimestampStyle::Utc).unwrap_or("-".into())
            }
            TimestampDate(u) => {
                format_timestamp_style(*u, TimestampStyle::Date).unwrap_or("-".into())
            }
            TimestampRelative(u) => format_timestamp_relative_full(*u, libc::CLOCK_REALTIME, false)
                .unwrap_or("-".into()),
            TimestampRelativeMonotonic(u) => {
                format_timestamp_relative_full(*u, libc::CLOCK_MONOTONIC, false)
                    .unwrap_or("-".into())
            }
            TimestampLeft(u) => {
                format_timestamp_relative_full(*u, libc::CLOCK_REALTIME, true).unwrap_or("-".into())
            }
            Timespan(u) => format_timespan(*u, 0),
            TimespanMsec(u) => format_timespan(*u, USEC_PER_MSEC),
            TimespanDay(u) => format_timespan(*u, USEC_PER_DAY),
            Size(u) => format_bytes(*u).unwrap_or_else(ersatz),
            Bps(u) => {
                format_bytes_full(*u, FORMAT_BYTES_BELOW_POINT).map_or_else(ersatz, |s| s + "bps")
            }
            Int(i) => i.to_string(),
            Uint(u) => u.to_string(),
            Uint32Hex(u) => format!("{u:x}"),
            Uint32Hex0x(u) => format!("0x{u:x}"),
            Uint64Hex(u) => format!("{u:x}"),
            Uint64Hex0x(u) => format!("0x{u:x}"),
            Percent(p) => format!("{p}%"),
            Ifindex(i) => format_ifname_full(*i, FormatIfnameFlag::Ifindex)
                .ok()
                .ok_or(Errno::ENOMEM)?,
            InAddr(a) => in_addr_to_string(*a),
            Id128(id) => id.to_string(),
            Uuid(id) => id.to_uuid_string(),
            Uid(u32::MAX | 0xffff)
            | Gid(u32::MAX | 0xffff)
            | Mode(u32::MAX)
            | ModeInodeType(u32::MAX)
            | Devnum(0) => ersatz(),
            Uid(u) | Gid(u) => u.to_string(),
            Pid(p) if *p <= 0 => ersatz(),
            Pid(p) => p.to_string(),
            Signal(s) => format!("SIG{}", signal_to_string(*s)),
            Mode(m) => format!("{:04o}", m & 0o7777),
            ModeInodeType(m) => inode_type_to_string(*m).map_or_else(ersatz, str::to_string),
            Devnum(d) => format!("{}:{}", libc::major(*d), libc::minor(*d)),

            Json(v) => json::format(v, FormatFlags::empty())
                .ok()
                .ok_or(Errno::ENOMEM)?,
        })
    }

    fn format_strip_ansi(
        &self,
        cell: &Cell,
        avoid_uppercasing: bool,
        column_width: usize,
    ) -> Result<String> {
        let s = self.format(cell, avoid_uppercasing, column_width)?;
        Ok(if matches!(cell.data, CellData::StringWithAnsi(_)) {
            strip_tab_ansi(&s, None)
        } else {
            s
        })
    }

    /// The width a cell asks for, and the one with which there is also room for an ellipsis if lines are left out.
    fn requested_width(&self, cell: &Cell, available: usize) -> Result<(usize, usize)> {
        let mut s = self.format_strip_ansi(cell, false, available)?;
        let mut with_ellipsis = 0;
        if self.cell_height_max != usize::MAX {
            let (truncated, applied) = string_truncate_lines(&s, self.cell_height_max);
            if applied {
                // The last line shown gets an ellipsis.
                let (last, _) = string_extract_line(&s, self.cell_height_max - 1);
                with_ellipsis = utf8_console_width(last).unwrap_or(0)
                    + utf8_console_width(glyph(Glyph::Ellipsis)).unwrap_or(0);
            }
            s = truncated;
        }
        let width = console_width(&s)?
            .min(cell.maximum_width)
            .max(cell.minimum_width);
        Ok((width, width.max(with_ellipsis)))
    }

    fn display_columns(&self) -> Vec<usize> {
        self.display_map
            .clone()
            .unwrap_or_else(|| (0..self.n_columns).collect())
    }

    fn column_widths(&self, display: &[usize]) -> Result<Vec<usize>> {
        let n = display.len();
        let first = if self.header { 0 } else { 1 };
        let mut minimum = vec![1usize; n];
        let mut maximum = vec![usize::MAX; n];
        let mut width: Option<Vec<usize>> = None;

        loop {
            let mut requested = vec![0usize; n];
            let mut weight = vec![0u64; n];
            let mut any_soft = false;

            for row in first..self.rows() {
                for (j, c) in display.iter().enumerate() {
                    let cell = &self.cells[row * self.n_columns + c];
                    any_soft |= matches!(&cell.data, CellData::StrvWrapped(l) if !l.is_empty());
                    let (_, w) =
                        self.requested_width(cell, width.as_ref().map_or(usize::MAX, |w| w[j]))?;
                    requested[j] = requested[j].max(w);
                    minimum[j] = minimum[j].max(cell.minimum_width);
                    maximum[j] = maximum[j].min(cell.maximum_width);
                    weight[j] += u64::from(cell.weight);
                }
            }

            let mut weight_sum: u64 = weight.iter().sum();
            let gaps = n - 1;
            let table_requested = gaps + requested.iter().sum::<usize>();
            let table_minimum = gaps + minimum.iter().sum::<usize>();
            // Wraps around where upstream's sum does: with a maximum in the last column, but not in the one before,
            // the table gets as narrow as the last column may be.
            let table_maximum = maximum.iter().fold(gaps, |sum, m| {
                if *m == usize::MAX {
                    *m
                } else {
                    sum.wrapping_add(*m)
                }
            });

            let to_pipe = || pager_have() || !isatty_safe(sd_basic::stdio::stdout().as_fd());
            let effective = if self.width != 0 && self.width != usize::MAX {
                self.width
            } else if self.width == 0 || ((width.is_some() || !any_soft) && to_pipe()) {
                table_requested
            } else {
                table_requested.min(columns() as usize)
            };
            let effective = effective.min(table_maximum).max(table_minimum);
            // What column j gets of the space that is left. In equal parts if nobody has a weight.
            let share = |extra: usize, weight_sum: u64, j: usize| {
                (extra as u64 * weight[j])
                    .checked_div(weight_sum)
                    .map_or(extra / (n - j), |s| s as usize)
            };

            let mut w = vec![usize::MAX; n];
            if effective >= table_requested {
                // Everybody gets what they asked for, and a share of the rest.
                let mut extra = effective - table_requested;
                for j in 0..n {
                    w[j] = (requested[j] + share(extra, weight_sum, j))
                        .min(maximum[j])
                        .max(minimum[j]);
                    extra = extra.saturating_sub(w[j].saturating_sub(requested[j]));
                    weight_sum -= weight[j];
                }
                return Ok(w);
            }

            // Everybody gets the minimum, and a share of the rest up to what they asked for.
            let mut extra = effective - table_minimum;
            let mut finalize = false;
            loop {
                let mut restart = false;
                for j in 0..n {
                    if w[j] != usize::MAX {
                        continue;
                    }
                    let mut assigned = minimum[j] + share(extra, weight_sum, j);
                    if assigned >= requested[j] {
                        assigned = requested[j];
                        restart = true;
                    } else if !finalize {
                        continue;
                    }
                    w[j] = assigned;
                    extra -= assigned - minimum[j];
                    weight_sum -= weight[j];
                    if restart && !finalize {
                        break;
                    }
                }
                if finalize {
                    break;
                }
                finalize = !restart;
            }
            // Cells that wrap may need less with the width they got, which takes a second pass.
            if !any_soft || width.is_some() {
                return Ok(w);
            }
            width = Some(w);
        }
    }

    pub fn format_to_string(&self) -> Result<String> {
        let display = self.display_columns();
        let width = self.column_widths(&display)?;
        let (colors, underlines) = (colors_enabled(), underline_enabled());
        let mut out = String::new();

        for row in self.sorted_rows().into_iter().skip(!self.header as usize) {
            let mut n_subline = 0;
            loop {
                let mut more_sublines = false;
                let mut gap_color = "";
                let mut gap_underline = None;

                for (j, c) in display.iter().enumerate() {
                    let cell = &self.cells[row + c];
                    let formatted = if colors {
                        self.format(cell, false, width[j])?
                    } else {
                        self.format_strip_ansi(cell, false, width[j])?
                    };
                    let (line, more) = string_extract_line(&formatted, n_subline);
                    let mut lines_truncated = false;
                    if more {
                        if self.cell_height_max == usize::MAX
                            || n_subline + 1 < self.cell_height_max
                        {
                            more_sublines = true;
                        } else {
                            lines_truncated = true;
                        }
                    }

                    let mut field = line.to_string();
                    let mut l = utf8_console_width(&field).unwrap_or(usize::MAX);
                    if l > width[j] {
                        let percent = if lines_truncated {
                            100
                        } else {
                            cell.ellipsize_percent as usize
                        };
                        field = ellipsize(&field, width[j], percent).ok_or(Errno::ENOMEM)?;
                    } else {
                        if lines_truncated {
                            field += glyph(Glyph::Ellipsis);
                            field = ellipsize(&field, width[j], 100).ok_or(Errno::ENOMEM)?;
                            l = utf8_console_width(&field).unwrap_or(usize::MAX);
                        }
                        if l < width[j] {
                            field = align_string(
                                &field,
                                cell.url.as_deref(),
                                width[j],
                                cell.align_percent,
                            );
                            if j == display.len() - 1
                                && (!colors || cell.color_sequence().is_none())
                                && (!underlines
                                    || cell.underline_sequence(cell.underline).is_none())
                                && (!urlify_enabled() || cell.url.is_none())
                            {
                                field.truncate(
                                    field.trim_end_matches([' ', '\t', '\n', '\r']).len(),
                                );
                            }
                        }
                    }
                    if l >= width[j]
                        && let Some(url) = &cell.url
                    {
                        field = terminal_urlify(url, &field);
                    }

                    if j > 0 {
                        let color = if colors { gap_color } else { "" };
                        let underline = gap_underline.filter(|_| underlines).unwrap_or("");
                        let reset = if color.is_empty() && underline.is_empty() {
                            ""
                        } else {
                            ANSI_NORMAL
                        };
                        let _ = write!(out, "{color}{underline} {reset}");
                    }

                    let color = cell.color_sequence().filter(|_| colors);
                    let underline = cell
                        .underline_sequence(cell.underline)
                        .filter(|_| underlines);
                    let ansi = colors && matches!(cell.data, CellData::StringWithAnsi(_));
                    out.push_str(color.unwrap_or(""));
                    out.push_str(underline.unwrap_or(""));
                    out.push_str(&field);
                    if color.is_some() || underline.is_some() || ansi {
                        out.push_str(ANSI_NORMAL);
                    }

                    gap_color = cell.rgap_color;
                    gap_underline = cell.underline_sequence(cell.rgap_underline);
                }

                out.push('\n');
                n_subline += 1;
                if !more_sublines {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// `flush` also means that output which could not be written is an error, `table_print_full()`.
    pub fn print_full(&self, flush: bool) -> Result {
        let s = self.format_to_string()?;
        let mut stdout = sd_basic::stdio::stdout();
        let r = stdout.write_all(s.as_bytes());
        if !flush {
            return Ok(());
        }
        r.and_then(|()| stdout.flush())
            .map_err(|e| sd_basic::errno::errno_of(&e))
    }

    pub fn print(&self) -> Result {
        self.print_full(false)
    }

    pub fn print_or_warn(&self) -> Result {
        self.print()
            .map_err(|e| log_error_errno!(e, "Failed to print table"))
    }

    fn json_field_name(&self, index: usize, cell: &Cell) -> String {
        if let Some(Some(name)) = self.json_fields.get(index) {
            return name.clone();
        }
        match &cell.data {
            CellData::Header(s) | CellData::Field(s) => table_mangle_to_json_field_name(s),
            _ => table_mangle_to_json_field_name(
                &self
                    .format_strip_ansi(cell, true, usize::MAX)
                    .unwrap_or_default(),
            ),
        }
    }

    pub fn to_json(&self) -> Value {
        if self.vertical {
            let mut o = Map::new();
            for (i, row) in self.cells.chunks(2).enumerate().skip(1) {
                o.insert(self.json_field_name(i - 1, &row[0]), row[1].data.to_json());
            }
            return o.into();
        }

        let display = self.display_columns();
        let names: Vec<String> = display
            .iter()
            .map(|c| self.json_field_name(*c, &self.cells[*c]))
            .collect();
        let row = |start: usize| -> Value {
            let mut o = Map::new();
            for (name, c) in names.iter().zip(&display) {
                o.insert(name.clone(), self.cells[start + c].data.to_json());
            }
            o.into()
        };
        self.sorted_rows()
            .into_iter()
            .skip(1)
            .map(row)
            .collect::<Vec<_>>()
            .into()
    }

    /// Prints the table, or JSON if the flags ask for it.
    pub fn print_json(&self, flags: FormatFlags) -> Result {
        if !flags.enabled() {
            return self.print_full(true);
        }
        let mut stdout = sd_basic::stdio::stdout();
        json::dump(Some(&self.to_json()), flags, &mut stdout)?;
        stdout.flush().map_err(|e| sd_basic::errno::errno_of(&e))
    }

    pub fn print_with_pager(
        &mut self,
        flags: FormatFlags,
        pager: PagerFlags,
        show_header: bool,
    ) -> Result {
        if flags.intersects(FormatFlags::OFF | FormatFlags::PRETTY | FormatFlags::PRETTY_AUTO) {
            pager_open(pager);
        }
        let saved = std::mem::replace(&mut self.header, show_header);
        let r = self.print_json(flags);
        self.header = saved;
        r.map_err(|e| log_error_errno!(e, "Failed to print table"))
    }
}

/// Gives a column the same width in all of the tables.
pub fn table_sync_all_column_widths(column: usize, tables: Vec<&mut Table>) -> Result {
    let mut width = 0;
    for t in &tables {
        for cell in t.cells.iter().skip(column).step_by(t.n_columns) {
            let (w, _) = t
                .requested_width(cell, usize::MAX)
                .map_err(|e| log_error_errno!(e, "Failed to query table column width"))?;
            width = width.max(w);
        }
    }
    for t in tables {
        let n = t.n_columns;
        for cell in t.cells.iter_mut().skip(column).step_by(n) {
            cell.minimum_width = width;
        }
    }
    Ok(())
}

/// Spaces and symbols turn into "_", and words start with a lowercase letter
/// unless they look like they are all uppercase.
pub fn table_mangle_to_json_field_name(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::new();
    let mut new_word = true;
    for (i, c) in b.iter().enumerate() {
        if !c.is_ascii_alphanumeric() {
            out.push('_');
            new_word = true;
            continue;
        }
        let next_is_upper = b.get(i + 1).is_some_and(u8::is_ascii_uppercase);
        out.push(if new_word && !next_is_upper {
            c.to_ascii_lowercase()
        } else {
            *c
        } as char);
        new_word = false;
    }
    out
}

#[cfg(test)]
#[path = "tests/format_table.rs"]
mod tests;
