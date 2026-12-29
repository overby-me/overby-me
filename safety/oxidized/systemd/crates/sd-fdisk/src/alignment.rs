//! `alignment.c`: where partitions may begin and end, which depends on the device.

use sd_blkid::Topology;

const MIB: u64 = 1 << 20;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    Up,
    Down,
    Nearest,
}

/// Of a device. The first four and the grain are in bytes, the rest in sectors.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Metrics {
    pub sector_size: u64,
    phy_sector_size: u64,
    min_io_size: u64,
    alignment_offset: u64,
    /// What partitions are aligned to.
    pub grain: u64,
    /// The area for partitions.
    pub first_lba: u64,
    pub last_lba: u64,
    /// At least 1.
    pub total_sectors: u64,
}

impl Metrics {
    /// `fdisk_discover_topology()` and the like. The size is in bytes. `user_sector_size` is one that the device does not have, or 0.
    pub fn new(
        topology: Topology,
        device_sector_size: u64,
        size: u64,
        user_sector_size: u64,
    ) -> Self {
        let or = |value: u64, fallback: u64| if value == 0 { fallback } else { value };
        let mut phy_sector_size = topology.physical_sector_size;
        let mut min_io_size = topology.minimum_io_size;
        let mut io_size = or(topology.optimal_io_size, min_io_size);
        if io_size != 0 && phy_sector_size != 0 {
            // 32 MiB less one sector is what broken controllers say.
            let is_nonsense = io_size == 33_553_920 || !io_size.is_multiple_of(phy_sector_size);
            if is_nonsense {
                io_size = phy_sector_size;
            }
        }
        phy_sector_size = or(phy_sector_size, device_sector_size);
        min_io_size = or(min_io_size, device_sector_size);
        io_size = or(io_size, device_sector_size);

        let mut sector_size = device_sector_size;
        if user_sector_size != 0 {
            (sector_size, min_io_size, io_size) =
                (user_sector_size, user_sector_size, user_sector_size);
        }
        let mut m = Self {
            sector_size,
            phy_sector_size,
            min_io_size,
            alignment_offset: topology.alignment_offset,
            total_sectors: size / sector_size,
            ..Self::default()
        };

        // `topology_get_grain()`: 1 MiB if the device is not too small for that
        m.grain = io_size.max(MIB);
        if m.total_sectors <= m.grain.saturating_mul(4) / sector_size {
            m.grain = phy_sector_size;
        }

        // `topology_get_first_lba()`
        let has_topology = topology.optimal_io_size != 0
            || topology.alignment_offset != 0
            || !min_io_size.is_power_of_two();
        let first = match topology.alignment_offset {
            _ if !has_topology => MIB,
            0 => io_size.max(MIB),
            offset => offset,
        };
        m.first_lba = first / sector_size;
        if m.total_sectors <= m.first_lba.saturating_mul(4) {
            m.first_lba = phy_sector_size / sector_size;
        }
        m.last_lba = m.total_sectors.saturating_sub(1);
        m
    }

    /// The same, but for something that is aligned to sectors only.
    pub fn without_grain(self) -> Self {
        Self {
            grain: self.sector_size,
            ..self
        }
    }

    fn sectors_in_grain(&self) -> u64 {
        self.grain / self.sector_size
    }

    fn is_aligned(&self, lba: u64) -> bool {
        let granularity = self.phy_sector_size.max(self.min_io_size).max(self.grain);
        let offset = lba.wrapping_mul(self.sector_size) % granularity;
        (granularity - offset)
            .wrapping_add(self.alignment_offset)
            .is_multiple_of(granularity)
    }

    /// `fdisk_align_lba()`
    pub fn align(&self, lba: u64, direction: Direction) -> u64 {
        if self.is_aligned(lba) {
            return lba;
        }
        let sectors = self.sectors_in_grain().max(1);
        let round_down = |lba: u64| lba / sectors * sectors;
        let mut res = match direction {
            _ if lba < self.first_lba => self.first_lba,
            Direction::Up => round_down(lba.wrapping_add(sectors)),
            Direction::Down => round_down(lba),
            Direction::Nearest => round_down(lba.wrapping_add(sectors / 2)),
        };
        // Where physical sectors begin at an odd place, usually one logical sector before the start of the disk.
        if self.alignment_offset != 0
            && !self.is_aligned(res)
            && res > self.alignment_offset / self.sector_size
        {
            let granularity = self.phy_sector_size.max(self.min_io_size);
            res = res
                .wrapping_sub(granularity.wrapping_sub(self.alignment_offset) / self.sector_size);
            if direction == Direction::Up && res < lba {
                res = res.wrapping_add(sectors);
            }
        }
        res
    }

    /// `fdisk_align_lba_in_range()`: `lba` itself if there is nothing aligned in the range.
    pub fn align_in_range(&self, lba: u64, mut start: u64, mut stop: u64) -> u64 {
        let sectors = self.sectors_in_grain();
        if start.wrapping_add(sectors) <= stop {
            start = self.align(start, Direction::Up);
            stop = self.align(stop, Direction::Down);
        }
        if start.wrapping_add(sectors) > stop {
            return lba;
        }
        let lba = self.align(lba, Direction::Nearest);
        // Not clamp(), which panics if they are the wrong way round.
        if lba < start { start } else { lba.min(stop) }
    }
}
