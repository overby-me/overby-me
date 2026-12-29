use super::prelude::*;

pub(super) static BFS: IdInfo = IdInfo::magic_only(
    "bfs",
    Usage::FILESYSTEM,
    &[Magic::new(b"\xce\xfa\xad\x1b", 0, 0)],
);
