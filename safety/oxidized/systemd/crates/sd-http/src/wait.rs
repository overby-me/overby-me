//! Waiting without a thread. What speaks to a server is written in `async` functions, as if it could wait. Whoever runs them polls again
//! once [`Wait`] says so: [`block_on`] does nothing else, [`crate::curl_util`] goes back to its event loop.

use std::cell::RefCell;
use std::os::fd::RawFd;
use std::pin::{Pin, pin};
use std::task::{Context, Poll, Waker};

use sd_basic::time::{USEC_INFINITY, USEC_PER_MSEC, Usec, now};

/// What has to happen before it makes sense to go on: one of these events, or this time of `CLOCK_MONOTONIC`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wait {
    pub fds: Vec<(RawFd, i16)>,
    pub until: Usec,
}

thread_local! {
    /// Left by the function that has just been polled.
    static WAIT: RefCell<Option<Wait>> = const { RefCell::new(None) };
}

/// Whether there is something to do on one of the descriptors before the time is over.
pub fn poll_fds(wait: &Wait) -> bool {
    let mut fds: Vec<_> = wait
        .fds
        .iter()
        .map(|(fd, events)| libc::pollfd {
            fd: *fd,
            events: *events,
            revents: 0,
        })
        .collect();
    let left = wait.until.saturating_sub(now(libc::CLOCK_MONOTONIC));
    let timeout = if wait.until == USEC_INFINITY {
        -1
    } else {
        left.div_ceil(USEC_PER_MSEC).min(i32::MAX as u64) as i32
    };
    // SAFETY: valid structures, as many as it is told.
    unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) != 0 }
}

struct Waiting(Wait);

impl Future for Waiting {
    type Output = bool;

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<bool> {
        let is_ready = Wait {
            fds: self.0.fds.clone(),
            until: 0,
        };
        if !self.0.fds.is_empty() && poll_fds(&is_ready) {
            return Poll::Ready(true);
        }
        if now(libc::CLOCK_MONOTONIC) >= self.0.until {
            return Poll::Ready(false);
        }
        WAIT.set(Some(self.0.clone()));
        Poll::Pending
    }
}

/// Like [`poll_fds`].
pub async fn wait_for(fds: Vec<(RawFd, i16)>, until: Usec) -> bool {
    Waiting(Wait { fds, until }).await
}

struct Once(bool);

impl Future for Once {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            return Poll::Ready(());
        }
        self.0 = true;
        WAIT.set(Some(Wait {
            fds: Vec::new(),
            until: 0,
        }));
        Poll::Pending
    }
}

/// Lets whoever runs us do something, and goes on after that.
pub async fn hand_over() {
    Once(false).await;
}

/// Runs a function until it waits. Then this returns for what.
pub fn poll_once<F: Future + ?Sized>(f: Pin<&mut F>) -> Result<F::Output, Wait> {
    match f.poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(r) => Ok(r),
        // It is always one of the two above that waits.
        Poll::Pending => Err(WAIT.take().unwrap_or(Wait {
            fds: Vec::new(),
            until: 0,
        })),
    }
}

/// Runs a function to its end.
pub fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = pin!(f);
    loop {
        match poll_once(f.as_mut()) {
            Ok(r) => return r,
            Err(wait) => {
                poll_fds(&wait);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    use super::*;

    #[test]
    fn events_and_times() {
        let (a, mut b) = UnixStream::pair().unwrap();
        let fds = vec![(a.as_raw_fd(), libc::POLLIN)];
        let soon = now(libc::CLOCK_MONOTONIC) + 20 * USEC_PER_MSEC;
        assert!(!block_on(wait_for(fds.clone(), soon)));
        assert!(now(libc::CLOCK_MONOTONIC) >= soon);

        let mut f = pin!(wait_for(fds.clone(), USEC_INFINITY));
        let wait = Wait {
            fds,
            until: USEC_INFINITY,
        };
        assert_eq!(poll_once(f.as_mut()), Err(wait));
        b.write_all(b"x").unwrap();
        assert_eq!(poll_once(f.as_mut()), Ok(true));
        block_on(hand_over());
    }
}
