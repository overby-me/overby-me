//! `src/journal/journalctl.h`: what the command line asks for.

use indexmap::IndexSet;
use sd_basic::id128::Id128;
use sd_basic::image_policy::ImagePolicy;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::time::{USEC_PER_MINUTE, Usec};
use sd_journal::pcre2_util::{Pattern, PatternCompileCase};
use sd_journal::sd_journal::JournalFlags;
use sd_shared::output_mode::OutputMode;
use sd_shared::pager::PagerFlags;
use sd_varlink::json::FormatFlags;

const DEFAULT_FSS_INTERVAL_USEC: Usec = 15 * USEC_PER_MINUTE;

pub const ARG_LINES_DEFAULT: i32 = -2;
pub const ARG_LINES_ALL: i32 = -1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Show,
    NewId128,
    SetupKeys,
    ListCatalog,
    DumpCatalog,
    UpdateCatalog,
    PrintHeader,
    Verify,
    DiskUsage,
    ListBoots,
    ListFields,
    ListFieldNames,
    ListInvocations,
    ListNamespaces,
    Flush,
    RelinquishVar,
    SmartRelinquishVar,
    Sync,
    Rotate,
    Vacuum,
    RotateAndVacuum,
}

pub struct Args {
    pub action: Action,
    pub output: OutputMode,
    pub json_format_flags: FormatFlags,
    pub pager_flags: PagerFlags,
    pub utc: bool,
    pub follow: bool,
    pub full: bool,
    pub all: bool,
    pub lines: i32,
    pub lines_oldest: bool,
    pub no_tail: bool,
    pub truncate_newline: bool,
    pub quiet: bool,
    pub merge: bool,
    /// `None` until all options were looked at.
    pub boot: Option<bool>,
    pub boot_id: Id128,
    pub boot_offset: i32,
    pub boot_filter: bool,
    pub dmesg: bool,
    pub no_hostname: bool,
    pub cursor: Option<String>,
    pub cursor_file: Option<String>,
    pub after_cursor: Option<String>,
    pub show_cursor: bool,
    pub directory: Option<String>,
    pub file: Vec<String>,
    pub file_stdin: bool,
    /// A bit for each
    pub priorities: i32,
    pub facilities: IndexSet<i32>,
    pub verify_key: Option<String>,
    pub interval: Usec,
    pub force: bool,
    pub since: Option<Usec>,
    pub until: Option<Usec>,
    pub syslog_identifier: Vec<String>,
    pub exclude_identifier: Vec<String>,
    pub system_units: Vec<String>,
    pub user_units: Vec<String>,
    pub invocation: bool,
    pub invocation_id: Id128,
    pub invocation_offset: i32,
    pub field: Option<String>,
    pub catalog: bool,
    pub reverse: bool,
    pub journal_type: JournalFlags,
    pub journal_additional_open_flags: JournalFlags,
    pub namespace_flags: JournalFlags,
    pub root: Option<String>,
    pub image: Option<String>,
    pub machine: Option<String>,
    pub namespace: Option<String>,
    pub vacuum_size: u64,
    pub vacuum_n_files: u64,
    pub vacuum_time: Usec,
    pub output_fields: Option<IndexSet<String>>,
    pub pattern: Option<String>,
    pub compiled_pattern: Option<Pattern>,
    pub case: PatternCompileCase,
    pub image_policy: Option<ImagePolicy>,
    pub synchronize_on_exit: bool,

    pub varlink: bool,
    /// Only for the Varlink server
    pub varlink_runtime_scope: Option<RuntimeScope>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            action: Action::Show,
            output: OutputMode::Short,
            json_format_flags: FormatFlags::OFF,
            pager_flags: PagerFlags::empty(),
            utc: false,
            follow: false,
            full: true,
            all: false,
            lines: ARG_LINES_DEFAULT,
            lines_oldest: false,
            no_tail: false,
            truncate_newline: false,
            quiet: false,
            merge: false,
            boot: None,
            boot_id: Id128::NULL,
            boot_offset: 0,
            boot_filter: false,
            dmesg: false,
            no_hostname: false,
            cursor: None,
            cursor_file: None,
            after_cursor: None,
            show_cursor: false,
            directory: None,
            file: Vec::new(),
            file_stdin: false,
            priorities: 0,
            facilities: IndexSet::new(),
            verify_key: None,
            interval: DEFAULT_FSS_INTERVAL_USEC,
            force: false,
            since: None,
            until: None,
            syslog_identifier: Vec::new(),
            exclude_identifier: Vec::new(),
            system_units: Vec::new(),
            user_units: Vec::new(),
            invocation: false,
            invocation_id: Id128::NULL,
            invocation_offset: 0,
            field: None,
            catalog: false,
            reverse: false,
            journal_type: JournalFlags::empty(),
            journal_additional_open_flags: JournalFlags::empty(),
            namespace_flags: JournalFlags::empty(),
            root: None,
            image: None,
            machine: None,
            namespace: None,
            vacuum_size: 0,
            vacuum_n_files: 0,
            vacuum_time: 0,
            output_fields: None,
            pattern: None,
            compiled_pattern: None,
            case: PatternCompileCase::Auto,
            image_policy: None,
            synchronize_on_exit: false,
            varlink: false,
            varlink_runtime_scope: None,
        }
    }
}

impl Args {
    /// `arg_lines_needs_seek_end()`
    pub fn lines_needs_seek_end(&self) -> bool {
        self.lines >= 0 && !self.lines_oldest
    }

    /// `max_ids` of the functions that list boots and invocations
    pub fn max_ids(&self) -> usize {
        usize::try_from(self.lines).unwrap_or(usize::MAX)
    }
}
