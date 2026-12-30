use super::*;

fn pair() -> [Connection; 2] {
    let (a, b) = UnixStream::pair().unwrap();
    [a, b].map(|s| OwnedFd::from(s).into())
}

fn soon() -> Limit {
    Limit::after(Duration::from_millis(50))
}

#[test]
fn messages() {
    let [a, b] = pair();
    a.write(b"one two", soon()).unwrap();
    assert_eq!(&*b.read(3, soon()).unwrap(), b"one");
    assert_eq!(&*b.read(0, soon()).unwrap(), b"");
    assert_eq!(&*b.read_or_end(4, soon()).unwrap().unwrap(), b" two");
    // More than a socket or the first buffer has room for
    let large: Vec<u8> = (0..3_000_000u32).map(|n| (n % 251) as u8).collect();
    std::thread::scope(|scope| {
        scope.spawn(|| a.write(&large, Limit::NONE).unwrap());
        assert!(*b.read(large.len(), Limit::NONE).unwrap() == *large);
    });
    a.write(b"x", soon()).unwrap();
    assert!(b.is_open());
    drop(a);
    assert!(!b.is_open());
    assert_eq!(
        b.read(2, soon()).unwrap_err().kind(),
        ErrorKind::UnexpectedEof
    );
    assert!(b.read_or_end(1, soon()).unwrap().is_none());
    assert_eq!(
        b.read(1, soon()).unwrap_err().kind(),
        ErrorKind::UnexpectedEof
    );
    assert_eq!(
        b.write(b"x", soon()).unwrap_err().kind(),
        ErrorKind::BrokenPipe
    );
}

#[test]
fn limits() {
    let [mut a, b] = pair();
    let start = Instant::now();
    assert_eq!(a.read(1, soon()).unwrap_err().kind(), ErrorKind::TimedOut);
    // Something, but not all
    b.write(b"x", soon()).unwrap();
    assert_eq!(a.read(2, soon()).unwrap_err().kind(), ErrorKind::TimedOut);
    assert!(a.read_or_end(1, soon()).is_err());
    // Nobody reads it.
    let large = vec![0; 1 << 24];
    assert_eq!(
        a.write(&large, soon()).unwrap_err().kind(),
        ErrorKind::TimedOut
    );
    assert!(start.elapsed() >= Duration::from_millis(200));
    assert!(start.elapsed() < Duration::from_secs(2));
    // What is there already needs no time.
    b.write(b"y", soon()).unwrap();
    assert_eq!(&*a.read(1, Limit::after(Duration::ZERO)).unwrap(), b"y");
    a.close();
    assert!(!a.is_open());
    assert_eq!(
        a.read(1, soon()).unwrap_err().kind(),
        ErrorKind::NotConnected
    );
    assert!(Limit::after(Duration::MAX).0.is_none());
}

#[test]
fn programs() {
    let c = Connection::execute(Command::new("cat"), Ending::Terminate).unwrap();
    c.write(b"there and back", soon()).unwrap();
    assert_eq!(&*c.read(14, Limit::NONE).unwrap(), b"there and back");
    let start = Instant::now();
    drop(c);
    assert!(start.elapsed() < Duration::from_secs(2));

    let mut sleep = Command::new("sleep");
    sleep.arg("100");
    let mut c = Connection::execute(sleep, Ending::Kill).unwrap();
    assert!(c.read(1, soon()).is_err());
    let start = Instant::now();
    c.close();
    drop(c);
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(Connection::execute(Command::new("/nonexistent"), Ending::Kill).is_err());
}
