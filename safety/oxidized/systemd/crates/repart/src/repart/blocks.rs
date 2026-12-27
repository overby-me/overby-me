//! `CopyBlocks=`: copying file systems on the block level.

use super::types::*;
use crate::arguments::arg;
use nix::unistd::{Whence, lseek};
use sd_basic::copy::{CopyFlags, copy_bytes_full};
use sd_basic::format_util::{FormatBytesFlag, format_bytes, format_bytes_full};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::gpt::partition_designator_is_verity_sig;
use sd_basic::time::{USEC_PER_MSEC, USEC_PER_SEC, Usec, format_timespan, now};
use sd_basic::{Errno, Result, log_error_errno, log_info};
use sd_shared::pretty_print::{clear_progress_bar, draw_progress_bar};
use std::os::fd::AsFd;

fn format_bytes_with_point(t: u64) -> String {
    let flags =
        FormatBytesFlag::USE_IEC | FormatBytesFlag::ALWAYS_POINT | FormatBytesFlag::TRAILING_B;
    format_bytes_full(t, flags).unwrap_or_default()
}

/// In bytes per second.
#[expect(
    clippy::cast_precision_loss,
    reason = "a number for a message, calculated as upstream does it"
)]
fn throughput(size: u64, time_spent: Usec) -> u64 {
    (size as f64 / time_spent as f64 * USEC_PER_SEC as f64) as u64
}

/// What happens in the callback while `copy_blocks_fd` is borrowed.
struct Progress {
    done: u64,
    size: u64,
    last_percent: Option<u32>,
    ratelimit: sd_basic::time::RateLimit,
    source: String,
    definition: String,
}

impl Progress {
    /// Returns the percentage if it is to be shown.
    #[expect(
        clippy::cast_precision_loss,
        reason = "a percentage for a progress bar, calculated as upstream does it"
    )]
    fn bytes(&mut self, n_bytes: u64, bps: Option<u64>) -> Option<u32> {
        self.done += n_bytes;
        let percent = if self.done >= self.size {
            100
        } else {
            (100.0 * self.done as f64 / self.size as f64) as u32
        };
        if Some(percent) == self.last_percent || !self.ratelimit.below() {
            return None;
        }

        let mut prefix = format!(
            "{} {} {} {}/{}",
            self.source,
            glyph(Glyph::ArrowRight),
            self.definition,
            format_bytes_with_point(self.done),
            format_bytes_with_point(self.size)
        );
        if let Some(bps) = bps {
            prefix += &format!(" {}/s", format_bytes_with_point(bps));
        }
        draw_progress_bar(Some(&prefix), percent.into());
        self.last_percent = Some(percent);
        Some(percent)
    }
}

impl Context {
    /// With `--join-signature=` only the signature partition is written.
    pub fn is_offline_signing(&self, p: &Partition) -> bool {
        !arg().verity_settings.is_empty()
            && p.type_
                .designator
                .is_some_and(partition_designator_is_verity_sig)
    }

    pub fn context_copy_blocks(&mut self) -> Result {
        for id in self.ids() {
            let p = &self.partitions[id];
            // Never copy over existing partitions
            if p.dropped || p.exists() || self.partition_defer(p) {
                continue;
            }
            if self.is_offline_signing(p) {
                return self.partition_format_verity_sig(id);
            }
            if p.copy_blocks_fd.is_none() {
                continue;
            }
            self.copy_blocks_one(id)?;
        }
        Ok(())
    }

    fn copy_blocks_one(&mut self, id: PartitionId) -> Result {
        self.context_notify(
            ProgressPhase::CopyingPartition,
            self.partitions[id].definition_path.as_deref(),
            None,
        );

        let p = &mut self.partitions[id];
        let encrypted = p.encrypt != EncryptMode::Off;
        if p.copy_blocks_size == u64::MAX {
            let extra = if encrypted {
                LUKS2_METADATA_KEEP_FREE
            } else {
                0
            };
            p.copy_blocks_size = p.new_size.saturating_sub(extra);
        }
        let new_size = p.new_size;
        let need_path = encrypted || p.siblings[VerityMode::Hash as usize].is_some();

        let start_timestamp = now(libc::CLOCK_MONOTONIC);
        let mut t = self.partition_target_prepare(id, new_size, need_path)?;
        if encrypted && t.is_block_device() {
            self.partition_encrypt(id, &mut t, false, true)?;
        }

        let p = &self.partitions[id];
        let fd = p.copy_blocks_fd.as_ref().ok_or(Errno::EBADF)?;
        let path = p.copy_blocks_path.as_deref().unwrap_or("n/a");
        let size = p.copy_blocks_size;
        if p.copy_blocks_offset == u64::MAX {
            log_info!(
                "Copying in '{path}' ({}) on block level into future partition {}.",
                format_bytes(size),
                p.partno
            );
        } else {
            log_info!(
                "Copying in '{path}' @ {} ({}) on block level into future partition {}.",
                p.copy_blocks_offset,
                format_bytes(size),
                p.partno
            );
            lseek(fd, p.copy_blocks_offset as i64, Whence::SeekSet).map_err(|e| {
                log_error_errno!(e, "Failed to seek to copy blocks offset in {path}")
            })?;
        }

        let mut progress = Progress {
            done: p.copy_blocks_done,
            size,
            last_percent: p.last_percent,
            ratelimit: p.progress_ratelimit,
            source: path.into(),
            definition: p.definition().into(),
        };
        // Not copy_file_range() directly: progress needs a size limit, but we want one big reflink if
        // possible. This tries to clone first, and falls back to copying in chunks.
        let r = copy_bytes_full(
            fd.as_fd(),
            self.target_fd(&t),
            size,
            CopyFlags::empty(),
            None,
            Some(&mut |n_bytes, bps| {
                if let Some(percent) = progress.bytes(n_bytes, bps) {
                    self.context_notify(
                        ProgressPhase::CopyingPartition,
                        p.definition_path.as_deref(),
                        Some(percent),
                    );
                }
                Ok(())
            }),
        );
        clear_progress_bar(None);
        r.map_err(|e| log_error_errno!(e, "Failed to copy in data from '{path}'"))?;
        log_info!("Copying in of '{path}' on block level completed.");

        let partno = p.partno;
        self.partitions[id].copy_blocks_done = progress.done;

        if encrypted && !t.is_block_device() {
            self.partition_encrypt(id, &mut t, true, true)?;
        }
        self.partition_target_sync(id, &t)?;

        let time_spent = now(libc::CLOCK_MONOTONIC).saturating_sub(start_timestamp);
        let span = format_timespan(time_spent, 0);
        // If it took less time the throughput is just noise.
        if time_spent > 250 * USEC_PER_MSEC {
            log_info!(
                "Block level copying and synchronization of partition {partno} complete in {span} ({}/s).",
                format_bytes(throughput(size, time_spent))
            );
        } else {
            log_info!(
                "Block level copying and synchronization of partition {partno} complete in {span}."
            );
        }

        self.format_verity_siblings(id, &mut t)
    }
}
