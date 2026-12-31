use std::collections::HashMap;
use std::io::{self, Write};
use std::rc::Rc;

use crate::input::Input;
use crate::text::{decode, encode, to_os};
use crate::types::*;
use crate::util::escape_string_tokens;
use crate::written::Written;

pub struct Engine {
    commands: Rc<[SedCommand]>,
    quiet: bool,
    posix: bool,
    pattern_space: String,
    hold_space: String,
    line_number: usize,
    last_regex: Option<SedRegex>,
    sub_happened: bool,
    output: Vec<u8>,
    owes_separator: bool,
    append_queue: Vec<String>,
    prepend_queue: Vec<String>, // for address 0 commands — output before first line
    quit: bool,
    exit_code: i32,
    suppress_default_print: bool,
    input: Input,
    /// Whether the pattern space is written with a separator. Only a last line without one is not, wherever it is moved to.
    terminated: bool,
    hold_terminated: bool,
    /// The rest is done as if nothing had happened, but the status says it.
    write_failed: bool,
    pub written: Written,
    /// Whether what is written to `/dev/stdout` has to stay in order with the rest.
    pub writes_to_stdout: bool,
    current_filename: Rc<str>,
    /// Each file on its own: line numbers start again, and `$` is in each.
    separate: bool,
    addr0_active: bool,    // true when current command matched via address 0
    in_range_middle: bool, // true when matched inside range but not at the closing line
    pub line_wrap_width: usize,
    #[allow(dead_code)]
    sandbox: bool,
    null_data: bool,
    range_active: Vec<bool>,
    range_start: Vec<usize>, // line number when range became active
    read_line_positions: HashMap<String, usize>, // for R command: track line offset per file
}

impl Engine {
    pub fn new(
        commands: Vec<SedCommand>,
        quiet: bool,
        posix: bool,
        sandbox: bool,
        line_length: usize,
        null_data: bool,
        input: Input,
        separate: bool,
    ) -> Self {
        let num_cmds = count_commands(&commands);
        Engine {
            commands: commands.into(),
            quiet,
            posix,
            pattern_space: String::new(),
            hold_space: String::new(),
            line_number: 0,
            last_regex: None,
            sub_happened: false,
            output: Vec::new(),
            owes_separator: false,
            append_queue: Vec::new(),
            prepend_queue: Vec::new(),
            quit: false,
            exit_code: 0,
            suppress_default_print: false,
            input,
            terminated: true,
            hold_terminated: true,
            write_failed: false,
            written: Written::default(),
            writes_to_stdout: true,
            current_filename: "-".into(),
            separate,
            addr0_active: false,
            in_range_middle: false,
            line_wrap_width: line_length,
            sandbox,
            null_data,
            range_active: vec![false; num_cmds],
            range_start: vec![0; num_cmds],
            read_line_positions: HashMap::new(),
        }
    }

    /// Whether a file could not be read.
    pub fn input_failed(&self) -> bool {
        self.input.failed
    }

    /// The next line, which is the current one then.
    fn next_line(&mut self) -> Option<String> {
        let line = self.input.next()?;
        if self.separate && line.is_first {
            self.line_number = 0;
        }
        self.line_number += 1;
        self.sub_happened = false;
        self.terminated = line.terminated;
        self.current_filename = line.file;
        Some(decode(&line.text))
    }

    /// Looks one line ahead, which may take a while, so only for who needs to know.
    fn is_last_line(&mut self) -> bool {
        let separate = self.separate;
        self.input
            .peek()
            .is_none_or(|next| separate && next.is_first)
    }

    pub fn run<W: Write>(&mut self, writer: &mut W) -> io::Result<i32> {
        while let Some(line) = self.next_line() {
            self.pattern_space = line;
            self.append_queue.clear();
            self.suppress_default_print = false;

            let commands = Rc::clone(&self.commands);
            self.execute_commands_with_offset(&commands, 0);

            if self.quit {
                if !self.quiet && !self.suppress_default_print {
                    self.write_pattern_space();
                }
                self.flush_append_queue();
                if !self.suppress_default_print {
                    self.end_line();
                }
                self.flush_output(writer)?;
                return Ok(self.status());
            }

            // Flush prepend queue (from address 0 commands) before default print
            for text in std::mem::take(&mut self.prepend_queue) {
                self.output.extend(encode(&text));
            }
            if !self.quiet && !self.suppress_default_print {
                self.write_pattern_space();
            }
            self.flush_append_queue();
            self.flush_output(writer)?;
        }
        Ok(self.status())
    }

