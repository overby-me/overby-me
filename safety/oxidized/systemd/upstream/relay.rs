//! relay LIMIT LOG: passes standard input on to standard output, keeping up to LIMIT MiB in
//! memory, so that the sender does not wait for a receiver that stands still. Writes to LOG for
//! how many milliseconds the sender had to wait nevertheless.
//!
//! Some senders outrun any receiver, such as a guest that logs each entry of its journal that it
//! has uploaded. So that this alone does not use up the memory, they are slowed down from a
//! quarter of LIMIT on, to the pace of the receiver or 2 MiB/s, whichever is faster.

use std::env;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const CHUNK: usize = 1 << 16;
const TIME_PER_CHUNK: Duration = Duration::from_millis(30);

fn main() -> io::Result<()> {
    let arguments: Vec<String> = env::args().skip(1).collect();
    let [limit, log] = arguments.as_slice() else {
        return Err(io::Error::other("usage: relay LIMIT LOG"));
    };
    let limit = limit.parse::<usize>().map_err(io::Error::other)? << 20;
    let mut input = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let output = File::from(io::stdout().as_fd().try_clone_to_owned()?);

    let queued = Arc::new(AtomicUsize::new(0));
    let (sender, receiver) = mpsc::channel::<Vec<u8>>();
    let writer = thread::spawn({
        let queued = Arc::clone(&queued);
        let mut output = output.try_clone()?;
        move || {
            receiver.into_iter().try_for_each(|chunk| {
                output.write_all(&chunk)?;
                queued.fetch_sub(chunk.len(), Ordering::Relaxed);
                io::Result::Ok(())
            })
        }
    });

    let mut buffer = vec![0; CHUNK];
    let mut held_up = Duration::ZERO;
    let end = loop {
        let wait_while_above = |level: usize, at_most: Duration| {
            let start = Instant::now();
            while queued.load(Ordering::Relaxed) > level
                && start.elapsed() < at_most
                && !writer.is_finished()
            {
                thread::sleep(Duration::from_millis(1));
            }
            start.elapsed()
        };
        wait_while_above(limit / 4, TIME_PER_CHUNK);
        if queued.load(Ordering::Relaxed) > limit {
            held_up += wait_while_above(limit, Duration::MAX);
        }
        match input.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => break Err(error),
            Ok(0) => break Ok(()),
            Ok(n) => {
                queued.fetch_add(n, Ordering::Relaxed);
                if sender.send(buffer[..n].to_vec()).is_err() {
                    break Ok(());
                }
            }
        }
    };
    drop(sender);
    let written = writer
        .join()
        .unwrap_or_else(|_| Err(io::Error::other("the writer panicked")));
    // Before the receiver sees the end, which it does when `output` is closed.
    fs::write(log, held_up.as_millis().to_string())?;
    drop(output);
    end.and(written)
}
