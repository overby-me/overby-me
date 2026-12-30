//! `topology/`: how a block device wants to be written to. Every kernel since 2.6.31 says so in sysfs, or by ioctls.

use sd_basic::Result;
use sd_basic::ioctl::{PointerRequest, ioctl_ptr};

use crate::device::{BLKALIGNOFF, BLKIOMIN, BLKIOOPT, BLKPBSZGET, SysfsBlock};
use crate::probe::{Chain, Probe};

/// In bytes, and 0 if it is not known.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Topology {
    pub alignment_offset: u64,
    pub minimum_io_size: u64,
    pub optimal_io_size: u64,
    pub logical_sector_size: u64,
    pub physical_sector_size: u64,
    /// Not a size: whether files can be mapped directly.
    pub dax: u64,
    pub diskseq: u64,
}

/// Where the topology comes from: sysfs, then ioctls
pub(crate) const COUNT: usize = 2;

/// A partition does not have what is the same for all of its disk.
fn from_sysfs(pr: &mut Probe<'_>) -> Option<Topology> {
    let own = SysfsBlock::new(pr.devno)?;
    let disk = pr.wholedisk_devno().filter(|disk| *disk != pr.devno);
    let disk = disk.and_then(SysfsBlock::new);
    let number = |attribute: &str| -> Option<i64> {
        let sys = if own.has(attribute) {
            &own
        } else {
            disk.as_ref()?
        };
        sys.read(attribute)
    };
    // The alignment is -1 if there is none that suits all devices below.
    let unsigned = |attribute| {
        number(attribute)
            .and_then(|n| n.try_into().ok())
            .unwrap_or(0)
    };
    Some(Topology {
        alignment_offset: unsigned("alignment_offset"),
        minimum_io_size: unsigned("queue/minimum_io_size"),
        optimal_io_size: unsigned("queue/optimal_io_size"),
        physical_sector_size: unsigned("queue/physical_block_size"),
        dax: unsigned("queue/dax"),
        diskseq: unsigned("diskseq"),
        logical_sector_size: 0,
    })
}

fn from_ioctls(pr: &Probe<'_>) -> Option<Topology> {
    // SAFETY: a number of 64 bits.
    const BLKGETDISKSEQ: PointerRequest<u64> = unsafe { PointerRequest::new(0x8008_1280) };
    let number = |request| {
        let mut n = [0; 2];
        ioctl_ptr(pr.fd(), request, &mut n).ok()?;
        Some(n[0].try_into().unwrap_or(0))
    };
    let mut diskseq = 0u64;
    let topology = Topology {
        alignment_offset: number(BLKALIGNOFF)?,
        minimum_io_size: number(BLKIOMIN)?,
        optimal_io_size: number(BLKIOOPT)?,
        physical_sector_size: number(BLKPBSZGET)?,
        ..Topology::default()
    };
    ioctl_ptr(pr.fd(), BLKGETDISKSEQ, &mut diskseq).ok()?;
    Some(Topology {
        diskseq,
        ..topology
    })
}

/// For [`Probe::topology`]
pub(crate) fn read(pr: &mut Probe<'_>) -> Option<Topology> {
    let first = pr.chain_state(Chain::Topology).idx.map_or(0, |idx| idx + 1);
    if !pr.is_block_device() {
        return None;
    }
    let mut topology = None;
    for i in first..COUNT {
        pr.chain_state(Chain::Topology).idx = Some(i);
        topology = if i == 0 {
            from_sysfs(pr)
        } else {
            from_ioctls(pr)
        };
        topology = topology.filter(|t| t.minimum_io_size != 0);
        if topology.is_some() {
            break;
        }
    }
    let logical_sector_size = pr.sector_size().into();
    topology.map(|t| Topology {
        logical_sector_size,
        ..t
    })
}

pub(crate) fn probe(pr: &mut Probe<'_>) -> Result<bool> {
    pr.reset_values(Chain::Topology);
    if !pr.is_block_device() {
        // Not that there is nothing: this is an error in libblkid.
        return Err(sd_basic::Errno::EINVAL);
    }
    let Some(t) = read(pr) else {
        return Ok(false);
    };
    for (name, value) in [
        ("ALIGNMENT_OFFSET", t.alignment_offset),
        ("MINIMUM_IO_SIZE", t.minimum_io_size),
        ("OPTIMAL_IO_SIZE", t.optimal_io_size),
        ("PHYSICAL_SECTOR_SIZE", t.physical_sector_size),
        ("DAX", t.dax),
        ("DISKSEQ", t.diskseq),
        ("LOGICAL_SECTOR_SIZE", t.logical_sector_size),
    ] {
        if value != 0 {
            pr.set_value(name, value.to_string());
        }
    }
    Ok(true)
}
