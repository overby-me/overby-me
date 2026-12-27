//! Finding out how large partitions get and where they go.

use super::types::*;
use sd_basic::gpt::{PartitionDesignator, partition_designator_is_verity_sig};
use sd_basic::mountpoint_util::fstype_is_ro;
use sd_basic::{Errno, Result, log_info, log_warning};
use sd_dissect::resize_fs::minimal_size_by_fs_name;
use sd_shared::log_error_synthetic;

/// Calculates the size of a dm-verity hash partition's contents, after
/// <https://docs.kernel.org/admin-guide/device-mapper/verity.html#hash-tree> and verity_hash.c of
/// cryptsetup.
pub fn calculate_verity_hash_size(
    data_bytes: u64,
    hash_block_size: u64,
    data_block_size: u64,
) -> Result<u64> {
    let data_blocks = data_bytes.div_ceil(data_block_size);
    if data_blocks > u64::MAX / data_block_size {
        return Err(Errno::EOVERFLOW);
    }

    let hashes_per_hash_block = hash_block_size / sd_basic::sha256::SHA256_DIGEST_SIZE as u64;

    // The root of the tree and the superblock
    let mut hash_blocks: u64 = 2;

    // Through the levels of the tree, bottom up. The hashes of one level are the blocks from which
    // the next one is built.
    let mut remaining_blocks = data_blocks;
    while remaining_blocks > hashes_per_hash_block {
        let hash_blocks_for_level = remaining_blocks.div_ceil(hashes_per_hash_block);
        hash_blocks = hash_blocks
            .checked_add(hash_blocks_for_level)
            .ok_or(Errno::EOVERFLOW)?;
        remaining_blocks = hash_blocks_for_level;
    }

    hash_blocks
        .checked_mul(hash_block_size)
        .ok_or(Errno::EOVERFLOW)
}

