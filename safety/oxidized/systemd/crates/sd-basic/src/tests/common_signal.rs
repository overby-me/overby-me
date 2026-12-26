use super::*;
use crate::signal_util::{BlockSignals, signalfd_new};
use std::os::fd::AsFd;

#[test]
fn value_of_a_queued_signal_arrives() {
    let signo = libc::SIGRTMIN() + 18;
    let _block = BlockSignals::new(&[signo]).unwrap();
    let fd = signalfd_new(&[signo], libc::SFD_NONBLOCK | libc::SFD_CLOEXEC).unwrap();
    assert_eq!(SignalInfo::try_read(fd.as_fd()), Ok(None));

    let value = libc::sigval {
        sival_ptr: MEMORY_PRESSURE as usize as *mut libc::c_void,
    };
    // SAFETY: the signal is blocked in this thread, and sent to it only.
    unsafe {
        assert_eq!(
            libc::pthread_sigqueue(libc::pthread_self(), signo, value),
            0
        )
    };

    let si = SignalInfo::read(fd.as_fd()).unwrap();
    assert_eq!(
        (si.signo, si.code, si.value),
        (signo, libc::SI_QUEUE, MEMORY_PRESSURE)
    );
    assert_eq!(si.pid, std::process::id() as i32);
}
