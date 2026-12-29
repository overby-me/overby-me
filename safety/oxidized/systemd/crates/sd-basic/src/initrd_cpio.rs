//! `src/shared/initrd-cpio.c`: credentials as an archive for the initrd, where PID 1 finds them.

use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;

use crate::creds_util::credential_name_valid;
use crate::errno::{Errno, Result, errno_of};
use crate::io_util::loop_write;
use crate::machine_credential::MachineCredentialContext;
use crate::memory_util::Erased;
use crate::tmpfile_util::tempfn_random_child;

/// The header of an entry, whose other fields are always zero.
fn cpio_header(inode: u32, mode: u32, data_size: u32, name_size: u32) -> String {
    format!(
        "070701{inode:08x}{mode:08x}{uid:08x}{gid:08x}{nlink:08x}{mtime:08x}{data_size:08x}{dev:016x}{rdev:016x}\
         {name_size:08x}{crc:08x}",
        uid = 0,
        gid = 0,
        nlink = 1,
        mtime = 0,
        dev = 0,
        rdev = 0,
        crc = 0,
    )
}

fn append_pad4(f: &mut Vec<u8>) {
    f.resize(f.len().next_multiple_of(4), 0);
}

fn append_cpio_entry(
    f: &mut Vec<u8>,
    mode: u32,
    path: &str,
    data: &[u8],
    inode_counter: &mut u32,
) -> Result {
    let data_size = u32::try_from(data.len()).map_err(|_e| Errno::EFBIG)?;
    let next = inode_counter.checked_add(1).ok_or(Errno::EOVERFLOW)?;
    let name_size = u32::try_from(path.len() + 1).map_err(|_e| Errno::ENAMETOOLONG)?;

    f.extend_from_slice(cpio_header(*inode_counter, mode, data_size, name_size).as_bytes());
    *inode_counter = next;
    f.extend_from_slice(path.as_bytes());
    f.push(0);
    append_pad4(f);
    f.extend_from_slice(data);
    append_pad4(f);
    Ok(())
}

fn append_cpio_trailer(f: &mut Vec<u8>) {
    f.extend_from_slice(cpio_header(0, 0, 0, 0xb).as_bytes());
    f.extend_from_slice(b"TRAILER!!!\0");
    append_pad4(f);
}

fn append_credentials(f: &mut Vec<u8>, creds: &MachineCredentialContext) -> Result {
    let mut inode = 1;
    for (path, mode) in [(".extra", 0o555), (".extra/system_credentials", 0o500)] {
        append_cpio_entry(f, libc::S_IFDIR | mode, path, &[], &mut inode).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to write '{path}' directory entry to credentials cpio"
            )
        })?;
    }
    for c in &creds.credentials {
        if !credential_name_valid(&c.id) {
            log_error!("Invalid credential name '{}'.", c.id);
            return Err(Errno::EINVAL);
        }
        let path = format!(".extra/system_credentials/{}.cred", c.id);
        append_cpio_entry(f, libc::S_IFREG | 0o400, &path, &c.data, &mut inode).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to write credential '{}' to credentials cpio",
                c.id
            )
        })?;
    }
    append_cpio_trailer(f);
    Ok(())
}

/// Writes an archive with `/.extra/system_credentials/` to a new temporary file and returns its path. `None` without
/// credentials.
pub fn initrd_cpio_credentials_to_tempfile(
    creds: &MachineCredentialContext,
) -> Result<Option<String>> {
    if creds.credentials.is_empty() {
        return Ok(None);
    }

    // Growing it would leave copies of secrets behind.
    let sizes = creds.credentials.iter().map(|c| c.id.len() + c.data.len());
    let mut f = Vec::with_capacity(sizes.map(|s| s + 256).sum::<usize>() + 1024);
    let r = append_credentials(&mut f, creds);
    let f = Erased::from(f);
    r?;

    let path = tempfn_random_child(None, Some("credentials-cpio"))
        .map_err(|e| log_error_errno!(e, "Failed to generate temp file name"))?;
    let fd = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| log_error_errno!(errno_of(&e), "Failed to create temp file {path}"))?;
    if let Err(e) = loop_write(fd.as_fd(), &*f) {
        let _ = std::fs::remove_file(&path);
        return Err(log_error_errno!(e, "Failed to write credentials cpio"));
    }
    Ok(Some(path))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;
    use std::process::Command;

    use super::*;
    use crate::machine_credential::{MachineCredential, machine_credential_add};
    use crate::path_util::find_executable;
    use crate::rm_rf::RemoveOnDrop;
    use crate::tmpfile_util::mkdtemp_malloc;

    // test-initrd-cpio.c

    #[test]
    fn initrd_cpio_credentials_basic() {
        if find_executable("cpio").is_err() {
            println!("Could not find cpio binary, skipping");
            return;
        }
        let mut creds = MachineCredentialContext::default();
        machine_credential_add(&mut creds, "foo", b"hello".to_vec()).unwrap();
        machine_credential_add(&mut creds, "bar", b"abc\0def".to_vec()).unwrap();
        let cpio_path = initrd_cpio_credentials_to_tempfile(&creds)
            .unwrap()
            .unwrap();

        let extract_dir = mkdtemp_malloc(None).unwrap();
        let _remove = RemoveOnDrop(Some(extract_dir.clone()));
        let status = Command::new("cpio")
            .args(["-idm", "--quiet"])
            .current_dir(&extract_dir)
            .stdin(File::open(&cpio_path).unwrap())
            .status()
            .unwrap();
        std::fs::remove_file(&cpio_path).unwrap();
        assert!(status.success());

        let mode = |path: &str| {
            std::fs::symlink_metadata(format!("{extract_dir}/{path}"))
                .unwrap()
                .mode()
        };
        assert_eq!(mode(".extra"), libc::S_IFDIR | 0o555);
        assert_eq!(mode(".extra/system_credentials"), libc::S_IFDIR | 0o500);
        for (name, data) in [("foo", &b"hello"[..]), ("bar", b"abc\0def")] {
            let path = format!(".extra/system_credentials/{name}.cred");
            assert_eq!(mode(&path), libc::S_IFREG | 0o400);
            assert_eq!(
                std::fs::read(format!("{extract_dir}/{path}")).unwrap(),
                data
            );
        }
    }

    #[test]
    fn initrd_cpio_credentials_rejects_invalid_name() {
        let creds = MachineCredentialContext {
            credentials: vec![MachineCredential {
                id: "../../etc/evil".into(),
                data: Erased::from(b"x".to_vec()),
            }],
        };
        assert_eq!(
            initrd_cpio_credentials_to_tempfile(&creds),
            Err(Errno::EINVAL)
        );
    }

    #[test]
    fn trailer() {
        let mut f = Vec::new();
        append_cpio_trailer(&mut f);
        let expected = "07070100000000000000000000000000000000000000010000000000000000000000000000000000\
                        000000000000000000000b00000000TRAILER!!!\0\0\0\0";
        assert_eq!(String::from_utf8(f).unwrap(), expected);
    }
}
