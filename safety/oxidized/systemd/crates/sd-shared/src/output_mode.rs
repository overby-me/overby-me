//! `src/shared/output-mode.c`: how log entries and process trees are shown.

use sd_varlink::json::FormatFlags;

sd_basic::string_table! {
    pub enum OutputMode {
        Short = "short",
        ShortFull = "short-full",
        ShortIso = "short-iso",
        ShortIsoPrecise = "short-iso-precise",
        ShortPrecise = "short-precise",
        ShortMonotonic = "short-monotonic",
        ShortDelta = "short-delta",
        ShortUnix = "short-unix",
        Verbose = "verbose",
        Export = "export",
        Json = "json",
        JsonPretty = "json-pretty",
        JsonSse = "json-sse",
        JsonSeq = "json-seq",
        Cat = "cat",
        WithUnit = "with-unit",
    }
}

impl OutputMode {
    pub fn is_json(self) -> bool {
        matches!(
            self,
            Self::Json | Self::JsonPretty | Self::JsonSse | Self::JsonSeq
        )
    }

    pub fn to_json_format_flags(self) -> FormatFlags {
        match self {
            Self::JsonSse => FormatFlags::SSE,
            Self::JsonSeq => FormatFlags::SEQ,
            Self::JsonPretty => FormatFlags::PRETTY,
            _ => FormatFlags::NEWLINE,
        }
    }
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct OutputFlags: u32 {
        const SHOW_ALL = 1 << 0;
        const FULL_WIDTH = 1 << 1;
        const COLOR = 1 << 2;

        // Log entries only.
        const WARN_CUTOFF = 1 << 3;
        const CATALOG = 1 << 4;
        const BEGIN_NEWLINE = 1 << 5;
        const UTC = 1 << 6;
        const NO_HOSTNAME = 1 << 7;
        const TRUNCATE_NEWLINE = 1 << 8;
        const SKIP_UNPRINTABLE = 1 << 9;

        // Process trees only.
        const KERNEL_THREADS = 1 << 10;
        const CGROUP_XATTRS = 1 << 11;
        const CGROUP_ID = 1 << 12;
        const HIDE_EXTRA = 1 << 13;
    }
}