    const fn status(&self) -> i32 {
        if self.write_failed { 4 } else { self.exit_code }
    }

    /// The text of `i` and `c`, whose last line ends as the lines of the input do.
    fn write_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.end_line();
        self.output
            .extend(encode(text.strip_suffix('\n').unwrap_or(text)));
        self.output.push(self.separator());
    }

    fn flush_append_queue(&mut self) {
        if self.append_queue.is_empty() {
            return;
        }
        self.end_line();
        for text in std::mem::take(&mut self.append_queue) {
            self.output.extend(encode(&text));
        }
    }

    fn write_pattern_space(&mut self) {
        self.write_line(self.pattern_space.len(), self.terminated);
    }

    fn write_line(&mut self, end: usize, terminated: bool) {
        self.end_line();
        self.output.extend(encode(&self.pattern_space[..end]));
        if terminated {
            self.output.push(self.separator());
        } else {
            self.owes_separator = true;
        }
    }

    fn first_line_end(&self) -> Option<usize> {
        self.pattern_space.find(char::from(self.separator()))
    }

    /// The last line of a file can lack its separator. It only gets one if something else is written.
    fn end_line(&mut self) {
        if std::mem::take(&mut self.owes_separator) {
            self.output.push(if self.null_data { b'\0' } else { b'\n' });
        }
    }

    fn flush_output<W: Write>(&mut self, writer: &mut W) -> io::Result<()> {
        if !self.output.is_empty() {
            writer.write_all(&self.output)?;
            self.output.clear();
        }
        Ok(())
    }

    fn execute_commands_with_offset(
        &mut self,
        commands: &[SedCommand],
        range_offset: usize,
    ) -> Flow {
        self.execute_commands_from_index(commands, range_offset, 0)
    }

    fn execute_commands_from_index(
        &mut self,
        commands: &[SedCommand],
        range_offset: usize,
        start: usize,
    ) -> Flow {
        let mut i = start;
        while i < commands.len() {
            if self.quit {
                return Flow::Quit;
            }
            let cmd = &commands[i];
            let range_idx = range_offset + i;
            self.addr0_active = false;
            self.in_range_middle = false;
            let matched = self.address_matches(&cmd.address, range_idx);
            let should_run = if cmd.negated { !matched } else { matched };

            if should_run {
                match self.execute_one(&cmd.command, commands, i, range_offset) {
                    Flow::Continue => {}
                    Flow::Restart => {
                        i = 0;
                        continue;
                    }
                    Flow::Branch(ref label) => {
                        if let Some(path) = Self::find_label_path(commands, label) {
                            if path.len() == 1 {
                                // Same-level label — jump iteratively (no stack growth)
                                i = path[0] + 1;
                                continue;
                            }
                            // Nested label — enter the block(s) to the label
                            return self.branch_into(commands, range_offset, &path);
                        }
                        // Label not found at this level — propagate up
                        return Flow::Branch(label.clone());
                    }
                    flow @ Flow::EndOfCycle => return flow,
                    Flow::Quit => {
                        self.quit = true;
                        return Flow::Quit;
                    }
                    Flow::QuitNoprint => {
                        self.quit = true;
                        self.suppress_default_print = true;
                        return Flow::QuitNoprint;
                    }
                }
            }
            i += 1;
        }
        Flow::Continue
    }

    fn address_matches(&mut self, addr: &AddressRange, range_idx: usize) -> bool {
        match addr {
            AddressRange::None => true,
            AddressRange::Single(a) => self.addr_matches_single(a),
            AddressRange::Range(a, b) => {
                if range_idx >= self.range_active.len() {
                    self.range_active.resize(range_idx + 1, false);
                    self.range_start.resize(range_idx + 1, 0);
                }
                // Handle addr 0 as range start: range is active from the very start
                let is_addr_0_start = matches!(a, Address::Line(0));
                if is_addr_0_start && self.line_number == 1 && !self.range_active[range_idx] {
                    // 0,/regex/ — start active, check end on line 1
                    if self.addr_matches_single(b) {
                        // End matches on line 1 — single-line range
                    } else {
                        self.range_active[range_idx] = true;
                    }
                    return true;
                }
                if self.range_active[range_idx] {
                    // Check end condition based on address type.
                    // `past_end` means the range's end has already been passed
                    // (possible if a branch skipped past this address on the
                    // end-line cycle) — close the range without matching.
                    let (end_matches, past_end) = match b {
                        Address::Relative(n) => {
                            let end_line = self.range_start[range_idx].saturating_add(*n);
                            (self.line_number == end_line, self.line_number > end_line)
                        }
                        Address::Multiple(n) if *n > 0 => (
                            self.line_number >= self.range_start[range_idx]
                                && self.line_number.is_multiple_of(*n),
                            false,
                        ),
                        Address::Line(n) => (self.line_number == *n, self.line_number > *n),
                        _ => (self.addr_matches_single(b), false),
                    };
                    if past_end {
                        self.range_active[range_idx] = false;
                        return false;
                    }
                    if end_matches {
                        self.range_active[range_idx] = false;
                    } else {
                        self.in_range_middle = true;
                    }
                    true
                } else if self.addr_matches_single(a) {
                    self.range_start[range_idx] = self.line_number;
                    // For line,/regex/ ranges: don't check end regex on start line
                    // (GNU sed behavior — end check begins on next line)
                    // Exception: 0,/regex/ does check on line 1
                    // Check end on start line if: addr 0, OR end is a line number already passed
                    let check_end_on_start =
                        is_addr_0_start || matches!(b, Address::Line(n) if *n <= self.line_number);
                    let end_matches = if check_end_on_start {
                        match b {
                            Address::Relative(n) => {
                                self.line_number >= self.line_number.saturating_add(*n)
                            }
                            Address::Multiple(n) if *n > 0 => self.line_number.is_multiple_of(*n),
                            Address::Line(n) => self.line_number >= *n,
                            _ => self.addr_matches_single(b),
                        }
                    } else {
                        false // don't check end on start line
                    };
                    if end_matches {
                        // Single-line range — not in middle
                    } else {
                        self.range_active[range_idx] = true;
                        self.in_range_middle = true;
                    }
                    true
                } else {
                    false
                }
            }
        }
    }

    fn addr_matches_single(&mut self, addr: &Address) -> bool {
        match addr {
            Address::Line(0) => {
                if self.line_number == 1 {
                    self.addr0_active = true;
                    true
                } else {
                    false
                }
            }
            Address::Line(n) => self.line_number == *n,
            Address::Last => self.is_last_line(),
            Address::Regex(re) => {
                let matched = re.is_match(&self.pattern_space);
                if matched {
                    self.last_regex = Some(re.clone());
                }
                matched
            }
            Address::LastRegex => {
                // Reuse last regex
                if let Some(ref re) = self.last_regex {
                    re.is_match(&self.pattern_space)
                } else {
                    eprintln!("sed: -e expression #1, char 0: no previous regular expression");
                    self.exit_code = 1;
                    self.quit = true;
                    false
                }
            }
            Address::Step(first, step) => {
                if *step == 0 {
                    self.line_number == *first
                } else if *first == 0 {
                    self.line_number.is_multiple_of(*step)
                } else {
                    self.line_number >= *first && (self.line_number - *first).is_multiple_of(*step)
                }
            }
            // Relative and Multiple are only used as range end addresses
            // They should not appear as single addresses
            Address::Relative(_) | Address::Multiple(_) => false,
        }
    }

    fn find_label_path(commands: &[SedCommand], label: &str) -> Option<Vec<usize>> {
        for (i, cmd) in commands.iter().enumerate() {
            if let Command::Label(l) = &cmd.command
                && l == label
            {
                return Some(vec![i]);
            }
            if let Command::Block(ref inner) = cmd.command
                && let Some(mut path) = Self::find_label_path(inner, label)
            {
                path.insert(0, i);
                return Some(path);
            }
        }
        None
    }

    fn branch_into(
        &mut self,
        commands: &[SedCommand],
        range_offset: usize,
        path: &[usize],
    ) -> Flow {
        if path.len() == 1 {
            return self.execute_commands_from_index(commands, range_offset, path[0] + 1);
        }
        let outer_idx = path[0];
        let inner = match &commands[outer_idx].command {
            Command::Block(cmds) => cmds.clone(),
            _ => return Flow::Continue,
        };
        let block_offset = range_offset + commands.len();
        let flow = self.branch_into(&inner, block_offset, &path[1..]);
        if !matches!(flow, Flow::Continue) {
            return flow;
        }
        self.execute_commands_from_index(commands, range_offset, outer_idx + 1)
    }

    fn execute_one(
        &mut self,
        cmd: &Command,
        _all_commands: &[SedCommand],
        _cmd_idx: usize,
        range_offset: usize,
    ) -> Flow {
        match cmd {
            Command::Noop => Flow::Continue,

            Command::Substitute {
                pattern,
                replacement,
                flags,
            } => {
                let re = match pattern {
                    None => match &self.last_regex {
                        Some(re) => re.clone(),
                        None => {
                            eprintln!(
                                "sed: -e expression #1, char 0: no previous regular expression"
                            );
                            self.exit_code = 1;
                            return Flow::Quit;
                        }
                    },
                    Some(re) => {
                        self.last_regex = Some(re.clone());
                        re.clone()
                    }
                };

                let result = self.do_substitute(&re, replacement, flags);
                if result {
                    self.sub_happened = true;
                    if flags.print && flags.print_before_exec {
                        self.write_pattern_space();
                    }
                    if flags.execute
                        && let Ok(output) = std::process::Command::new("sh")
                            .arg("-c")
                            .arg(to_os(&self.pattern_space))
                            .output()
                    {
                        self.take_output(&output.stdout);
                    }
                    if flags.print && !flags.print_before_exec {
                        self.write_pattern_space();
                    }
                    if let Some(ref file) = flags.write_file {
                        self.write_to_file(file, self.pattern_space.len(), self.terminated);
                    }
                }
                Flow::Continue
            }

            Command::Delete => {
                self.suppress_default_print = true;
                Flow::EndOfCycle
            }

            Command::DeleteFirstLine => {
                if let Some(pos) = self.first_line_end() {
                    self.pattern_space = self.pattern_space[pos + 1..].to_string();
                    // Don't suppress default print on restart — the restarted cycle
                    // may end with b or fall through, which should print
                    Flow::Restart
                } else {
                    self.suppress_default_print = true;
                    Flow::EndOfCycle
                }
            }

            Command::Print => {
                self.write_pattern_space();
                Flow::Continue
            }

            Command::PrintFirstLine => {
                match self.first_line_end() {
                    Some(end) => self.write_line(end, true),
                    None => self.write_pattern_space(),
                }
                Flow::Continue
            }

            Command::PrintEscaped(width) => {
                self.end_line();
                let data = encode(&self.pattern_space);
                let line_width = width.unwrap_or(self.line_wrap_width);
                let mut filled = 0;
                for token in escape_string_tokens(&data) {
                    if line_width > 0 && filled + token.len() >= line_width {
                        self.output.extend([b'\\', self.separator()]);
                        filled = 0;
                    }
                    self.output.extend_from_slice(token.as_bytes());
                    filled += token.len();
                }
                self.output.extend([b'$', self.separator()]);
                Flow::Continue
            }

            Command::PrintLineNum => {
                let sep = if self.null_data { '\0' } else { '\n' };
                self.end_line();
                let s = format!("{}{sep}", self.line_number);
                self.output.extend_from_slice(s.as_bytes());
                Flow::Continue
            }

            Command::Quit(code) => {
                self.exit_code = code.unwrap_or(0);
                Flow::Quit
            }

            Command::QuitNoprint(code) => {
                self.exit_code = code.unwrap_or(0);
                Flow::QuitNoprint
            }

            Command::Append(text) => {
                if !text.is_empty() {
                    let text = text.strip_suffix('\n').unwrap_or(text);
                    self.append_queue.push(format!("{text}\n"));
                }
                Flow::Continue
            }

            Command::Insert(text) => {
                self.write_text(text);
                Flow::Continue
            }

            Command::Change(text) => {
                // c command: output text only at end of range (or with single/no address)
                // In the middle of a range, just suppress the line
                if !self.in_range_middle {
                    self.write_text(text);
                }
                self.suppress_default_print = true;
                Flow::EndOfCycle
            }

            Command::Transliterate(src, dst) => {
                let mut new = String::with_capacity(self.pattern_space.len());
                for ch in self.pattern_space.chars() {
                    if let Some(pos) = src.iter().position(|&c| c == ch) {
                        new.push(dst[pos]);
                    } else {
                        new.push(ch);
                    }
                }
                self.pattern_space = new;
                Flow::Continue
            }

            Command::Next => {
                if self.is_last_line() {
                    // What is left of the script is not executed.
                    return Flow::EndOfCycle;
                }
                if !self.quiet {
                    self.write_pattern_space();
                }
                self.flush_append_queue();
                self.pattern_space = self.next_line().unwrap_or_default();
                Flow::Continue
            }

            Command::NextAppend => {
                if self.is_last_line() {
                    self.suppress_default_print |= self.posix;
                    return Flow::EndOfCycle;
                }
                self.flush_append_queue();
                let next = self.next_line().unwrap_or_default();
                self.pattern_space
                    .push(if self.null_data { '\0' } else { '\n' });
                self.pattern_space.push_str(&next);
                Flow::Continue
            }

            Command::HoldReplace => {
                self.hold_space = self.pattern_space.clone();
                self.hold_terminated = self.terminated;
                Flow::Continue
            }

            Command::HoldAppend => {
                self.hold_space.push(char::from(self.separator()));
                self.hold_space.push_str(&self.pattern_space);
                self.hold_terminated = self.terminated;
                Flow::Continue
            }

            Command::GetReplace => {
                self.pattern_space = self.hold_space.clone();
                self.terminated = self.hold_terminated;
                Flow::Continue
            }

            Command::GetAppend => {
                self.pattern_space.push(char::from(self.separator()));
                self.pattern_space.push_str(&self.hold_space);
                self.terminated = self.hold_terminated;
                Flow::Continue
            }

            Command::Exchange => {
                std::mem::swap(&mut self.pattern_space, &mut self.hold_space);
                std::mem::swap(&mut self.terminated, &mut self.hold_terminated);
                Flow::Continue
            }

            Command::Label(_) => Flow::Continue,

            Command::Branch(label) => match label {
                Some(l) => Flow::Branch(l.clone()),
                None => Flow::EndOfCycle,
            },

            Command::BranchIfSub(label) => {
                if self.sub_happened {
                    self.sub_happened = false;
                    match label {
                        Some(l) => Flow::Branch(l.clone()),
                        None => Flow::EndOfCycle,
                    }
                } else {
                    Flow::Continue
                }
            }

            Command::BranchIfNoSub(label) => {
                if !self.sub_happened {
                    match label {
                        Some(l) => Flow::Branch(l.clone()),
                        None => Flow::EndOfCycle,
                    }
                } else {
                    self.sub_happened = false;
                    Flow::Continue
                }
            }

            Command::ReadFile(file) => {
                if let Ok(content) = std::fs::read(to_os(file)).map(|content| decode(&content)) {
                    if self.addr0_active {
                        self.prepend_queue.push(content);
                    } else {
                        self.append_queue.push(content);
                    }
                }
                self.addr0_active = false;
                Flow::Continue
            }

            Command::ReadLine(file) => {
                if let Ok(content) = std::fs::read(to_os(file)).map(|content| decode(&content)) {
                    let separator = char::from(self.separator());
                    let pos = self.read_line_positions.entry(file.clone()).or_insert(0);
                    if let Some(line) = content.split_inclusive(separator).nth(*pos) {
                        self.append_queue.push(line.to_string());
                        *pos += 1;
                    }
                }
                Flow::Continue
            }

            Command::WriteFile(file) => {
                self.write_to_file(file, self.pattern_space.len(), self.terminated);
                Flow::Continue
            }

            Command::WriteFirstLine(file) => {
                match self.first_line_end() {
                    Some(end) => self.write_to_file(file, end, true),
                    None => self.write_to_file(file, self.pattern_space.len(), self.terminated),
                }
                Flow::Continue
            }

            Command::Execute(cmd_text) => match cmd_text {
                Some(cmd_str) => {
                    if let Ok(output) = std::process::Command::new("sh")
                        .arg("-c")
                        .arg(to_os(cmd_str))
                        .output()
                    {
                        self.end_line();
                        self.output.extend_from_slice(&output.stdout);
                    }
                    Flow::Continue
                }
                None => {
                    if let Ok(output) = std::process::Command::new("sh")
                        .arg("-c")
                        .arg(to_os(&self.pattern_space))
                        .output()
                    {
                        self.take_output(&output.stdout);
                        self.terminated = true;
                    }
                    Flow::Continue
                }
            },

            Command::Filename => {
                self.end_line();
                let name = Rc::clone(&self.current_filename);
                let sep = if self.null_data { '\0' } else { '\n' };
                self.output.extend(encode(&format!("{name}{sep}")));
                Flow::Continue
            }

            Command::Block(cmds) => {
                let block_offset = range_offset + _all_commands.len();
                let flow = self.execute_commands_with_offset(cmds, block_offset);
                match flow {
                    Flow::Continue => Flow::Continue,
                    other => other, // Propagate Branch, EndOfCycle, Quit, etc.
                }
            }
        }
    }

    fn do_substitute(&mut self, re: &SedRegex, replacement: &str, flags: &SubstFlags) -> bool {
        let input = self.pattern_space.clone();

        // In POSIX mode, \l \u \L \U \E are not case-conversion — treat as literal
        let replacement = if self.posix {
            let mut r = String::new();
            let chars: Vec<char> = replacement.chars().collect();
            let mut i = 0;
            while i < chars.len() {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    match chars[i + 1] {
                        'l' | 'u' | 'L' | 'U' | 'E' => {
                            // In POSIX mode, just output the letter literally
                            r.push(chars[i + 1]);
                            i += 2;
                        }
                        _ => {
                            r.push(chars[i]);
                            r.push(chars[i + 1]);
                            i += 2;
                        }
                    }
                } else {
                    r.push(chars[i]);
                    i += 1;
                }
            }
            r
        } else {
            replacement.to_string()
        };
        let replacement = &replacement;

        if flags.global {
            let result = re.replace_all(&input, |caps: &SedCaptures| {
                build_replacement(caps, replacement)
            });
            if result != input {
                self.pattern_space = result.into_owned();
                return true;
            }
        } else if let Some(nth) = flags.nth {
            let mut count = 0;
            let mut last_end = 0;
            let mut result = String::new();
            let mut replaced = false;

            for (start, end) in re.find_iter(&input) {
                count += 1;
                if count == nth {
                    result.push_str(&input[last_end..start]);
                    if let Some(caps) = re.captures(&input[start..]) {
                        result.push_str(&build_replacement(&caps, replacement));
                    }
                    last_end = end;
                    replaced = true;
                    break;
                }
            }

            if replaced {
                result.push_str(&input[last_end..]);
                self.pattern_space = result;
                return true;
            }
        } else {
            // First match — use find_iter for position, captures for groups
            let matches = re.find_iter(&input);
            if let Some((start, end)) = matches.into_iter().next()
                && let Some(caps) = re.captures(&input[start..])
            {
                let mut result = String::new();
                result.push_str(&input[..start]);
                result.push_str(&build_replacement(&caps, replacement));
                result.push_str(&input[end..]);
                self.pattern_space = result;
                return true;
            }
        }

        false
    }

    const fn separator(&self) -> u8 {
        if self.null_data { b'\0' } else { b'\n' }
    }

    /// What a command printed replaces the pattern space.
    fn take_output(&mut self, output: &[u8]) {
        let text = output.strip_suffix(&[self.separator()]).unwrap_or(output);
        self.pattern_space = decode(text);
    }

    fn write_to_file(&mut self, file: &str, end: usize, terminated: bool) {
        let text = encode(&self.pattern_space[..end]);
        let bytes = self.written.line(file, &text, terminated, self.separator());
        if self.writes_to_stdout && file == "/dev/stdout" {
            self.output.extend(bytes);
        } else if let Err(e) = self.written.write(file, &bytes)
            && !std::mem::replace(&mut self.write_failed, true)
        {
            eprintln!("sed: couldn't write to {file}: {}", crate::fmt_io_err(&e));
        }
    }
}

