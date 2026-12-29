//! What is shown of the partitions, and progress information.

use super::types::*;
use crate::arguments::arg;
use sd_basic::ansi_color::{ansi_green, ansi_grey, ansi_highlight, ansi_normal, ansi_yellow};
use sd_basic::format_util::format_bytes;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::gpt::{gpt_partition_type_uuid_to_string, gpt_partition_type_uuid_to_string_harder};
use sd_basic::hexdecoct::hexmem;
use sd_basic::log::{LOG_DEBUG, log_get_max_level};
use sd_basic::path_util::path_extract_filename;
use sd_basic::sd_daemon::sd_notify;
use sd_basic::terminal_util::columns;
use sd_basic::utf8::utf8_console_width;
use sd_basic::{Errno, Result, log_debug_errno, log_info};
use sd_dissect::fdisk_util::fdisk_partname;
use sd_shared::format_table::{Cell, CellData, Table};
use sd_shared::log_error_synthetic;
use sd_varlink::json::Value;
use std::fmt::Write as _;
use std::io::Write as _;

const ROOTHASH_COL: usize = 14;
const DROPIN_FILES_COL: usize = 15;
const SPLIT_PATH_COL: usize = 16;

fn format_size_change(from: u64, to: u64) -> Option<String> {
    let arrow = glyph(Glyph::ArrowRight);
    match (from, to) {
        (u64::MAX, u64::MAX) => None,
        (u64::MAX, to) => Some(format!("{arrow} {}", format_bytes(to))),
        (from, to) if from == to || to == u64::MAX => Some(format_bytes(from)),
        (from, to) => Some(format!(
            "{} {arrow} {}",
            format_bytes(from),
            format_bytes(to)
        )),
    }
}

impl Partition {
    /// `partition_label()`
    pub fn label(&self) -> Option<&str> {
        self.new_label
            .as_deref()
            .or(self.current_label.as_deref())
            .or_else(|| gpt_partition_type_uuid_to_string(self.type_.uuid))
    }

    /// The label of the LUKS superblock. It gets a prefix unless configured, so that the links in
    /// /dev/disk/by-label/ to the volume and to the file system in it do not clash.
    pub fn volume_label(&self) -> Result<String> {
        if let Some(label) = &self.new_volume_label {
            return Ok(label.clone());
        }
        let Some(e) = self.label() else {
            return Err(log_error_synthetic!(
                Errno::ENODATA,
                "Partition has no label, cannot generate volume label."
            ));
        };
        let j = format!("luks-{e}");
        // GPT labels are limited in UTF-16 code units, so with multibyte characters one might not
        // fit into the superblock.
        if j.len() > LUKS2_LABEL_MAX {
            return Err(log_error_synthetic!(
                Errno::ENAMETOOLONG,
                "Volume label '{j}' derived from partition label exceeds LUKS2 limit of {LUKS2_LABEL_MAX} bytes, please set VolumeLabel= explicitly."
            ));
        }
        Ok(j)
    }

    /// Tries really hard to find a suitable description for this partition.
    pub fn partition_hint(&self, node: &str) -> Result<String> {
        if let Some(path) = &self.definition_path {
            return path_extract_filename(path);
        }
        if let Some(label) = self.label().filter(|l| !l.is_empty()) {
            return Ok(label.to_owned());
        }
        if self.partno != u64::MAX {
            return fdisk_partname(node, self.partno as usize + 1);
        }
        let id = if self.new_uuid_is_set {
            self.new_uuid
        } else if !self.current_uuid.is_null() {
            self.current_uuid
        } else {
            self.type_.uuid
        };
        Ok(id.to_uuid_string())
    }
}

fn optional(s: Option<String>) -> Cell {
    Cell::opt_string(s)
}

/// `u64::MAX` is no number for the table either.
fn number(v: u64) -> Cell {
    Cell::new(CellData::Uint(v))
}

impl Context {
    /// Sends progress information, via sd_notify() and via Varlink if the client asked for it.
    pub fn context_notify(&self, phase: ProgressPhase, object: Option<&str>, percent: Option<u32>) {
        let mut n = format!("STATUS=Phase {phase}\nX_SYSTEMD_PHASE={phase}");
        if let Some(percent) = percent {
            let _ = write!(n, "\nX_SYSTEMD_PHASE_PROGRESS={percent}");
        }
        if let Err(e) = sd_notify(false, &n) {
            log_debug_errno!(
                e,
                "Failed to send sd_notify() progress notification, ignoring"
            );
        }

        if let Some(link) = &self.link {
            let mut parameters = sd_basic::json::Map::new();
            // Varlink has no dashes in the names of enums.
            parameters.insert("phase".into(), phase.as_str().replace('-', "_").into());
            if let Some(object) = object.filter(|o| !o.is_empty()) {
                parameters.insert("object".into(), object.into());
            }
            if let Some(percent) = percent {
                parameters.insert("progress".into(), percent.into());
            }
            if let Err(e) = link.notify(Value::from(parameters)) {
                log_debug_errno!(
                    e,
                    "Failed to send varlink notify progress notification, ignoring"
                );
            }
            if let Err(e) = link.flush() {
                log_debug_errno!(
                    e,
                    "Failed to flush varlink notify progress notification, ignoring"
                );
            }
        }
    }

