//! For the tests of this crate and of those that use it.

use sd_basic::virt::{Virtualization, detect_vm, running_in_userns};

use crate::Netlink;

/// Whether a test may create interfaces, queueing disciplines or nftables objects, or look up families of generic netlink. All of that
/// makes the kernel load modules for the whole machine, also from inside a namespace, so it is for root in a virtual machine only.
/// Says so if the test has to be skipped.
pub fn may_change_kernel() -> bool {
    // SAFETY: plain query.
    let is_root = unsafe { libc::geteuid() } == 0;
    let ok = is_root
        && running_in_userns() == Ok(false)
        && detect_vm().is_ok_and(|v| v != Virtualization::None);
    if !ok {
        println!("not root in a virtual machine, skipping");
    }
    ok
}

/// Makes the connection believe that the kernel has a family of generic netlink, to build and read messages without asking the kernel,
/// which may load a module for it. They are not to be sent.
pub fn add_genl_family(nl: &Netlink, name: &str, id: u16) {
    nl.genl_add_family(name, id);
}
