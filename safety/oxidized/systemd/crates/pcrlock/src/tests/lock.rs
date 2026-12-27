use std::io::Write;

use super::*;

fn disk(sector: usize, entries: &[u8]) -> (OwnedFd, Vec<u8>) {
    let mut header = b"EFI PART".to_vec();
    header.extend([0, 0, 1, 0, 92, 0, 0, 0]);
    header.extend([0x11; 8]);
    for lba in [1u64, 1000, 34, 966] {
        header.extend(lba.to_le_bytes());
    }
    header.extend([0x22; 16]);
    header.extend(2u64.to_le_bytes());
    header.extend((entries.len() as u32).to_le_bytes());
    header.extend(128u32.to_le_bytes());
    header.extend([0x33; 4]);
    assert_eq!(header.len(), GPT_HEADER_SIZE);

    let mut image = vec![0; 4 * 4096];
    image[sector..][..header.len()].copy_from_slice(&header);
    for (i, e) in entries.iter().enumerate() {
        image[2 * sector + i * 128..][..128].fill(*e);
    }
    let fd = open_tmpfile_unlinkable(None, OFlag::O_RDWR | OFlag::O_CLOEXEC).unwrap();
    File::from(fd.try_clone().unwrap())
        .write_all(&image)
        .unwrap();
    (fd, header)
}

#[test]
fn gpt_without_unused_entries() {
    for sector in [512, 4096] {
        let (fd, header) = disk(sector, &[7, 0, 9, 0]);
        let expected = [&header[..], &2u64.to_le_bytes(), &[7; 128], &[9; 128]].concat();
        assert_eq!(gpt_measurement(fd.as_fd()).unwrap(), expected);
    }
    let fd = open_tmpfile_unlinkable(None, OFlag::O_RDWR | OFlag::O_CLOEXEC).unwrap();
    assert_eq!(gpt_measurement(fd.as_fd()), Err(Errno::EIO));
    File::from(fd.try_clone().unwrap())
        .write_all(&[0; 8192])
        .unwrap();
    assert_eq!(gpt_measurement(fd.as_fd()), Err(Errno::EBADMSG));
}

#[test]
fn file_system_paths() {
    assert_eq!(
        pcrlock_file_system_path("/"),
        "/var/lib/pcrlock.d/830-root-file-system.pcrlock"
    );
    assert_eq!(
        pcrlock_file_system_path("/var"),
        "/var/lib/pcrlock.d/840-file-system-var.pcrlock"
    );
    assert_eq!(
        pcrlock_file_system_path("/a-b/c d"),
        r"/var/lib/pcrlock.d/840-file-system-a\x2db-c\x20d.pcrlock"
    );
}

#[test]
fn the_same_digests_in_pieces() {
    let data = vec![0xa5; 200_000];
    let streamed = make_pcrlock_record_from_stream(1 << 4 | 1 << 9, &mut &data[..]).unwrap();
    assert_eq!(
        streamed,
        [make_pcrlock_record(4, &data), make_pcrlock_record(9, &data)]
    );
}
