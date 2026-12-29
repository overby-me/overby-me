use super::prelude::*;

pub(super) static REFS: IdInfo = IdInfo::magic_only(
    "ReFS",
    Usage::FILESYSTEM,
    &[Magic::new(b"\0\0\0ReFS\0", 0, 0)],
);