    fn partition_row(&self, id: PartitionId, last: bool, sums: (u64, u64)) -> Vec<Cell> {
        let p = &self.partitions[id];
        let label = p.label().filter(|l| !l.is_empty());
        let partname = (p.partno != u64::MAX)
            .then(|| fdisk_partname(self.node(), p.partno as usize + 1).ok())
            .flatten();
        let activity = if p.current_size == u64::MAX {
            "create"
        } else if p.current_size != p.new_size {
            "resize"
        } else {
            "unchanged"
        };
        let or_zero = |v: u64| if v == u64::MAX { 0 } else { v };
        let dash = |s: Option<&str>, color: &'static str| match s {
            Some(s) => Cell::string(s),
            None => Cell::string("-").color(color),
        };
        // Those above the sums are underlined.
        let change = |from, to, sum: u64| {
            let cell = optional(format_size_change(from, to));
            if last && sum > 0 {
                cell.underline()
            } else {
                cell
            }
        };

        vec![
            Cell::string(gpt_partition_type_uuid_to_string_harder(p.type_.uuid)),
            dash(label, ansi_grey()),
            Cell::new(CellData::Uuid(if p.new_uuid_is_set {
                p.new_uuid
            } else {
                p.current_uuid
            })),
            number(p.partno),
            match &p.definition_path {
                Some(path) => Cell::new(CellData::PathBasename(path.clone())),
                None => Cell::empty().color(ansi_grey()),
            },
            dash(partname.as_deref(), ansi_highlight()),
            number(p.offset),
            number(or_zero(p.current_size)),
            number(p.new_size),
            change(p.current_size, p.new_size, sums.0),
            number(or_zero(p.current_padding)),
            number(p.new_padding),
            change(p.current_padding, p.new_padding, sums.1),
            Cell::string(activity),
            optional(self.partition_roothash(id)),
            Cell::strv(p.drop_in_files.iter().cloned()),
            Cell::string(
                p.split_path
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("-"),
            ),
        ]
    }

    /// The root hash of the verity set the partition belongs to, once it is known.
    fn partition_roothash(&self, id: PartitionId) -> Option<String> {
        let p = &self.partitions[id];
        let hp = match p.verity {
            VerityMode::Off => return None,
            VerityMode::Hash => id,
            _ => p.siblings[VerityMode::Hash as usize]?,
        };
        let roothash = &self.partitions[hp].roothash;
        Some(if roothash.is_empty() {
            "TBD".into()
        } else {
            hexmem(roothash)
        })
    }

    fn context_dump_partitions(&self) -> Result {
        let json = arg().json_format_flags.enabled();
        if self.order.is_empty() && !json {
            log_info!("Empty partition table.");
            return Ok(());
        }

        let mut t = Table::new(&[
            "type",
            "label",
            "uuid",
            "part",
            "file",
            "node",
            "offset",
            "old size",
            "raw size",
            "size",
            "old padding",
            "raw padding",
            "padding",
            "activity",
            "roothash",
            "drop-in files",
            "split path",
        ]);
        // Names that JSON output had before they were made automatically.
        t.set_json_field_name(3, "partno");
        t.set_json_field_name(DROPIN_FILES_COL, "drop-in_files");

        if log_get_max_level() < LOG_DEBUG {
            let columns: &[usize] = if json {
                &[
                    0,
                    1,
                    2,
                    3,
                    4,
                    5,
                    6,
                    7,
                    8,
                    10,
                    11,
                    13,
                    ROOTHASH_COL,
                    DROPIN_FILES_COL,
                    SPLIT_PATH_COL,
                ]
            } else {
                &[
                    0,
                    1,
                    2,
                    3,
                    4,
                    8,
                    9,
                    12,
                    ROOTHASH_COL,
                    DROPIN_FILES_COL,
                    SPLIT_PATH_COL,
                ]
            };
            t.set_display(columns);
        }
        for column in [3, 6, 7, 8, 9, 11, 12] {
            t.set_align_percent(column, 100);
        }

        let shown: Vec<_> = self
            .order
            .iter()
            .copied()
            .filter(|&id| !self.partitions[id].dropped)
            .collect();
        let (mut sum_size, mut sum_padding) = (0u64, 0u64);
        for &id in &shown {
            let p = &self.partitions[id];
            if p.new_size != u64::MAX {
                sum_size += p.new_size;
            }
            if p.new_padding != u64::MAX {
                sum_padding += p.new_padding;
            }
            let last = Some(&id) == shown.last();
            t.add_many(self.partition_row(id, last, (sum_size, sum_padding)));
        }

        if !json && (sum_padding > 0 || sum_size > 0) {
            let sigma = glyph(Glyph::Sigma);
            t.add_many((0..=SPLIT_PATH_COL).map(|column| match column {
                9 => Cell::string(format!("{sigma} = {}", format_bytes(sum_size))),
                12 => Cell::string(format!("{sigma} = {}", format_bytes(sum_padding))),
                _ => Cell::empty(),
            }));
        }

        let any = |f: fn(&Partition) -> bool| shown.iter().any(|&id| f(&self.partitions[id]));
        if !any(|p| p.verity != VerityMode::Off) {
            t.hide_column_from_display(&[ROOTHASH_COL]);
        }
        if !any(|p| !p.drop_in_files.is_empty()) {
            t.hide_column_from_display(&[DROPIN_FILES_COL]);
        }
        if !any(|p| p.split_path.as_deref().is_some_and(|s| !s.is_empty())) {
            t.hide_column_from_display(&[SPLIT_PATH_COL]);
        }

        t.print_with_pager(arg().json_format_flags, arg().pager_flags, arg().legend)
    }

    /// Draws the disk, and below it which partition is where. Nothing is told apart that is
    /// narrower than a character cell.
    fn context_dump_partition_bar(&self) -> String {
        // The leftmost and rightmost character cells are not used.
        let c = columns().max(2) as usize - 2;
        let mut bar: Vec<Option<PartitionId>> = vec![None; c];
        let mut starts = Vec::new();
        let shown: Vec<_> = self
            .order
            .iter()
            .copied()
            .filter(|&id| !self.partitions[id].dropped)
            .collect();
        for &id in &shown {
            let p = &self.partitions[id];
            let cell = |at: u64| (u128::from(at) * c as u128 / u128::from(self.total)) as usize;
            let (x, y) = (cell(p.offset), cell(p.offset + p.new_size));
            bar[x..y.max(x)].fill(Some(id));
            starts.push(x);
        }

        let mut out = String::from(" ");
        let mut last = None;
        let mut z = false;
        for &cell in &bar {
            if cell.is_some() {
                z ^= last != cell;
                out += if z { ansi_green() } else { ansi_yellow() };
                out += glyph(Glyph::DarkShade);
            } else {
                out += ansi_normal();
                out += glyph(Glyph::LightShade);
            }
            last = cell;
        }
        out += ansi_normal();
        out.push('\n');

        // The last partition is described in the first line, so that no line crosses another one.
        for i in 0..starts.len() {
            let mut line: Vec<Option<String>> = vec![None; c];
            for (j, (&id, &start)) in shown.iter().zip(&starts).enumerate() {
                let Some(place) = line.get_mut(start) else {
                    continue;
                };
                let row = starts.len() - (j + 1);
                if i < row {
                    // A final corner to the right becomes a branch.
                    let branch = place
                        .as_deref()
                        .and_then(|l| l.strip_prefix(glyph(Glyph::TreeRight)))
                        .map(|rest| format!("{}{rest}", glyph(Glyph::TreeBranch)));
                    *place = Some(branch.unwrap_or_else(|| glyph(Glyph::TreeVertical).into()));
                } else if i == row {
                    let hint = self.partitions[id].partition_hint(self.node());
                    let corner = if place.as_deref() == Some(glyph(Glyph::TreeVertical)) {
                        glyph(Glyph::TreeBranch)
                    } else {
                        glyph(Glyph::TreeRight)
                    };
                    *place = Some(format!("{corner} {}", hint.as_deref().unwrap_or("n/a")));
                }
            }

            out.push(' ');
            let mut j = 0;
            while j < c {
                match &line[j] {
                    Some(l) => {
                        out += l;
                        j += utf8_console_width(l).unwrap_or(1).max(1);
                    }
                    None => {
                        out.push(' ');
                        j += 1;
                    }
                }
            }
            out.push('\n');
        }
        out
    }

    fn context_has_roothash(&self) -> bool {
        self.iter().any(|p| !p.roothash.is_empty())
    }

    /// Called before and after the operations. JSON is only printed after them, so that it can
    /// include the root hashes, other output again only if there are any.
    pub fn context_dump(&self, late: bool) -> Result {
        let json = arg().json_format_flags.enabled();
        if json {
            if !late {
                return Ok(());
            }
        } else if arg().pretty == Some(false) || (late && !self.context_has_roothash()) {
            return Ok(());
        }

        self.context_dump_partitions()?;

        let mut stdout = sd_basic::stdio::stdout();
        if !json && !late {
            let _ = write!(stdout, "\n{}\n", self.context_dump_partition_bar());
        }
        let _ = stdout.flush();
        Ok(())
    }

    pub fn context_changed(&self) -> bool {
        self.iter()
            .filter(|p| !p.dropped)
            .any(|p| p.allocated_to_area.is_some() || p.new_size != p.current_size)
    }
}
