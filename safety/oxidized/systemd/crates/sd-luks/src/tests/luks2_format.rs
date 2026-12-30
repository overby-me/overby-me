use super::*;
use crate::device::tests::File;

const DEVICE: u64 = 64 << 20;
const MIB: u64 = 1 << 20;

fn place(device: u64, new: NewVolume<'_>, alignment: (u64, u64)) -> Result<(u64, u64, u64)> {
    let file = File::new(&format!("layout-{device}"), device);
    layout(&new, alignment, &file.device()).map(|l| (l.metadata, l.keyslots, l.data))
}

/// The other end of these is the comparison with libcryptsetup.
#[test]
fn places() {
    let new = NewVolume::new("aes", "xts-plain64", &[0; 64]);
    let usual = (MIB, 0);
    let slots = 16 * MIB - 32768;
    assert_eq!(
        place(DEVICE, new.clone(), usual),
        Ok((16384, slots, 16 * MIB))
    );
    // systemd-homed
    let metadata_size = 4 * MIB;
    let home = NewVolume {
        metadata_size,
        ..new.clone()
    };
    assert_eq!(place(DEVICE, home, usual), Ok((4 * MIB, 8 * MIB, 16 * MIB)));
    // systemd-repart
    let data_offset = 16 * MIB / 512;
    let repart = NewVolume {
        data_offset,
        ..new.clone()
    };
    assert_eq!(place(DEVICE, repart, (0, 0)), Ok((16384, slots, 16 * MIB)));
    let data_offset = MIB / 512;
    let small = NewVolume {
        data_offset,
        ..new.clone()
    };
    assert_eq!(place(DEVICE, small, usual), Ok((16384, MIB - 32768, MIB)));
    let keyslots_size = 4 * MIB;
    let given = NewVolume {
        keyslots_size,
        ..new.clone()
    };
    assert_eq!(
        place(DEVICE, given.clone(), usual),
        Ok((16384, 4 * MIB, 5 * MIB))
    );
    assert_eq!(
        place(DEVICE, given, (3 * MIB, 4096)),
        Ok((16384, 4 * MIB, 6 * MIB + 4096))
    );
    // A header on its own
    assert_eq!(place(DEVICE, new.clone(), (0, 0)), Ok((16384, slots, 0)));

    let data_offset = 32;
    assert_eq!(
        place(
            DEVICE,
            NewVolume {
                data_offset,
                ..new.clone()
            },
            usual
        ),
        Err(Errno::EINVAL)
    );
    let metadata_size = 20480;
    assert_eq!(
        place(
            DEVICE,
            NewVolume {
                metadata_size,
                ..new.clone()
            },
            usual
        ),
        Err(Errno::EINVAL)
    );
    let keyslots_size = 1000;
    assert_eq!(
        place(
            DEVICE,
            NewVolume {
                keyslots_size,
                ..new
            },
            usual
        ),
        Err(Errno::EINVAL)
    );
}