/// `scale_by_weight()`
pub fn scale_by_weight(value: u64, mut weight: u64, mut weight_sum: u64) -> u64 {
    assert!(weight_sum >= weight, "a weight is part of the sum");
    loop {
        if weight == 0 {
            return 0;
        }
        if weight == weight_sum {
            return value;
        }
        if value <= u64::MAX / weight {
            return value * weight / weight_sum;
        }

        // Rescale so that the calculation does not overflow. The sum of the results for all weights
        // must not exceed the value, and no result the ideal one: hence one is rounded up and the
        // other one down.
        weight_sum = weight_sum.div_ceil(2);
        weight /= 2;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GrowPartitionPhase {
    /// Do not touch foreign partitions, i.e. those we don't manage.
    Foreign,
    /// Charge partitions which need more, according to constraints, than their weight-based share.
    Overcharge,
    /// Charge partitions which need less, according to constraints, than their weight-based share.
    Undercharge,
    /// Distribute what remains among the remaining partitions, according to the weights.
    Distribute,
}

/// `charge_weight()`
fn charge_weight(total: u64, amount: u64) -> u64 {
    assert!(amount <= total, "a weight is part of the sum");
    total - amount
}

impl Context {
    pub fn context_free_free_areas(&mut self) {
        self.areas.clear();
        self.free_areas.clear();
    }

    pub fn context_add_free_area(&mut self, size: u64, after: Option<PartitionId>) {
        let id = self.areas.len();
        self.areas.push(FreeArea {
            after,
            size,
            allocated: 0,
        });
        self.free_areas.push(id);
        if let Some(after) = after {
            self.partitions[after].padding_area = Some(id);
        }
    }

    fn partition_drop_or_foreignize(&mut self, id: Option<PartitionId>) {
        let Some(id) = id else { return };
        let p = &mut self.partitions[id];
        if p.dropped || p.is_foreign() {
            return;
        }

        if p.exists() {
            log_info!(
                "Can't grow existing partition {} of priority {}, ignoring.",
                p.current_label
                    .as_deref()
                    .or(p.new_label.as_deref())
                    .unwrap_or("n/a"),
                p.priority
            );
            // Handle the partition as foreign. Do not set the dropped flag.
            self.partition_foreignize(id);
        } else {
            log_info!(
                "Can't fit partition {} of priority {}, dropping.",
                p.definition(),
                p.priority
            );
            p.dropped = true;
            p.allocated_to_area = None;

            // If a supplement partition is dropped, we don't want to merge in its settings.
            if self.suppressed(id)
                && let Some(target) = self.partitions[id].supplement_for
            {
                self.partitions[target].suppressing_supplement = false;
            }
        }
    }

    pub fn context_drop_or_foreignize_one_priority(&mut self) -> bool {
        let priority = self
            .iter()
            .filter(|p| !p.dropped)
            .map(|p| p.priority)
            .fold(0, i32::max);

        // Refuse to drop partitions with 0 or negative priorities or partitions of priorities that
        // have at least one existing priority.
        if priority <= 0 {
            return false;
        }

        for id in self.ids() {
            if self.partitions[id].priority < priority {
                continue;
            }
            self.partition_drop_or_foreignize(Some(id));

            // All verity siblings have the same priority, so it's safe to drop them here as well.
            for mode in &VerityMode::ALL[1..] {
                self.partition_drop_or_foreignize(self.partitions[id].siblings[*mode as usize]);
            }
        }
        true
    }

    pub fn partition_fs_sector_size(&self, p: &Partition) -> u64 {
        let ss = if p.fs_sector_size != u64::MAX {
            p.fs_sector_size
        } else {
            self.default_fs_sector_size
        };
        // Never smaller than the physical sector size
        ss.max(self.sector_size)
    }

    fn partition_fstype_min_size(&self, p: &Partition) -> u64 {
        if matches!(
            p.type_.designator,
            Some(PartitionDesignator::Esp | PartitionDesignator::Xbootldr)
        ) && p.format.as_deref() == Some("vfat")
        {
            return if self.partition_fs_sector_size(p) >= 4096 {
                ESP_MIN_SIZE_4K
            } else {
                ESP_MIN_SIZE
            };
        }
        p.format
            .as_deref()
            .and_then(minimal_size_by_fs_name)
            .unwrap_or(u64::MAX)
    }

    /// The disk space we really need at minimum for this partition. That is the current size if it
    /// already exists, and at least 4K otherwise.
    pub fn partition_min_size(&self, id: PartitionId) -> u64 {
        let p = &self.partitions[id];
        if p.is_foreign() {
            // Don't allow changing the size of partitions not managed by us
            assert!(p.current_size != u64::MAX, "foreign partitions exist");
            return p.current_size;
        }
        if p.type_
            .designator
            .is_some_and(partition_designator_is_verity_sig)
        {
            return VERITY_SIG_SIZE;
        }

        let mut sz = if p.current_size != u64::MAX {
            p.current_size
        } else {
            HARD_MIN_SIZE
        };

        if !p.exists() {
            let mut d: u64 = 0;
            let mut add = |size: u64| d = d.saturating_add(size);
            if p.encrypt != EncryptMode::Off {
                add(round_up_size(LUKS2_METADATA_KEEP_FREE, self.grain_size));
            }
            if p.copy_blocks_size != u64::MAX {
                add(round_up_size(p.copy_blocks_size, self.grain_size));
            } else if let Some(replaced) = &p.btrfs_replaced {
                add(round_up_size(replaced.source_size, self.grain_size));
            } else if p.format.is_some() || p.encrypt != EncryptMode::Off {
                // If we shall synthesize a file system, take its minimal size into account, assumed
                // to be 4K if not known.
                let f = self.partition_fstype_min_size(p);
                add(if f == u64::MAX {
                    self.grain_size
                } else {
                    round_up_size(f, self.grain_size)
                });
            }
            sz = sz.max(d);
        }

        let mut min_size = p.size_min;
        if let Some(s) = self.supplement_of(p)
            && (min_size == u64::MAX || s.size_min > min_size)
        {
            min_size = s.size_min;
        }

        // Not for read-only file systems, since they couldn't take possession of the extra space.
        if min_size == u64::MAX {
            let read_only =
                p.format.as_deref().is_some_and(fstype_is_ro) || p.verity != VerityMode::Off;
            min_size = if read_only { 1 } else { DEFAULT_MIN_SIZE };
        }

        round_up_size(min_size, self.grain_size).max(sz)
    }

    /// How large the partition may become at most: generally the configured maximum size, but we
    /// never want to shrink partitions.
    pub fn partition_max_size(&self, id: PartitionId) -> u64 {
        let p = &self.partitions[id];
        if p.is_foreign() {
            assert!(p.current_size != u64::MAX, "foreign partitions exist");
            return p.current_size;
        }
        if p.type_
            .designator
            .is_some_and(partition_designator_is_verity_sig)
        {
            return VERITY_SIG_SIZE;
        }

        let override_max = self
            .supplement_of(p)
            .map_or(p.size_max, |s| p.size_max.min(s.size_max));
        if override_max == u64::MAX {
            return u64::MAX;
        }

        let mut sm = round_down_size(override_max, self.grain_size);
        if p.current_size != u64::MAX {
            sm = sm.max(p.current_size);
        }
        sm.max(self.partition_min_size(id))
    }

    fn partition_min_padding(&self, p: &Partition) -> u64 {
        let override_min = self
            .supplement_of(p)
            .map_or(p.padding_min, |s| p.padding_min.max(s.padding_min));
        if override_min != u64::MAX {
            override_min
        } else {
            0
        }
    }

    fn partition_max_padding(&self, p: &Partition) -> u64 {
        self.supplement_of(p)
            .map_or(p.padding_max, |s| p.padding_max.min(s.padding_max))
    }

    /// The disk space for this partition plus any free space coming after it: the configured
    /// padding, and what is needed to align the next partition to the grain again.
    pub fn partition_min_size_with_padding(&self, id: PartitionId) -> u64 {
        let p = &self.partitions[id];
        // Sizes near the end of the range are refused later on, when they are added up.
        let sz = self
            .partition_min_size(id)
            .saturating_add(self.partition_min_padding(p));
        if p.exists() {
            assert!(p.offset != u64::MAX, "existing partitions have a place");
            return round_up_size(p.offset.saturating_add(sz), self.grain_size) - p.offset;
        }
        // We'll place it aligned, hence only the size has to be rounded up.
        round_up_size(sz, self.grain_size)
    }

    fn free_area_available(a: &FreeArea) -> u64 {
        assert!(a.allocated <= a.size, "only what fits gets allocated");
        a.size - a.allocated
    }

    fn free_area_current_end(&self, a: &FreeArea) -> u64 {
        let Some(after) = a.after else {
            return Self::free_area_available(a);
        };
        let after = &self.partitions[after];
        assert!(
            after.offset != u64::MAX && after.current_size != u64::MAX,
            "free areas are behind existing partitions"
        );
        round_up_size(after.offset + after.current_size, self.grain_size)
            + Self::free_area_available(a)
    }

    fn free_area_min_end(&self, a: &FreeArea) -> u64 {
        let Some(after) = a.after else {
            return 0;
        };
        let offset = self.partitions[after].offset;
        assert!(
            offset != u64::MAX,
            "free areas are behind existing partitions"
        );
        round_up_size(
            offset.saturating_add(self.partition_min_size_with_padding(after)),
            self.grain_size,
        )
    }

    /// Takes into account that the required size and padding of the preceding partition is
    /// honoured, unlike `free_area_available()`.
    fn free_area_available_for_new_partitions(&self, a: &FreeArea) -> u64 {
        self.free_area_current_end(a)
            .saturating_sub(self.free_area_min_end(a))
    }

    /// Subtracts the amount from the total, rounded up to a multiple of the grain if there's room.
    fn charge_size(&self, total: u64, amount: u64) -> u64 {
        assert!(amount <= total, "partitions get no more than there is");
        total.saturating_sub(round_up_size(amount, self.grain_size))
    }

    /// Returns whether everything fits, and the size of the largest free area.
    pub fn context_allocate_partitions(&mut self) -> (bool, u64) {
        // This may be called several times.
        for a in &mut self.areas {
            a.allocated = 0;
        }

        // Smallest first
        let mut free_areas = std::mem::take(&mut self.free_areas);
        free_areas.sort_by_key(|&i| self.free_area_available_for_new_partitions(&self.areas[i]));
        self.free_areas = free_areas;

        let largest_free_area = self.free_areas.last().map_or(0, |&i| {
            self.free_area_available_for_new_partitions(&self.areas[i])
        });

        // Check that each existing partition can fit its area.
        for &i in &self.free_areas {
            let a = &self.areas[i];
            if self.free_area_current_end(a) < self.free_area_min_end(a) {
                return (false, largest_free_area);
            }
        }

        // A simple first-fit algorithm.
        for id in self.ids() {
            let p = &self.partitions[id];
            if p.dropped || p.is_foreign() || self.suppressed(id) {
                continue;
            }

            let required = self.partition_min_size_with_padding(id);

            // For existing partitions, we should verify that they'll actually fit.
            if p.exists() {
                if p.current_size + p.current_padding < required {
                    return (false, largest_free_area); // We won't be able to grow to the required min size!
                }
                continue;
            }

            let Some(a) =
                self.free_areas.iter().copied().find(|&i| {
                    self.free_area_available_for_new_partitions(&self.areas[i]) >= required
                })
            else {
                return (false, largest_free_area);
            };

            self.partitions[id].allocated_to_area = Some(a);
            self.areas[a].allocated += required;
        }
        (true, largest_free_area)
    }

    /// After plain `context_allocate_partitions()` failed: tries all combinations of un-suppressing
    /// supplement partitions, those that create the fewest first, until one works.
    pub fn context_unmerge_and_allocate_partitions(&mut self) -> bool {
        for id in self.ids() {
            if !self.partitions[id].suppressing_supplement {
                continue;
            }
            self.partitions[id].suppressing_supplement = false;
            if self.context_allocate_partitions().0 {
                return true;
            }
            self.partitions[id].suppressing_supplement = true;
        }

        // So we have to un-suppress at least two partitions, which can be done recursively.
        for id in self.ids() {
            if !self.partitions[id].suppressing_supplement {
                continue;
            }
            self.partitions[id].suppressing_supplement = false;
            if self.context_unmerge_and_allocate_partitions() {
                return true;
            }
            self.partitions[id].suppressing_supplement = true;
        }
        false
    }

    fn partition_weight(&self, p: &Partition) -> u32 {
        self.supplement_of(p).unwrap_or(p).weight
    }

    fn partition_padding_weight(&self, p: &Partition) -> u32 {
        self.supplement_of(p).unwrap_or(p).padding_weight
    }

    /// Whether the partition is in the free area or right before it.
    fn partition_belongs_to(&self, id: PartitionId, a: FreeAreaId) -> bool {
        let p = &self.partitions[id];
        p.padding_area == Some(a) || p.allocated_to_area == Some(a)
    }

    fn context_sum_weights(&self, a: FreeAreaId) -> Result<u64> {
        let mut weight_sum: u64 = 0;
        for &id in &self.order {
            if !self.partition_belongs_to(id, a) {
                continue;
            }
            let p = &self.partitions[id];
            weight_sum = weight_sum
                .checked_add(self.partition_weight(p).into())
                .and_then(|w| w.checked_add(self.partition_padding_weight(p).into()))
                .ok_or_else(|| {
                    log_error_synthetic!(
                        Errno::EOVERFLOW,
                        "Combined weight of partition exceeds unsigned 64-bit range, refusing."
                    )
                })?;
        }
        Ok(weight_sum)
    }

    /// If a partition has a small weight but a high minimum size it should not get any additional
    /// room from the left-overs, and two partitions of the same weight should get the same space if
    /// possible, even if one has a smaller minimum size than the other.
    fn context_grow_partitions_phase(
        &mut self,
        a: FreeAreaId,
        phase: GrowPartitionPhase,
        span: &mut u64,
        weight_sum: &mut u64,
    ) -> bool {
        use GrowPartitionPhase as Phase;
        let mut try_again = false;

        for id in self.ids() {
            if !self.partition_belongs_to(id, a) {
                continue;
            }

            if self.partitions[id].new_size == u64::MAX {
                let p = &self.partitions[id];
                let weight = u64::from(self.partition_weight(p));

                // What it gets if everyone gets the weight-based share
                let share = scale_by_weight(*span, weight, *weight_sum);
                let rsz = self.partition_min_size(id);
                let xsz = self.partition_max_size(id);

                let new_size = match phase {
                    Phase::Foreign if p.is_foreign() => Some(p.current_size),
                    Phase::Overcharge if rsz > share => Some(rsz),
                    Phase::Undercharge if xsz < share => Some(xsz),
                    Phase::Distribute => {
                        Some(round_down_size(share, self.grain_size).clamp(rsz, xsz))
                    }
                    _ => None,
                };
                if let Some(new_size) = new_size {
                    // Take this partition out of all calculations and start again.
                    try_again |= matches!(phase, Phase::Overcharge | Phase::Undercharge);
                    self.partitions[id].new_size = new_size;
                    *span = self.charge_size(*span, new_size);
                    *weight_sum = charge_weight(*weight_sum, weight);
                }
            }

            if self.partitions[id].new_padding == u64::MAX {
                let p = &self.partitions[id];
                let padding_weight = u64::from(self.partition_padding_weight(p));

                let share = scale_by_weight(*span, padding_weight, *weight_sum);
                let rsz = self.partition_min_padding(p);
                let xsz = self.partition_max_padding(p);

                let new_padding = match phase {
                    Phase::Overcharge if rsz > share => Some(rsz),
                    Phase::Undercharge if xsz < share => Some(xsz),
                    Phase::Distribute => {
                        Some(round_down_size(share, self.grain_size).clamp(rsz, xsz))
                    }
                    _ => None,
                };
                if let Some(new_padding) = new_padding {
                    try_again |= matches!(phase, Phase::Overcharge | Phase::Undercharge);
                    self.partitions[id].new_padding = new_padding;
                    *span = self.charge_size(*span, new_padding);
                    *weight_sum = charge_weight(*weight_sum, padding_weight);
                }
            }
        }

        !try_again
    }

    fn context_grow_partition_one(&mut self, id: PartitionId, span: &mut u64) {
        let new_size = self.partitions[id].new_size;
        assert!(new_size != u64::MAX, "every partition has got its share");

        // Aligned, but without shrinking it or exceeding the maximum size
        let m = round_down_size(new_size + *span, self.grain_size)
            .max(new_size)
            .min(self.partition_max_size(id));

        *span = self.charge_size(*span, m - new_size);
        self.partitions[id].new_size = m;
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "upstream asserts the same, the numbers would be wrong otherwise"
    )]
    fn context_grow_partitions_on_free_area(&mut self, a: FreeAreaId) -> Result {
        let mut weight_sum = self.context_sum_weights(a)?;

        // The total area covered by this free area and the partition before it
        let mut span = self.areas[a].size;
        if let Some(after) = self.areas[a].after {
            let after = &self.partitions[after];
            assert!(
                after.offset != u64::MAX && after.current_size != u64::MAX,
                "free areas are behind existing partitions"
            );
            span +=
                round_up_size(after.offset + after.current_size, self.grain_size) - after.offset;
        }

        for phase in [
            GrowPartitionPhase::Foreign,
            GrowPartitionPhase::Overcharge,
            GrowPartitionPhase::Undercharge,
            GrowPartitionPhase::Distribute,
        ] {
            while !self.context_grow_partitions_phase(a, phase, &mut span, &mut weight_sum) {}
        }

        let members: Vec<_> = self
            .ids()
            .into_iter()
            .filter(|&id| self.partition_belongs_to(id, a))
            .collect();

        // Still some space left, because one partition had max_size < share and another had
        // min_size > share? Then donate it to whoever wants it.
        for &id in &members {
            if span == 0 {
                break;
            }
            self.context_grow_partition_one(id, &mut span);
        }

        // Partitions didn't want all the space? Then make it padding.
        if span > 0
            && let Some(&last) = members.last()
        {
            assert!(
                self.partitions[last].new_padding != u64::MAX,
                "every partition has got its share"
            );
            self.partitions[last].new_padding += round_down_size(span, self.grain_size);
        }
        Ok(())
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "upstream asserts the same, partitions without a size must not be written"
    )]
    pub fn context_grow_partitions(&mut self) -> Result {
        for a in self.free_areas.clone() {
            self.context_grow_partitions_on_free_area(a)?;
        }

        // Existing partitions that have no free space after them can't change size.
        for id in self.ids() {
            let p = &mut self.partitions[id];
            if p.dropped {
                continue;
            }
            if !p.exists() || p.padding_area.is_some() {
                // The algorithm above must have initialized this already
                assert!(
                    p.new_size != u64::MAX || !p.exists(),
                    "partitions with space behind them have got their share"
                );
                continue;
            }
            assert!(
                p.new_size == u64::MAX && p.new_padding == u64::MAX,
                "partitions without space behind them got no share"
            );
            p.new_size = p.current_size;
            p.new_padding = p.current_padding;
        }
        Ok(())
    }

    fn find_unused_partno(&self, type_: sd_basic::id128::Id128) -> u64 {
        let used = |partno: u64| self.iter().any(|p| p.partno == partno);

        // Keep new partitions after existing ones of the same type, as those are matched to
        // definitions in the order of the partition numbers.
        let after_same_type = self
            .iter()
            .filter(|p| p.exists() && p.partno != u64::MAX && p.type_.uuid == type_)
            .map(|p| p.partno + 1)
            .fold(0, u64::max);
        let nents = self.fdisk().get_npartitions() as u64;

        if let Some(partno) = (after_same_type..nents).find(|&partno| !used(partno)) {
            return partno;
        }
        let mut partno = 0;
        while used(partno) {
            partno += 1;
        }
        partno
    }

    pub fn context_place_partitions(&mut self) {
        for a in self.free_areas.clone() {
            let area = self.areas[a];
            let start = match area.after {
                Some(after) => {
                    let after = &self.partitions[after];
                    assert!(
                        after.offset != u64::MAX
                            && after.new_size != u64::MAX
                            && after.new_padding != u64::MAX,
                        "sizes are assigned before places"
                    );
                    after.offset + after.new_size + after.new_padding
                }
                None => self.start,
            };
            let mut start = round_up_size(start, self.grain_size);
            let mut left = area.size;

            for id in self.ids() {
                if self.partitions[id].allocated_to_area != Some(a) {
                    continue;
                }
                let partno = self.find_unused_partno(self.partitions[id].type_.uuid);
                let p = &mut self.partitions[id];
                p.offset = start;
                p.partno = partno;

                assert!(left >= p.new_size, "the area has room for its partitions");
                start += p.new_size;
                left -= p.new_size;

                assert!(left >= p.new_padding, "the area has room for the padding");
                start += p.new_padding;
                left -= p.new_padding;

                // Matters if the grain is larger than the default and a small partition like
                // verity-sig (16 KiB) precedes a larger one.
                let mut gap = round_up_size(start, self.grain_size) - start;
                if gap > left {
                    log_warning!(
                        "Not enough space left in free area to re-align partition start to grain size, \
                         next partition may start at an unaligned offset."
                    );
                    gap = 0;
                }
                start += gap;
                left -= gap;
            }
        }
    }
}
