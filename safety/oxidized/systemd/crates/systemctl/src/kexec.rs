//! `kexec_maybe_decompress_kernel()` of `src/shared/reboot-util.c`: gets at the kernel inside of an
//! image that the running kernel does not take as it is.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::sys::stat::fstat;
use nix::sys::uio::pread;
use nix::unistd::{Whence, lseek};
use sd_basic::copy::{CopyFlags, copy_bytes};
use sd_basic::io_util::loop_write;
use sd_basic::memfd_util::memfd_new;
use sd_basic::stat_util::stat_verify_regular;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno};
use sd_boot_shared::pe_binary::{
    SectionHeader, pe_is_uki, pe_load_headers_and_sections, pe_section_table_find,
};
use sd_journal::compress::{
    Compression, compression_detect_from_magic, compression_from_string, compression_to_string,
    decompress_blob, decompress_stream,
};
use sd_shared::log_error_synthetic;

// More than any real kernel has, so that a malicious image cannot take all memory.
const PAYLOAD_MAX: u32 = 256 << 20;
const DECOMPRESSED_MAX: usize = 1 << 30;

/// See linux/drivers/firmware/efi/libstub/zboot-header.S.
const ZBOOT_HEADER_SIZE: usize = 0x20;

/// What is to be loaded instead of the image.
#[derive(Debug)]
pub struct ExtractedKernel {
    pub kernel: OwnedFd,
    pub initrd: Option<OwnedFd>,
}

fn new_memfd() -> Result<OwnedFd> {
    memfd_new(Some("kexec-kernel")).map_err(|e| log_error_errno!(e, "Failed to create memfd"))
}

fn rewind(fd: BorrowedFd) -> Result {
    lseek(fd, 0, Whence::SeekSet)
        .map(drop)
        .map_err(|e| log_error_errno!(e, "Failed to seek memfd"))
}

fn decompress_to_memfd(compression: Compression, fd: BorrowedFd) -> Result<OwnedFd> {
    let memfd = new_memfd()?;
    decompress_stream(compression, fd, memfd.as_fd(), u64::MAX)
        .map_err(|e| log_error_errno!(e, "Failed to decompress kernel"))?;
    rewind(memfd.as_fd())?;
    Ok(memfd)
}

fn decompress_zboot_to_memfd(
    fd: BorrowedFd,
    offset: u32,
    size: u32,
    comp_type: &str,
) -> Result<OwnedFd> {
    let c = compression_from_string(comp_type).ok_or_else(|| {
        log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Unsupported ZBOOT compression type '{comp_type}'."
        )
    })?;

    let st = fstat(fd).map_err(|e| log_error_errno!(e, "Failed to stat ZBOOT image"))?;
    stat_verify_regular(&st)
        .map_err(|e| log_error_errno!(e, "Kernel image is not a regular file"))?;
    let st_size = st.st_size as u64;
    if (offset as usize) < ZBOOT_HEADER_SIZE
        || size == 0
        || u64::from(offset) > st_size
        || u64::from(size) > st_size - u64::from(offset)
    {
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "ZBOOT payload offset/size invalid."
        ));
    }
    if size > PAYLOAD_MAX {
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "ZBOOT payload unreasonably large."
        ));
    }

    let mut payload = vec![0; size as usize];
    let n = pread(fd, &mut payload, offset.into())
        .map_err(|e| log_error_errno!(e, "Failed to read ZBOOT payload"))?;
    if n < payload.len() {
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "Short read of ZBOOT payload."
        ));
    }
    let decompressed = decompress_blob(c, &payload, DECOMPRESSED_MAX)
        .map_err(|e| log_error_errno!(e, "Failed to decompress ZBOOT payload"))?;
    drop(payload);

    let memfd = new_memfd()?;
    loop_write(memfd.as_fd(), &decompressed)
        .map_err(|e| log_error_errno!(e, "Failed to write decompressed kernel to memfd"))?;
    rewind(memfd.as_fd())?;
    Ok(memfd)
}

