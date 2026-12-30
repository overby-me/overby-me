use std::cell::RefCell;

use super::*;

/// The content and the place of each write
type Writes = Vec<(Vec<u8>, u64)>;

thread_local! {
    static WRITES: RefCell<Option<Writes>> = const { RefCell::new(None) };
}

pub fn record(buffer: &[u8], offset: u64) {
    WRITES.with_borrow_mut(|w| {
        if let Some(w) = w {
            w.push((buffer.to_vec(), offset));
        }
    });
}

/// What `f` writes, in this order
pub fn writes_of<T>(f: impl FnOnce() -> T) -> (T, Writes) {
    WRITES.set(Some(Vec::new()));
    let r = f();
    (r, WRITES.take().unwrap())
}

/// A file that goes away
pub struct File(pub String);

impl File {
    pub fn new(name: &str, size: u64) -> Self {
        let path = std::env::temp_dir().join(format!("test-luks-{}-{name}", std::process::id()));
        std::fs::File::create(&path).unwrap().set_len(size).unwrap();
        Self(path.into_os_string().into_string().unwrap())
    }

    pub fn device(&self) -> std::rc::Rc<Device> {
        Device::new(&self.0).unwrap()
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn sizes() {
    let file = File::new("sizes", 8192);
    let device = file.device();
    assert_eq!(check_size(&device, 8192, false), Ok(()));
    assert_eq!(check_size(&device, 8193, false), Err(Errno::EINVAL));
    assert_eq!(device.size(), Ok(8192));
    assert_eq!(check_size(&device, 10000, true), Ok(()));
    assert_eq!(device.size(), Ok(10000));
    assert_eq!(check_access(&device), Ok(()));
    assert_eq!(
        (alignment(&device), best_sector_size(&device)),
        ((1 << 20, 0), 4096)
    );
    assert!(!is_zoned(&device));
}

#[test]
fn what_is_wiped() {
    let file = File::new("wipe", 3 << 20);
    let device = file.device();
    let ((), writes) = writes_of(|| wipe_secret(&device, 4096, 2 << 20).unwrap());
    let places: Vec<_> = writes.iter().map(|(b, o)| (*o, b.len())).collect();
    assert_eq!(places, [(4096, 1 << 20), (4096 + (1 << 20), 1 << 20)]);
    let mut b = vec![0; 3 << 20];
    device.read_at(&mut b, 0).unwrap();
    assert!(
        b[..4096]
            .iter()
            .chain(&b[4096 + (2 << 20)..])
            .all(|b| *b == 0)
    );
    // The chance that random data have this few different blocks is not worth talking about.
    assert!(b[4096..4096 + (2 << 20)].chunks(16).all(|c| c != [0; 16]));
}
