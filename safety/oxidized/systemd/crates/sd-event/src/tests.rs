use std::io::{Read, Write, pipe};

use super::*;

struct App {
    event: EventLoop<Self>,
    log: Vec<&'static str>,
}

impl HasEventLoop for App {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

fn app() -> App {
    App {
        event: EventLoop::new().unwrap(),
        log: Vec::new(),
    }
}

fn log(what: &'static str) -> Handler<App> {
    Rc::new(move |m, _, _| {
        m.log.push(what);
        Ok(())
    })
}

fn drain(m: &mut App) {
    while run(m, 0).unwrap() {}
}

#[test]
fn lower_priority_values_go_first_and_equal_ones_by_age() {
    let mut m = app();
    let a = m.event.add_defer(log("idle")).unwrap();
    m.event.set_priority(a, PRIORITY_IDLE).unwrap();
    m.event.add_defer(log("first")).unwrap();
    m.event.add_defer(log("second")).unwrap();
    let b = m.event.add_defer(log("important")).unwrap();
    m.event.set_priority(b, PRIORITY_IMPORTANT).unwrap();
    drain(&mut m);
    assert_eq!(m.log, ["important", "first", "second", "idle"]);
}

#[test]
fn a_defer_source_fires_again_when_reenabled() {
    let mut m = app();
    let d = m.event.add_defer(log("x")).unwrap();
    drain(&mut m);
    assert_eq!(m.event.enabled(d), Enabled::Off);
    m.event.set_enabled(d, Enabled::OneShot).unwrap();
    drain(&mut m);
    assert_eq!(m.log, ["x", "x"]);
}

#[test]
fn io_is_level_triggered_until_disabled() {
    let mut m = app();
    let (mut r, mut w) = pipe().unwrap();
    let io = m
        .event
        .add_io(r.as_raw_fd(), libc::EPOLLIN as u32, log("in"))
        .unwrap();
    assert!(!run(&mut m, 0).unwrap());
    w.write_all(b"xy").unwrap();
    assert!(run(&mut m, 0).unwrap());
    assert!(run(&mut m, 0).unwrap());
    r.read_exact(&mut [0; 2]).unwrap();
    assert!(!run(&mut m, 0).unwrap());
    w.write_all(b"z").unwrap();
    m.event.set_enabled(io, Enabled::Off).unwrap();
    assert!(!run(&mut m, 0).unwrap());
    m.event.set_enabled(io, Enabled::On).unwrap();
    assert!(run(&mut m, 0).unwrap());
    m.event.remove(io);
    assert!(!run(&mut m, 0).unwrap());
}

#[test]
fn timers_fire_once_in_order_and_can_be_moved() {
    let mut m = app();
    let clock = libc::CLOCK_MONOTONIC;
    m.event
        .add_time_relative(clock, 20_000, 1, log("late"))
        .unwrap();
    m.event
        .add_time_relative(clock, 5_000, 1, log("early"))
        .unwrap();
    let moved = m
        .event
        .add_time_relative(clock, 3600 * USEC_PER_SEC, 1, log("moved"))
        .unwrap();
    m.event.set_time_relative(moved, 10_000).unwrap();
    m.event
        .add_time_relative(clock, USEC_INFINITY, 0, log("never"))
        .unwrap();
    while m.log.len() < 3 {
        run(&mut m, USEC_PER_SEC).unwrap();
    }
    assert!(!run(&mut m, 30_000).unwrap());
    assert_eq!(m.log, ["early", "moved", "late"]);
}

#[test]
fn a_removed_source_does_not_fire_nor_hit_its_successor() {
    let mut m = app();
    let first = m.event.add_defer(log("first")).unwrap();
    m.event.remove(first);
    let second = m.event.add_defer(log("second")).unwrap();
    m.event.remove(first);
    assert!(m.event.exists(second) && !m.event.exists(first));
    drain(&mut m);
    assert_eq!(m.log, ["second"]);
}

#[test]
fn a_handler_may_remove_itself_and_others() {
    let mut m = app();
    let victim = m.event.add_defer(log("victim")).unwrap();
    m.event.set_priority(victim, 5).unwrap();
    m.event
        .add_defer(Rc::new(move |m: &mut App, id, _| {
            m.event.remove(victim);
            m.event.remove(id);
            m.log.push("killer");
            Err(Errno::EIO)
        }))
        .unwrap();
    drain(&mut m);
    assert_eq!(m.log, ["killer"]);
}

#[test]
fn an_error_turns_the_source_off() {
    let mut m = app();
    let (_r, w) = pipe().unwrap();
    let io = m
        .event
        .add_io(
            w.as_raw_fd(),
            libc::EPOLLOUT as u32,
            Rc::new(|_, _, _| Err(Errno::EIO)),
        )
        .unwrap();
    assert!(run(&mut m, 0).unwrap());
    assert_eq!(m.event.enabled(io), Enabled::Off);
    assert!(!run(&mut m, 0).unwrap());
}

#[test]
fn rate_limited_sources_pause_until_the_interval_ends() {
    let mut m = app();
    let (_r, w) = pipe().unwrap();
    let io = m
        .event
        .add_io(w.as_raw_fd(), libc::EPOLLOUT as u32, log("out"))
        .unwrap();
    m.event.set_ratelimit(io, 50_000, 2).unwrap();
    m.event.set_ratelimit_expired(io, log("expired")).unwrap();
    while run(&mut m, 0).unwrap() {}
    assert_eq!(m.log, ["out", "out"]);
    assert!(m.event.is_ratelimited(io));
    while m.log.len() < 4 {
        run(&mut m, USEC_PER_SEC).unwrap();
    }
    assert_eq!(m.log, ["out", "out", "expired", "out"]);
    assert!(!m.event.is_ratelimited(io));
}

/// The callback turns on what had to wait for the source, so the source has to be the first to know.
#[test]
fn what_the_end_of_a_rate_limit_enables_runs_after_the_source() {
    let mut m = app();
    let (_r, w) = pipe().unwrap();
    let io = m
        .event
        .add_io(w.as_raw_fd(), libc::EPOLLOUT as u32, log("out"))
        .unwrap();
    let waiting = m.event.add_defer(log("waiting")).unwrap();
    m.event.set_enabled(waiting, Enabled::Off).unwrap();
    m.event.set_priority(waiting, PRIORITY_IDLE).unwrap();
    m.event.set_ratelimit(io, 50_000, 1).unwrap();
    m.event
        .set_ratelimit_expired(
            io,
            Rc::new(move |m: &mut App, _, _| m.event.set_enabled(waiting, Enabled::OneShot)),
        )
        .unwrap();
    while !m.log.contains(&"waiting") {
        run(&mut m, USEC_PER_SEC).unwrap();
    }
    assert_eq!(m.log[..2], ["out", "out"]);
}

#[test]
fn a_new_rate_limit_starts_afresh() {
    let mut m = app();
    let (_r, w) = pipe().unwrap();
    let io = m
        .event
        .add_io(w.as_raw_fd(), libc::EPOLLOUT as u32, log("out"))
        .unwrap();
    m.event.set_ratelimit(io, 3600 * USEC_PER_SEC, 1).unwrap();
    drain(&mut m);
    run(&mut m, 0).unwrap();
    assert!(m.event.is_ratelimited(io));
    m.event.set_ratelimit(io, 3600 * USEC_PER_SEC, 1).unwrap();
    assert!(!m.event.is_ratelimited(io));
    assert!(run(&mut m, 0).unwrap());
    assert_eq!(m.log, ["out", "out"]);
}

#[test]
fn post_sources_follow_other_sources() {
    let mut m = app();
    m.event.add_post(log("post")).unwrap();
    drain(&mut m);
    assert!(m.log.is_empty());
    m.event.add_defer(log("work")).unwrap();
    drain(&mut m);
    assert_eq!(m.log, ["work", "post"]);
}

#[test]
fn post_sources_of_a_handler_follow_that_handler() {
    let mut m = app();
    let off = m.event.add_post(log("enabled")).unwrap();
    m.event.set_enabled(off, Enabled::Off).unwrap();
    let work: Handler<App> = Rc::new(move |m, _, _| {
        m.log.push("work");
        m.event.set_enabled(off, Enabled::On)?;
        m.event.add_post(log("added")).map(drop)
    });
    m.event.add_defer(work).unwrap();
    drain(&mut m);
    assert_eq!(m.log, ["work", "enabled", "added"]);
}