fn pe_section_to_memfd(fd: BorrowedFd, section: &SectionHeader, name: &str) -> Result<OwnedFd> {
    let size = section.virtual_size.min(section.size_of_raw_data);
    let memfd = memfd_new(Some(name))
        .map_err(|e| log_error_errno!(e, "Failed to create memfd for PE section '{name}'"))?;
    lseek(fd, section.pointer_to_raw_data.into(), Whence::SeekSet)
        .map_err(|e| log_error_errno!(e, "Failed to seek to PE section '{name}'"))?;
    copy_bytes(fd, memfd.as_fd(), size.into(), CopyFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to copy PE section '{name}'"))?;
    rewind(memfd.as_fd())?;
    Ok(memfd)
}

/// Only `.linux` and `.initrd`, while systemd-stub does a lot more with the other sections.
fn extract_uki(path: &str, fd: BorrowedFd, want_initrd: bool) -> Result<Option<ExtractedKernel>> {
    let (pe_header, sections) = pe_load_headers_and_sections(fd)
        .map_err(|e| log_debug_errno!(e, "Not a valid PE file '{path}'"))?;
    if !pe_is_uki(&pe_header, &sections) {
        return Ok(None);
    }

    let linux = pe_section_table_find(&sections, ".linux").ok_or_else(|| {
        log_error_synthetic!(Errno::EBADMSG, "UKI '{path}' has no .linux section.")
    })?;
    log_debug!("Detected UKI image '{path}', extracting .linux section.");
    let kernel = pe_section_to_memfd(fd, linux, "kexec-uki-kernel")?;

    let initrd = pe_section_table_find(&sections, ".initrd").filter(|_| want_initrd);
    let initrd = initrd
        .map(|section| {
            log_debug!("Extracting .initrd section from UKI '{path}'.");
            pe_section_to_memfd(fd, section, "kexec-uki-initrd")
        })
        .transpose()?;
    Ok(Some(ExtractedKernel { kernel, initrd }))
}

/// Returns `None` if there is nothing to unpack, which may also be since the format is not known.
/// `path` is for messages only.
pub fn kexec_maybe_decompress_kernel(
    path: &str,
    fd: BorrowedFd,
    want_initrd: bool,
) -> Result<Option<ExtractedKernel>> {
    let mut magic = [0; 8];
    let n = pread(fd, &mut magic, 0)
        .map_err(|e| log_error_errno!(e, "Failed to read kernel magic from '{path}'"))?;
    if n < magic.len() {
        return Ok(None);
    }

    let kernel = if magic.starts_with(b"MZ") {
        if !magic.ends_with(b"zimg") {
            return extract_uki(path, fd, want_initrd);
        }

        let mut h = [0; ZBOOT_HEADER_SIZE];
        let n = pread(fd, &mut h, 0)
            .map_err(|e| log_error_errno!(e, "Failed to read ZBOOT header from '{path}'"))?;
        if n < h.len() {
            return Err(log_error_synthetic!(
                Errno::EBADMSG,
                "Short read of ZBOOT header from '{path}'."
            ));
        }
        let field = |i: usize| u32::from_le_bytes([h[i], h[i + 1], h[i + 2], h[i + 3]]);
        let (offset, size) = (field(0x08), field(0x0c));
        let comp_type = h[0x18..0x1e].split(|b| *b == 0).next().unwrap_or_default();
        let comp_type = String::from_utf8_lossy(comp_type);
        log_debug!(
            "Detected ZBOOT image '{path}' (compression={comp_type}, offset={offset}, size={size})"
        );
        decompress_zboot_to_memfd(fd, offset, size, &comp_type)?
    } else {
        let Some(c) = magic.first_chunk().and_then(compression_detect_from_magic) else {
            return Ok(None);
        };
        log_debug!(
            "Detected {}-compressed kernel '{path}', decompressing.",
            compression_to_string(c).unwrap_or_default()
        );
        lseek(fd, 0, Whence::SeekSet)
            .map_err(|e| log_error_errno!(e, "Failed to seek kernel fd"))?;
        decompress_to_memfd(c, fd)?
    };
    Ok(Some(ExtractedKernel {
        kernel,
        initrd: None,
    }))
}

/// `src/test/test-kexec.c`
#[cfg(test)]
mod tests {
    use super::*;

    fn file(content: &[u8]) -> OwnedFd {
        let fd = memfd_new(Some("test-kexec")).unwrap();
        loop_write(fd.as_fd(), content).unwrap();
        lseek(&fd, 0, Whence::SeekSet).unwrap();
        fd
    }

    fn content(fd: &OwnedFd) -> Vec<u8> {
        let mut buf = vec![0; fstat(fd).unwrap().st_size as usize];
        assert_eq!(pread(fd, &mut buf, 0), Ok(buf.len()));
        buf
    }

    /// 4096 times "A", and 512 times "K", as gzip(1) compresses them.
    const GZIP_A: &[u8] = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x02\xff\xed\xc1\x01\x0d\x00\x00\x00\xc2\xa0l\xef_\xca\x1e\x0e(\x00\x00\x00\xe0\xdd\x00@4\xa6\xfe\x00\x10\x00\x00";
    const GZIP_K: &[u8] = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x02\xff\xf3\xf6\x1e\x05#\x19\x00\x00\x83\xe2\x81U\x00\x02\x00\x00";

    fn unpack(fd: &OwnedFd) -> Result<Option<ExtractedKernel>> {
        kexec_maybe_decompress_kernel("test", fd.as_fd(), true)
    }

    fn zboot(payload: &[u8], offset: u32, size: u32, comp_type: &[u8]) -> OwnedFd {
        let mut image = vec![0; 0x40];
        image[..2].copy_from_slice(b"MZ");
        image[0x04..0x08].copy_from_slice(b"zimg");
        image[0x08..0x0c].copy_from_slice(&offset.to_le_bytes());
        image[0x0c..0x10].copy_from_slice(&size.to_le_bytes());
        image[0x18..0x18 + comp_type.len()].copy_from_slice(comp_type);
        image.extend(payload);
        file(&image)
    }

    #[test]
    fn passthrough_unrecognized() {
        assert!(unpack(&file(b"HELLO WORLD\0")).unwrap().is_none());
        assert!(unpack(&file(b"short")).unwrap().is_none());
    }

    #[test]
    fn gzip_round_trip() {
        let k = unpack(&file(GZIP_A)).unwrap().unwrap();
        assert!(k.initrd.is_none());
        assert_eq!(content(&k.kernel), [b'A'; 4096]);
    }

    #[test]
    fn zboot_synthetic() {
        let size = GZIP_K.len() as u32;
        let k = unpack(&zboot(GZIP_K, 0x40, size, b"gzip"))
            .unwrap()
            .unwrap();
        assert_eq!(content(&k.kernel), [b'K'; 512]);

        for (offset, size, comp_type, e) in [
            (0x40, size, b"rar", Errno::EOPNOTSUPP),
            (0x40, size + 1, b"xz\0", Errno::EBADMSG),
            (0x10, size, b"xz\0", Errno::EBADMSG),
            (0x40, 0, b"xz\0", Errno::EBADMSG),
            (u32::MAX, size, b"xz\0", Errno::EBADMSG),
        ] {
            assert_eq!(
                unpack(&zboot(GZIP_K, offset, size, comp_type)).err(),
                Some(e)
            );
        }
    }

    /// An EFI application with these sections, the smallest that counts as a PE file.
    fn pe(sections: &[(&str, &[u8])]) -> OwnedFd {
        let mut image = vec![0; 0x40];
        image[..2].copy_from_slice(b"MZ");
        image[0x3c] = 0x40;
        image.extend(b"PE\0\0");
        let mut file_header = [0; 20];
        file_header[2] = sections.len() as u8;
        file_header[16] = 112;
        image.extend(file_header);
        let mut optional_header = [0; 112];
        optional_header[..2].copy_from_slice(&0x20bu16.to_le_bytes());
        optional_header[68] = 10;
        image.extend(optional_header);

        let mut offset = image.len() + 40 * sections.len();
        for (name, data) in sections {
            let mut header = [0; 40];
            header[..name.len()].copy_from_slice(name.as_bytes());
            header[8..12].copy_from_slice(&(data.len() as u32).to_le_bytes());
            header[16..20].copy_from_slice(&(data.len() as u32).to_le_bytes());
            header[20..24].copy_from_slice(&(offset as u32).to_le_bytes());
            image.extend(header);
            offset += data.len();
        }
        for (_, data) in sections {
            image.extend(*data);
        }
        file(&image)
    }

    #[test]
    fn uki() {
        let uki = pe(&[
            (".osrel", b"ID=x"),
            (".linux", b"the kernel"),
            (".initrd", b"the initrd"),
        ]);
        let k = unpack(&uki).unwrap().unwrap();
        assert_eq!(content(&k.kernel), b"the kernel");
        assert_eq!(content(&k.initrd.unwrap()), b"the initrd");
        let k = kexec_maybe_decompress_kernel("test", uki.as_fd(), false)
            .unwrap()
            .unwrap();
        assert!(k.initrd.is_none());

        assert!(
            unpack(&pe(&[(".osrel", b"ID=x"), (".text", b"no kernel")]))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            unpack(&file(b"MZ is not enough for a PE file")).err(),
            Some(Errno::EBADMSG)
        );
    }
}
