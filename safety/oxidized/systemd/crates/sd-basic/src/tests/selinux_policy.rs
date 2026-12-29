use super::*;

#[test]
fn modes_on_the_command_line() {
    assert_eq!(enforcing_of("quiet"), None);
    assert_eq!(enforcing_of("enforcing=1 quiet"), Some(true));
    assert_eq!(enforcing_of("quiet enforcing=0"), Some(false));
    assert_eq!(enforcing_of("enforcing=0 enforcing=0x10"), Some(true));
    assert_eq!(enforcing_of("enforcing=1 enforcing="), Some(false));
    assert_eq!(enforcing_of("enforcing=yes"), Some(false));
    assert_eq!(enforcing_of("xenforcing=1"), None);
}

/// A policy with nothing in it, as libsepol would write it
fn empty_policy(version: u32) -> Vec<u8> {
    let bitmap = |bit: Option<u64>| match bit {
        None => [64, 0, 0].map(u32::to_le_bytes).concat(),
        Some(n) => [
            &[64, 64, 1, 0].map(u32::to_le_bytes).concat(),
            &n.to_le_bytes()[..],
        ]
        .concat(),
    };
    let mut policy = [
        &POLICYDB_MAGIC.to_le_bytes()[..],
        &8_u32.to_le_bytes(),
        b"SE Linux",
    ]
    .concat();
    policy.extend([version, 0, 8, 7].map(u32::to_le_bytes).concat());
    policy.extend([bitmap(Some(3)), bitmap(None)].concat());
    if version >= VERSION_NEVERAUDIT {
        policy.extend(bitmap(Some(1)));
    }
    // Eight tables, the rules, and one condition with a rule about extended permissions
    policy.extend([0; 8 * 8 + 4]);
    policy.extend([1, 0, 1, 1, 1, 1].map(u32::to_le_bytes).concat());
    policy.extend([1_u16, 1, 1, 0x100].map(u16::to_le_bytes).concat());
    policy.extend([0; 34]);
    policy.extend([0; 4]);
    policy.extend(b"whatever follows");
    policy
}

#[test]
fn older_kernels() {
    let policy = empty_policy(35);
    assert_eq!(downgrade(&policy, 34), Ok(empty_policy(34)));
    // The kernel would not know that this rule depends on something.
    assert_eq!(downgrade(&policy, 33), Err(Errno::EOPNOTSUPP));
    assert_eq!(downgrade(&policy, 32), Err(Errno::EOPNOTSUPP));
    assert_eq!(downgrade(&policy, 35), Err(Errno::EOPNOTSUPP));
    assert_eq!(downgrade(&empty_policy(36), 34), Err(Errno::EOPNOTSUPP));

    let end = policy.len() - b"whatever follows".len();
    for n in 0..end {
        assert_eq!(downgrade(&policy[..n], 33), Err(Errno::EINVAL), "{n}");
    }
    let rule = policy.len() - 16 - 4 - 34 - 2;
    let mut plain = policy;
    plain.splice(rule.., [&[1, 0][..], &[0; 4], &[0; 4], b"rest"].concat());
    let older = downgrade(&plain, 33).unwrap();
    assert_eq!(older.len(), plain.len() - 24);
    assert_eq!(older[16..20], 33_u32.to_le_bytes());
}

mod oracle {
    //! libsepol makes a policy for an older kernel as well, in which everything can have another order. So it reads and writes ours before
    //! the two are compared. `$LIBSEPOL` is the path of libsepol.so.2, `$SELINUX_POLICY_FILES` has files such as
    //! `/etc/selinux/targeted/policy/policy.35`.

    use std::ffi::{c_char, c_int, c_void};
    use std::ptr::null_mut;

    use super::*;
    use crate::dlfcn_util::Library;
    use crate::dlsym_table;
    use crate::log::LOG_ERR;

    dlsym_table! {
        struct LibSepol("libsepol.so.2", without note) {
            sepol_debug: fn(c_int),
            sepol_policy_file_create: fn(*mut *mut c_void) -> c_int,
            sepol_policy_file_free: fn(*mut c_void),
            sepol_policy_file_set_mem: fn(*mut c_void, *mut c_char, usize),
            sepol_policydb_create: fn(*mut *mut c_void) -> c_int,
            sepol_policydb_free: fn(*mut c_void),
            sepol_policydb_read: fn(*mut c_void, *mut c_void) -> c_int,
            sepol_policydb_set_vers: fn(*mut c_void, u32) -> c_int,
            sepol_policydb_to_image: fn(*mut c_void, *mut c_void, *mut *mut c_void, *mut usize) -> c_int,
        }
    }

    /// `None` if it does not like it.
    fn read_and_write(lib: &LibSepol, policy: &[u8], version: u32) -> Option<Vec<u8>> {
        let mut copy = policy.to_vec();
        let (mut file, mut db) = (null_mut(), null_mut());
        // SAFETY: the pointer is valid for the call.
        assert_eq!(unsafe { (lib.sepol_policy_file_create)(&raw mut file) }, 0);
        // SAFETY: likewise.
        assert_eq!(unsafe { (lib.sepol_policydb_create)(&raw mut db) }, 0);
        // SAFETY: the memory is there until the end.
        unsafe { (lib.sepol_policy_file_set_mem)(file, copy.as_mut_ptr().cast(), copy.len()) };
        // SAFETY: both were created above.
        let mut ok = unsafe { (lib.sepol_policydb_read)(db, file) } == 0;
        // SAFETY: likewise.
        ok = ok && unsafe { (lib.sepol_policydb_set_vers)(db, version) } == 0;
        let (mut data, mut size) = (null_mut(), 0);
        // SAFETY: the pointers are valid for the call.
        ok = ok
            && unsafe {
                (lib.sepol_policydb_to_image)(null_mut(), db, &raw mut data, &raw mut size)
            } == 0;
        // SAFETY: the library has allocated that much.
        let image = ok.then(|| unsafe { std::slice::from_raw_parts(data.cast(), size) }.to_vec());
        // SAFETY: NULL, or from malloc() and ours.
        unsafe { libc::free(data) };
        // SAFETY: nobody has it after this.
        unsafe { (lib.sepol_policydb_free)(db) };
        // SAFETY: likewise.
        unsafe { (lib.sepol_policy_file_free)(file) };
        image
    }

    #[test]
    #[ignore = "needs $LIBSEPOL and $SELINUX_POLICY_FILES"]
    fn same_downgrades_as_libsepol() {
        Library::open(&std::env::var("LIBSEPOL").expect("LIBSEPOL is not set")).unwrap();
        let lib = LibSepol::get(LOG_ERR).unwrap();
        // SAFETY: whether to print messages.
        unsafe { (lib.sepol_debug)(0) };
        let files = std::env::var("SELINUX_POLICY_FILES").expect("SELINUX_POLICY_FILES is not set");
        for file in files.split(':') {
            let policy = read(file).unwrap();
            for version in [34, 33] {
                let theirs = read_and_write(lib, &policy, version);
                let ours = downgrade(&policy, version).ok();
                println!(
                    "{file} for {version}: {}",
                    if theirs.is_some() {
                        "possible"
                    } else {
                        "refused"
                    }
                );
                assert_eq!(ours.is_some(), theirs.is_some());
                if let Some(ours) = ours {
                    assert_eq!(ours.len(), theirs.as_ref().unwrap().len());
                    assert!(read_and_write(lib, &ours, version) == theirs);
                }
            }
        }
    }
}
