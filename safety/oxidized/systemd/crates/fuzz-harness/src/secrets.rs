//! Whether secrets stay behind in memory that was given back. That includes the smaller buffer of a vector that has grown.

use std::cell::Cell;

/// So many bytes are looked for, the last ones of each secret.
const PIECE: usize = 16;
type Pieces = [[u8; PIECE]; 2];
const NOTHING: Pieces = [[0; PIECE]; 2];

thread_local! {
    static PIECES: Cell<Pieces> = const { Cell::new(NOTHING) };
    static FOUND: Cell<usize> = const { Cell::new(0) };
}

/// How often one of the secrets, of which there are two at most, is in memory that `f` gives back. What it returns is dropped as well.
pub fn leaks<T>(secrets: &[&[u8]], f: impl FnOnce() -> T) -> usize {
    let mut pieces = NOTHING;
    if secrets.len() > pieces.len() {
        crate::fail("too many secrets");
    }
    for (piece, secret) in pieces.iter_mut().zip(secrets) {
        let Some(end) = secret.last_chunk() else {
            crate::fail("too short for a secret");
        };
        *piece = *end;
    }
    FOUND.set(0);
    PIECES.set(pieces);
    drop(f());
    PIECES.set(NOTHING);
    FOUND.get()
}

/// Whether this thread is in `leaks()`.
pub fn is_watched() -> bool {
    // Threads that are about to end give back memory, too.
    PIECES.try_with(|p| p.get() != NOTHING).unwrap_or(false)
}

/// # Safety
/// `ptr` and `size` are memory that is about to be given back.
pub unsafe fn look_at(ptr: *const u8, size: usize) {
    let pieces = PIECES.get();
    let is_there = |piece: &[u8; PIECE], at: usize| {
        (0..PIECE).all(|i| {
            let byte = ptr.wrapping_add(at + i);
            // SAFETY: within the memory. Volatile, as nobody may have written there yet.
            piece[i] == unsafe { byte.read_volatile() }
        })
    };
    for piece in pieces.iter().filter(|p| **p != [0; PIECE]) {
        if (0..(size + 1).saturating_sub(PIECE)).any(|at| is_there(piece, at)) {
            FOUND.set(FOUND.get() + 1);
        }
    }
}