fn count_commands(commands: &[SedCommand]) -> usize {
    let mut n = commands.len();
    for cmd in commands {
        if let Command::Block(ref inner) = cmd.command {
            n += count_commands(inner);
        }
    }
    n
}

fn build_replacement(caps: &SedCaptures, replacement: &str) -> String {
    let mut result = String::new();
    let chars: Vec<char> = replacement.chars().collect();
    let mut i = 0;

    let mut case_mode: char = '\0';
    let mut next_char_mode: char = '\0';

    let apply_case =
        |s: &str, result: &mut String, case_mode: &mut char, next_char_mode: &mut char| {
            for ch in s.chars() {
                let converted = if *next_char_mode == 'u' {
                    *next_char_mode = '\0';
                    ch.to_uppercase().collect::<String>()
                } else if *next_char_mode == 'l' {
                    *next_char_mode = '\0';
                    ch.to_lowercase().collect::<String>()
                } else if *case_mode == 'U' {
                    ch.to_uppercase().collect::<String>()
                } else if *case_mode == 'L' {
                    ch.to_lowercase().collect::<String>()
                } else {
                    ch.to_string()
                };
                result.push_str(&converted);
            }
        };

    while i < chars.len() {
        if chars[i] == '&' {
            let matched = caps.get(0).unwrap_or("");
            apply_case(matched, &mut result, &mut case_mode, &mut next_char_mode);
            i += 1;
        } else if chars[i] == '\\' && i + 1 < chars.len() {
            match chars[i + 1] {
                '0' => {
                    let matched = caps.get(0).unwrap_or("");
                    apply_case(matched, &mut result, &mut case_mode, &mut next_char_mode);
                    i += 2;
                }
                '1'..='9' => {
                    let n = (chars[i + 1] as u32 - '0' as u32) as usize;
                    if let Some(m) = caps.get(n) {
                        apply_case(m, &mut result, &mut case_mode, &mut next_char_mode);
                    }
                    i += 2;
                }
                'n' => {
                    result.push('\n');
                    i += 2;
                }
                '\\' => {
                    apply_case("\\", &mut result, &mut case_mode, &mut next_char_mode);
                    i += 2;
                }
                '&' => {
                    apply_case("&", &mut result, &mut case_mode, &mut next_char_mode);
                    i += 2;
                }
                'U' => {
                    case_mode = 'U';
                    next_char_mode = '\0';
                    i += 2;
                }
                'L' => {
                    case_mode = 'L';
                    next_char_mode = '\0';
                    i += 2;
                }
                'u' => {
                    next_char_mode = 'u';
                    i += 2;
                }
                'l' => {
                    next_char_mode = 'l';
                    i += 2;
                }
                'E' => {
                    case_mode = '\0';
                    next_char_mode = '\0';
                    i += 2;
                }
                _ => {
                    let s = chars[i + 1].to_string();
                    apply_case(&s, &mut result, &mut case_mode, &mut next_char_mode);
                    i += 2;
                }
            }
        } else {
            let s = chars[i].to_string();
            apply_case(&s, &mut result, &mut case_mode, &mut next_char_mode);
            i += 1;
        }
    }
    result
}
