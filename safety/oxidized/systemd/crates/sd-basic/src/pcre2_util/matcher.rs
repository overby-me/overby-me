//! Runs the instructions, and goes back to the last choice whenever one of them fails.
//!
//! Everything that has to be undone for that is on one stack, also where groups, assertions and calls begin and end. So the
//! depth of a pattern or of its recursions costs memory, which has a limit, but no stack of the program.

use std::cell::Cell;
use std::ops::Range;

use super::program::{Inst, Program, Starts, compile, required_byte, starts};
use super::set::{Bytes, Set};
use super::syntax::{Assertion, Newline, Options, Parser, Verb, is_word};
use super::unicode::{self, Casing, char_at, fold};
use super::{Error, Parse};

const E_MATCH_LIMIT: Error = "match limit exceeded";
const E_DEPTH_LIMIT: Error = "matching depth limit exceeded";
const E_HEAP_LIMIT: Error = "heap limit exceeded";
const E_RECURSION: Error = "nested recursion at the same subject position";
const E_KEEP: Error = "disallowed use of \\K in lookaround";

/// How often to go back, for all starting points together
const MATCH_LIMIT: u32 = 10_000_000;
/// In bytes
const MEMORY_MAX: usize = 20 * 1024 * 1024;
/// What costs time without a step back: so many bytes that were looked at or copied count as one.
const BYTES_PER_STEP: usize = 1024;
/// An instruction takes as long as so many bytes, and so does an entry of the stack.
const BYTES_PER_INST: usize = 16;
/// To find out what goes with a character takes longer.
const BYTES_PER_CHARACTER: usize = 128;
/// The limits are looked at whenever the stack has grown by so many entries.
const CHECK_INTERVAL: usize = 1024;

/// A compiled pattern
pub struct Pattern {
    program: Program,
    starts: Starts,
    /// A match has at least one of these.
    required: Option<Box<Bytes>>,
    options: Options,
    n_groups: usize,
    /// Whether the pattern looks for `\r` or `\n` as such.
    has_newline: bool,
    has_verbs: bool,
}

impl std::fmt::Debug for Pattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Pattern({} instructions)", self.program.code.len())
    }
}

/// What to do to go back to where there was a choice. `pc` is always the place to go on at.
enum Undo {
    Branch {
        pc: usize,
        at: usize,
    },
    /// The next one of a group with alternatives
    Alternative {
        pc: usize,
        at: usize,
        is_called: bool,
    },
    /// The last one of such a group, which ends there
    LastAlternative {
        end: usize,
        is_called: bool,
    },
    /// A greedy loop: gives back one character after the other, down to `low`.
    Shorten {
        pc: usize,
        low: usize,
        at: usize,
    },
    /// The same with whole graphemes
    ShortenGraphemes {
        pc: usize,
        low: usize,
        at: usize,
    },
    /// A lazy loop: takes one more character, up to `n`.
    Extend {
        pc: usize,
        at: usize,
        n: usize,
    },
    /// A branch of a lookbehind: moves back by less, up to `last`.
    Closer {
        pc: usize,
        at: usize,
        last: usize,
    },
    /// What a group matched before
    Group {
        group: usize,
        from: usize,
        to: usize,
    },
    Open {
        group: usize,
        old: usize,
    },
    Mark {
        mark: usize,
        old: usize,
    },
    /// All of those three, after a call
    Registers(Box<Registers>),
    /// A positive assertion at that instruction held. Its next branch, for `(*THEN)`, or 0
    Held {
        pc: usize,
        at: usize,
        next: usize,
    },
    /// A context begins.
    Enter,
    /// It ends, but there are choices left in it.
    Leave(usize),
    Call,
    Return(usize),
    End(usize),
    /// A verb with an effect, at that instruction
    Verb {
        pc: usize,
        at: usize,
    },
    /// `(*MARK)`
    Name {
        pc: usize,
        at: usize,
    },
}

#[derive(Clone)]
struct Registers {
    /// Where each group begins and ends. The first is the match, of which only the beginning is there. `\K` moves it.
    groups: Vec<(usize, usize)>,
    /// Where each group begins that is not closed yet
    opens: Vec<usize>,
    marks: Vec<usize>,
}

/// An assertion or another group that is matched on its own
struct Context {
    /// Of the instruction
    pc: usize,
    at: usize,
    /// How long the stack was before
    base: usize,
    outer: usize,
    call: usize,
    n_calls: usize,
    /// The end of the subject outside of it
    end: usize,
}

struct Call {
    /// Of a copy of the registers, in bytes
    cost: usize,
    group: usize,
    /// The list of groups whose contents are not lost
    keep: usize,
    next: usize,
    at: usize,
    last_used: usize,
    base: usize,
    outer: usize,
    context: usize,
    n_contexts: usize,
    registers: Registers,
}

/// What a verb does once the matcher goes back to it
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind<'a> {
    Commit,
    Prune,
    Skip(usize),
    /// To a mark
    SkipTo(&'a [u8]),
    Then,
}

/// For positions, and for the current context or call
const UNSET: usize = usize::MAX;

struct State {
    undo: Vec<Undo>,
    r: Registers,
    contexts: Vec<Context>,
    context: usize,
    calls: Vec<Call>,
    call: usize,
    /// Of the subject
    end: usize,
    steps: u32,
    /// What did not count as a step yet, in bytes
    work: usize,
    /// How long the stack may become until the limits are looked at
    next_check: usize,
    /// So many `Undo::Registers` there are
    n_registers: usize,
    /// So many verbs that skip to a mark were passed, and so many of the first ones have no effect.
    n_skips: usize,
    /// How far anything has looked
    last_used: usize,
    ignored_skips: usize,
    /// So many characters that flags are made of come right before a position. That does not change while one goes forward and back.
    flags: (usize, usize),
}

impl State {
    fn charge(&mut self, bytes: usize) {
        self.work = self.work.saturating_add(bytes);
    }

    /// After so many instructions the last one did not match.
    fn step_back(&mut self, n: usize) {
        self.charge(n * BYTES_PER_INST);
        let steps = u32::try_from(self.work / BYTES_PER_STEP).unwrap_or(u32::MAX);
        self.steps = self.steps.saturating_add(1).saturating_add(steps);
        self.work %= BYTES_PER_STEP;
    }

    fn capture(&mut self, group: usize, from: usize, to: usize) {
        let new = (from, to);
        let (from, to) = std::mem::replace(&mut self.r.groups[group], new);
        self.undo.push(Undo::Group { group, from, to });
    }

    fn enter(&mut self, pc: usize, at: usize) {
        self.contexts.push(Context {
            pc,
            at,
            base: self.undo.len(),
            outer: self.context,
            call: self.call,
            n_calls: self.calls.len(),
            end: self.end,
        });
        self.context = self.contexts.len() - 1;
        self.undo.push(Undo::Enter);
    }

    fn set_end(&mut self, end: usize) {
        let old = std::mem::replace(&mut self.end, end);
        self.undo.push(Undo::End(old));
    }

    /// Takes back what an entry of the stack stands for. Choices are lost.
    fn restore(&mut self, u: Undo) {
        match u {
            Undo::Group { group, from, to } => self.r.groups[group] = (from, to),
            Undo::Open { group, old } => self.r.opens[group] = old,
            Undo::Mark { mark, old } => self.r.marks[mark] = old,
            Undo::Registers(old) => {
                self.r = *old;
                self.n_registers -= 1;
            }
            Undo::Enter => {
                self.leave();
            }
            Undo::Leave(old) => self.context = old,
            Undo::Call => {
                self.uncall();
            }
            Undo::Return(old) => self.call = old,
            Undo::End(old) => self.end = old,
            _ => {}
        }
    }

    /// Before `Undo::Enter`
    fn leave(&mut self) -> Option<Context> {
        let c = self.contexts.pop()?;
        self.context = c.outer;
        Some(c)
    }

    /// Before `Undo::Call`
    fn uncall(&mut self) -> Option<Call> {
        let c = self.calls.pop()?;
        self.call = c.outer;
        Some(c)
    }

    fn undo_to(&mut self, base: usize) {
        while self.undo.len() > base {
            if let Some(u) = self.undo.pop() {
                self.restore(u);
            }
        }
    }

    /// Forgets about the choices since `base`, but not about how to restore the registers.
    fn commit(&mut self, base: usize) {
        let mut keep = base;
        self.charge((self.undo.len() - base) * BYTES_PER_INST);
        for i in base..self.undo.len() {
            if matches!(
                self.undo[i],
                Undo::Group { .. } | Undo::Open { .. } | Undo::Mark { .. } | Undo::Registers(_)
            ) {
                self.undo.swap(keep, i);
                keep += 1;
            }
        }
        self.undo.truncate(keep);
    }

    /// The next branch of the current context, or 0 if this is the last one
    fn next_branch(&self, code: &[Inst]) -> usize {
        let c = &self.contexts[self.context];
        let has_branches = match code[c.pc] {
            Inst::Look { has_branches, .. } | Inst::Scan { has_branches, .. } => has_branches,
            _ => false,
        };
        // `Undo::End` comes before it for these.
        let is_scan = matches!(code[c.pc], Inst::Scan { .. });
        match self.undo.get(c.base + 1 + usize::from(is_scan)) {
            Some(Undo::Alternative { pc, .. }) if has_branches => *pc,
            _ => 0,
        }
    }

    /// Ends the current context for good. Returns where it began.
    fn finish_context(&mut self) -> usize {
        let i = self.context;
        let c = &self.contexts[i];
        let (at, base, n_calls) = (c.at, c.base, c.n_calls);
        (self.context, self.call, self.end) = (c.outer, c.call, c.end);
        self.commit(base);
        self.contexts.truncate(i);
        self.calls.truncate(n_calls);
        at
    }

    /// Goes back to after the call. The registers are as before, except for the groups that the call keeps.
    fn return_from_call(&mut self, lists: &[Vec<usize>]) -> usize {
        let c = &self.calls[self.call];
        let mut r = c.registers.clone();
        self.work = self.work.saturating_add(c.cost);
        for group in std::iter::once(&0).chain(&lists[c.keep]) {
            r.groups[*group] = self.r.groups[*group];
        }
        let (next, outer) = (c.next, c.outer);
        self.undo.push(Undo::Return(self.call));
        self.call = outer;
        self.replace_registers(r);
        next
    }

    fn replace_registers(&mut self, r: Registers) {
        let old = std::mem::replace(&mut self.r, r);
        self.undo.push(Undo::Registers(Box::new(old)));
        self.n_registers += 1;
        self.next_check = 0;
    }

    /// The same for `(*ACCEPT)`: there is no way back into the call.
    fn leave_call(&mut self) -> usize {
        let i = self.call;
        let c = &self.calls[i];
        let mut r = c.registers.clone();
        r.groups[0] = self.r.groups[0];
        let (next, base, n_contexts) = (c.next, c.base, c.n_contexts);
        (self.context, self.call) = (c.context, c.outer);
        self.commit(base);
        self.calls.truncate(i);
        self.contexts.truncate(n_contexts);
        self.replace_registers(r);
        next
    }
}

enum Outcome {
    /// Where it ends
    Match(usize),
    NoMatch,
    /// Not at all, wherever it starts
    Never,
    /// Not before this position
    After(usize),
    /// Again, but the verbs that skip to a mark have no effect so far.
    Again,
}

/// Where to go on: the instruction, and the position in the subject
type Next = Option<(usize, usize)>;

impl Pattern {
    /// The error is PCRE2's description of it.
    pub fn new(pattern: &[u8], caseless: bool) -> Parse<Self> {
        let syntax = Parser::parse(pattern, caseless)?;
        Ok(Self {
            program: compile(&syntax)?,
            starts: starts(&syntax),
            required: required_byte(&syntax),
            options: syntax.options,
            n_groups: syntax.n_groups,
            has_newline: syntax.has_newline,
            has_verbs: syntax.has_verbs,
        })
    }

    /// Where the first match is. An error is about the resources that it would take to find out.
    pub fn find(&self, subject: &[u8]) -> Parse<Option<Range<usize>>> {
        let groups = self.find_groups(subject)?;
        Ok(groups.map(|g| g[0].0..g[0].1))
    }

    /// The same with what each group has matched. Those that have not are `UNSET`.
    pub(super) fn find_groups(&self, subject: &[u8]) -> Parse<Option<Vec<(usize, usize)>>> {
        let utf = self.options.utf;
        if utf {
            unicode::check_utf8(subject)?;
        }
        let last = match &self.required {
            Some(set) => match subject.iter().rposition(|c| set.contains(*c)) {
                Some(n) => n,
                None => return Ok(None),
            },
            None => subject.len(),
        };
        let mut st = State {
            undo: Vec::new(),
            r: Registers {
                groups: vec![(UNSET, UNSET); self.n_groups + 1],
                opens: vec![UNSET; self.n_groups + 1],
                marks: vec![UNSET; self.program.n_marks],
            },
            contexts: Vec::new(),
            context: UNSET,
            calls: Vec::new(),
            call: UNSET,
            end: subject.len(),
            steps: 0,
            work: 0,
            next_check: 0,
            n_registers: 0,
            n_skips: 0,
            last_used: 0,
            ignored_skips: 0,
            flags: (UNSET, 0),
        };
        let newline = self.options.newline;
        let mut start = 0;
        loop {
            match &self.starts {
                Starts::Everywhere => {}
                Starts::Anchored if start > 0 => return Ok(None),
                Starts::Anchored => {}
                Starts::At(set) => match subject[start..].iter().position(|c| set.contains(*c)) {
                    Some(n) => start += n,
                    None => return Ok(None),
                },
                Starts::Lines => {
                    if start > 0 {
                        start = (start..subject.len())
                            .find(|at| newline.ends_at(subject, *at, utf))
                            .unwrap_or(subject.len());
                    }
                    if matches!(newline, Newline::Any | Newline::AnyCrLf)
                        && subject[..start].ends_with(b"\r")
                        && subject[start..].starts_with(b"\n")
                    {
                        start += 1;
                    }
                }
            }
            // Everything else was undone.
            st.r.groups[0].0 = start;
            st.n_skips = 0;
            st.last_used = start;
            let next = match self.run(&mut st, subject, start)? {
                Outcome::Match(end) => {
                    st.r.groups[0].1 = end;
                    return Ok(Some(st.r.groups));
                }
                Outcome::Never => return Ok(None),
                // PCRE2 has only one attempt at an anchored pattern, even for this.
                Outcome::Again if matches!(self.starts, Starts::Anchored) => return Ok(None),
                Outcome::Again => {
                    st.ignored_skips = st.n_skips;
                    continue;
                }
                Outcome::NoMatch => start + 1,
                Outcome::After(at) => at.max(start + 1),
            };
            st.ignored_skips = 0;
            start = if utf {
                unicode::boundary(subject, next)
            } else {
                next
            };
            if start > last {
                return Ok(None);
            }
            // Nobody wants a match between the two bytes of a newline, unless the pattern has one of them.
            if !self.has_newline
                && matches!(newline, Newline::CrLf | Newline::Any | Newline::AnyCrLf)
                && subject[..start].ends_with(b"\r")
                && subject[start..].starts_with(b"\n")
            {
                start += 1;
            }
        }
    }

    /// How much memory it takes, in bytes
    pub fn size(&self) -> usize {
        self.program.code.capacity() * size_of::<Inst>()
            + self.program.sets.capacity() * size_of::<Set>()
            + self.program.sets.iter().map(Set::heap_size).sum::<usize>()
    }

    pub fn is_match(&self, subject: &[u8]) -> bool {
        matches!(self.find(subject), Ok(Some(_)))
    }

    /// The character at a position before the end, and the next position
    fn next(&self, s: &[u8], at: usize) -> (u32, usize) {
        if self.options.utf {
            char_at(s, at)
        } else {
            (u32::from(s[at]), at + 1)
        }
    }

    /// Where the character before a position begins, which is not the start
    fn previous(&self, s: &[u8], at: usize) -> usize {
        if self.options.utf {
            unicode::previous(s, at)
        } else {
            at - 1
        }
    }

    fn end_of_grapheme(&self, st: &mut State, s: &[u8], at: usize) -> usize {
        let n = Cell::new(0);
        let next = |s: &[u8], at| {
            n.set(n.get() + 1);
            self.next(s, at)
        };
        let previous = |s: &[u8], at| self.previous(s, at);
        let end = unicode::end_of_grapheme(s, at, next, previous, &mut st.flags);
        st.charge(n.get() * BYTES_PER_CHARACTER);
        end
    }

    fn holds(&self, a: Assertion, s: &[u8], at: usize) -> bool {
        let (newline, utf) = (self.options.newline, self.options.utf);
        let boundary = || {
            let before = at > 0 && is_word(s[at - 1]);
            before != (at < s.len() && is_word(s[at]))
        };
        let unicode_boundary = || {
            let word = unicode::category_mask(&["L", "N", "Mn", "Pc"]);
            let is_word = |at| unicode::has_category(self.next(s, at).0, word);
            (at > 0 && is_word(self.previous(s, at))) != (at < s.len() && is_word(at))
        };
        match a {
            Assertion::Start => at == 0,
            Assertion::LineStart => at == 0 || (at < s.len() && newline.ends_at(s, at, utf)),
            Assertion::End => {
                let n = newline.at(s, at, utf);
                at == s.len() || n > 0 && at + n == s.len()
            }
            Assertion::LineEnd => at == s.len() || newline.at(s, at, utf) > 0,
            Assertion::VeryEnd => at == s.len(),
            Assertion::WordBoundary => boundary(),
            Assertion::NoWordBoundary => !boundary(),
            Assertion::UnicodeWordBoundary => unicode_boundary(),
            Assertion::NoUnicodeWordBoundary => !unicode_boundary(),
        }
    }

    /// The first group of a list that is set
    fn first_set(&self, st: &mut State, list: usize) -> Next {
        let list = &self.program.lists[list];
        st.charge(list.len());
        list.iter()
            .map(|n| st.r.groups[*n])
            .find(|(from, _)| *from != UNSET)
    }

    fn check_limits(&self, st: &mut State) -> Parse<()> {
        let registers = size_of::<usize>() * (self.n_groups * 3 + 12 + self.program.n_marks);
        let memory = st.undo.len() * size_of::<Undo>()
            + st.contexts.len() * size_of::<Context>()
            + st.calls.len() * (size_of::<Call>() + registers)
            + st.n_registers * registers;
        let max = (self.options.limit_heap)
            .map_or(MEMORY_MAX, |n| (n as usize).saturating_mul(1024))
            .min(MEMORY_MAX);
        if memory > max {
            return Err(E_HEAP_LIMIT);
        }
        let mut next = st.undo.len() + CHECK_INTERVAL;
        if let Some(n) = self.options.limit_depth {
            if st.undo.len() > n as usize {
                return Err(E_DEPTH_LIMIT);
            }
            next = next.min(n as usize);
        }
        st.next_check = next;
        Ok(())
    }

    /// Tries to match at `at`. If it does not, the state is as before.
    fn run(&self, st: &mut State, s: &[u8], at: usize) -> Parse<Outcome> {
        let limit = self.options.limit_match.unwrap_or(MATCH_LIMIT);
        let limit = limit.min(MATCH_LIMIT);
        let (mut pc, mut at) = (0, at);
        let mut n = 0;
        loop {
            n += 1;
            let next = match &self.program.code[pc] {
                Inst::Match | Inst::Accept(false) if st.call == UNSET => {
                    let start = st.r.groups[0].0;
                    if start > at {
                        return Err(E_KEEP);
                    }
                    let o = &self.options;
                    let is_refused =
                        start == at && (o.not_empty || o.not_empty_at_start && at == 0);
                    if !is_refused {
                        return Ok(Outcome::Match(at));
                    }
                    None
                }
                // The rest of the instructions is in a function of its own, for the common ones to be fast.
                Inst::Byte(c) => (s[..st.end].get(at) == Some(c)).then_some((pc + 1, at + 1)),
                Inst::Set(set) => self
                    .one_of(&s[..st.end], at, &self.program.sets[*set])
                    .map(|at| (pc + 1, at)),
                Inst::Call { group, entry, keep } => {
                    self.call(st, *group, *keep, pc, at)?;
                    Some((*entry, at))
                }
                inst => self.step(inst, st, &s[..st.end], pc, at),
            };
            if st.undo.len() >= st.next_check {
                self.check_limits(st)?;
            }
            if let Some(next) = next {
                (pc, at) = next;
                continue;
            }
            st.step_back(std::mem::take(&mut n));
            st.last_used = st.last_used.max(at);
            if st.steps > limit {
                return Err(E_MATCH_LIMIT);
            }
            match self.go_back(st, s) {
                Ok(next) => (pc, at) = next,
                Err(outcome) => return Ok(outcome),
            }
        }
    }

    /// The next position if the character at this one is in the set
    fn one_of(&self, s: &[u8], at: usize, set: &Set) -> Option<usize> {
        match s.get(at)? {
            c if !self.options.utf || c.is_ascii() => set.contains_byte(*c).then_some(at + 1),
            _ => {
                let (c, next) = char_at(s, at);
                set.contains(c).then_some(next)
            }
        }
    }

    /// Where the same text as at `there` ends, if it only differs in case
    fn same_but_for_case(
        &self,
        s: &[u8],
        mut there: Range<usize>,
        mut at: usize,
        casing: Casing,
    ) -> Option<usize> {
        if !self.options.utf && !self.options.ucp {
            let here = s.get(at..at + there.len())?;
            let is_same = here.eq_ignore_ascii_case(&s[there]);
            return is_same.then_some(at + here.len());
        }
        // The two can have different lengths.
        while there.start < there.end {
            if at >= s.len() {
                return None;
            }
            let (a, next_there) = self.next(s, there.start);
            let (b, next) = self.next(s, at);
            if a != b && fold(a, casing) != fold(b, casing) {
                return None;
            }
            (there.start, at) = (next_there, next);
        }
        Some(at)
    }

    /// Runs one instruction. `None` if it does not match.
    fn step(&self, inst: &Inst, st: &mut State, s: &[u8], pc: usize, at: usize) -> Next {
        let pc_after = pc + 1;
        match inst {
            Inst::Many {
                set,
                min,
                max,
                lazy,
            } => self.many(st, s, (pc, at), *set, *min..*max, *lazy),
            Inst::NotNewline => {
                let is_one = at < s.len() && self.options.newline.at(s, at, self.options.utf) == 0;
                is_one.then(|| (pc + 1, self.next(s, at).1))
            }
            Inst::AnyByte => (at < s.len()).then_some((pc + 1, at + 1)),
            Inst::Grapheme | Inst::ManyGraphemes(..) | Inst::ScriptRun(_) => {
                self.step_of_characters(inst, st, s, pc, at)
            }
            Inst::Split(first, second) => {
                st.undo.push(Undo::Branch { pc: *second, at });
                Some((*first, at))
            }
            Inst::Branch { next, is_outermost } => {
                let is_called = *is_outermost && matches!(st.undo.last(), Some(Undo::Call));
                let pc = *next;
                st.undo.push(Undo::Alternative { pc, at, is_called });
                Some((pc_after, at))
            }
            Inst::LastBranch { end, is_outermost } => {
                let is_called = *is_outermost && matches!(st.undo.last(), Some(Undo::Call));
                let end = *end;
                st.undo.push(Undo::LastAlternative { end, is_called });
                Some((pc_after, at))
            }
            Inst::Jump(to) => Some((*to, at)),
            Inst::Open(group) => {
                let old = std::mem::replace(&mut st.r.opens[*group], at);
                st.undo.push(Undo::Open { group: *group, old });
                Some((pc + 1, at))
            }
            Inst::Close(group) => {
                if st.calls.get(st.call).is_some_and(|c| c.group == *group) {
                    return Some((st.return_from_call(&self.program.lists), at));
                }
                st.capture(*group, st.r.opens[*group], at);
                Some((pc + 1, at))
            }
            Inst::CloseEarly(group) => {
                if st.call == UNSET {
                    st.capture(*group, st.r.opens[*group], at);
                }
                Some((pc + 1, at))
            }
            Inst::Keep => {
                st.capture(0, at, UNSET);
                Some((pc + 1, at))
            }
            Inst::Mark(mark) => {
                let old = std::mem::replace(&mut st.r.marks[*mark], at);
                st.undo.push(Undo::Mark { mark: *mark, old });
                Some((pc + 1, at))
            }
            Inst::ExitIfEmpty(mark, exit) => {
                let is_empty = st.r.marks[*mark] == at;
                Some((if is_empty { *exit } else { pc + 1 }, at))
            }
            Inst::Assertion(a) => self.holds(*a, s, at).then_some((pc + 1, at)),
            Inst::Backreference(list, casing) => {
                let (from, to) = self.first_set(st, *list)?;
                let there = s.get(from..to)?;
                st.charge(there.len());
                let at = match casing {
                    Some(casing) => self.same_but_for_case(s, from..to, at, *casing)?,
                    None if s[at..].starts_with(there) => at + there.len(),
                    None => return None,
                };
                Some((pc + 1, at))
            }
            Inst::UnlessGroup(list, otherwise) => {
                let is_set = self.first_set(st, *list).is_some();
                Some((if is_set { pc + 1 } else { *otherwise }, at))
            }
            Inst::UnlessCalled(list, otherwise) => {
                let list = &self.program.lists[*list];
                st.charge(list.len());
                let is_called = (st.calls.get(st.call))
                    .is_some_and(|c| list.is_empty() || list.contains(&c.group));
                Some((if is_called { pc + 1 } else { *otherwise }, at))
            }
            Inst::Atomic | Inst::Look { .. } => {
                st.enter(pc, at);
                Some((pc + 1, at))
            }
            Inst::Back(max, min) => {
                let (mut from, mut last, mut n) = (at, at, 0);
                while n < *max && from > 0 {
                    from = self.previous(s, from);
                    n += 1;
                    if n == *min {
                        last = from;
                    }
                }
                st.charge(at - from);
                if n < *min {
                    return None;
                }
                if n > *min {
                    st.undo.push(Undo::Closer {
                        pc: pc + 1,
                        at: from,
                        last,
                    });
                }
                Some((pc + 1, from))
            }
            Inst::Return => (at == st.contexts[st.context].at).then_some((pc + 1, at)),
            Inst::Scan { groups, .. } => self.first_set(st, *groups).map(|(from, to)| {
                st.enter(pc, at);
                st.set_end(to);
                (pc + 1, from)
            }),
            Inst::End => self.end_context(st, pc, at, false),
            Inst::Accept(true) => {
                // Out of all groups and calls up to an assertion. There is none if only a part of it was called.
                while st.context != UNSET
                    && matches!(self.program.code[st.contexts[st.context].pc], Inst::Atomic)
                {
                    st.context = st.contexts[st.context].outer;
                }
                if st.context == UNSET {
                    return Some((st.leave_call(), at));
                }
                self.end_context(st, pc, at, true)
            }
            Inst::Accept(false) => Some((st.leave_call(), at)),
            Inst::Verb(verb) => {
                match verb {
                    Verb::Mark(_) => st.undo.push(Undo::Name { pc, at }),
                    Verb::SkipTo(_) => {
                        st.n_skips += 1;
                        if st.n_skips > st.ignored_skips {
                            st.undo.push(Undo::Verb { pc, at });
                        }
                    }
                    _ => st.undo.push(Undo::Verb { pc, at }),
                }
                Some((pc + 1, at))
            }
            Inst::Match => Some((st.return_from_call(&self.program.lists), at)),
            Inst::Fail | Inst::Byte(_) | Inst::Set(_) | Inst::Call { .. } => None,
        }
    }

    /// `step()` for what is more than one character
    fn step_of_characters(
        &self,
        inst: &Inst,
        st: &mut State,
        s: &[u8],
        pc: usize,
        at: usize,
    ) -> Next {
        match inst {
            Inst::Grapheme if at < s.len() => Some((pc + 1, self.end_of_grapheme(st, s, at))),
            Inst::ManyGraphemes(min, max) => {
                let (mut low, mut at, mut n) = (at, at, 0);
                while n < *max && at < s.len() {
                    at = self.end_of_grapheme(st, s, at);
                    n += 1;
                    if n == *min {
                        low = at;
                    }
                }
                if n < *min {
                    return None;
                }
                if at > low {
                    st.undo.push(Undo::ShortenGraphemes {
                        pc: pc + 1,
                        low,
                        at,
                    });
                }
                Some((pc + 1, at))
            }
            Inst::ScriptRun(mark) => {
                let run = s.get(st.r.marks[*mark]..at)?;
                st.charge(run.len());
                unicode::is_script_run(run).then_some((pc + 1, at))
            }
            _ => None,
        }
    }

    fn many(
        &self,
        st: &mut State,
        s: &[u8],
        (pc, at): (usize, usize),
        set: usize,
        Range {
            start: min,
            end: max,
        }: Range<usize>,
        lazy: bool,
    ) -> Next {
        let set = &self.program.sets[set];
        let wanted = if lazy { min } else { max };
        let start = at;
        // Where there are `min` of them, and all
        let (low, at, n) = if self.options.utf {
            let (mut low, mut at, mut n) = (at, at, 0);
            while n < wanted
                && let Some(next) = self.one_of(s, at, set)
            {
                at = next;
                n += 1;
                if n == min {
                    low = at;
                }
            }
            (low, at, n)
        } else {
            let all = &s[at..s.len().min(at.saturating_add(wanted))];
            let n = (all.iter().position(|c| !set.contains_byte(*c))).unwrap_or(all.len());
            (at.saturating_add(min), at + n, n)
        };
        st.charge(at - start);
        if n < min {
            return None;
        }
        let pc = pc + 1;
        if lazy {
            if at < s.len() && n < max {
                st.undo.push(Undo::Extend { pc, at, n: max - n });
            }
        } else if at > low {
            st.undo.push(Undo::Shorten { pc, low, at });
            // Straight to the first place where it can go on
            if matches!(&self.program.code[pc], Inst::Byte(c) if s.get(at) != Some(c)) {
                return None;
            }
        }
        Some((pc, at))
    }

    fn call(&self, st: &mut State, group: usize, keep: usize, pc: usize, at: usize) -> Parse<()> {
        let mut outer = st.calls.get(st.call);
        while let Some(c) = outer {
            if c.group == group {
                if (c.at, c.last_used) == (at, st.last_used) {
                    return Err(E_RECURSION);
                }
                break;
            }
            outer = st.calls.get(c.outer);
        }
        let registers = 3 * st.r.opens.len() + st.r.marks.len();
        let cost = size_of::<usize>() * registers;
        st.charge(cost);
        st.calls.push(Call {
            cost,
            group,
            keep,
            next: pc + 1,
            at,
            last_used: st.last_used,
            base: st.undo.len(),
            outer: st.call,
            context: st.context,
            n_contexts: st.contexts.len(),
            registers: st.r.clone(),
        });
        st.call = st.calls.len() - 1;
        st.undo.push(Undo::Call);
        st.next_check = 0;
        Ok(())
    }

    /// The contents of the current context match up to `at`.
    fn end_context(&self, st: &mut State, pc: usize, at: usize, is_forced: bool) -> Next {
        st.last_used = st.last_used.max(at);
        let c = &st.contexts[st.context];
        let (look, next, otherwise) = match &self.program.code[c.pc] {
            Inst::Look {
                look,
                next,
                otherwise,
                ..
            } => (Some(look), *next, *otherwise),
            Inst::Scan { next, .. } => (None, *next, None),
            _ => {
                st.finish_context();
                return Some((pc + 1, at));
            }
        };
        if look.is_some_and(|l| l.negative) {
            // As a condition it keeps what it has captured.
            return match otherwise {
                Some(otherwise) => Some((otherwise, st.finish_context())),
                None => {
                    st.undo_to(c.base);
                    None
                }
            };
        }
        if is_forced || look.is_some_and(|l| l.atomic) {
            let pc = c.pc;
            // Neither as a condition nor after `(*ACCEPT)`
            let has_marker = self.has_verbs && !is_forced && otherwise.is_none();
            let next_branch = has_marker.then(|| st.next_branch(&self.program.code));
            let at = st.finish_context();
            if let Some(next) = next_branch {
                st.undo.push(Undo::Held { pc, at, next });
            }
            return Some((next, at));
        }
        let (at, outer, end) = (c.at, c.outer, c.end);
        st.set_end(end);
        st.undo.push(Undo::Leave(st.context));
        st.context = outer;
        Some((next, at))
    }

    /// Undoes everything up to the last choice, and takes the next one. If there is none that was the attempt.
    fn go_back(&self, st: &mut State, s: &[u8]) -> Result<(usize, usize), Outcome> {
        while let Some(u) = st.undo.pop() {
            match u {
                Undo::Branch { pc, at } | Undo::Alternative { pc, at, .. } => return Ok((pc, at)),
                Undo::Shorten { pc, low, at } => {
                    let shorter = match &self.program.code[pc] {
                        Inst::Byte(c) => s[low..at].iter().rposition(|x| x == c).map(|n| low + n),
                        _ => Some(self.previous(s, at)),
                    };
                    let Some(at) = shorter else { continue };
                    if at > low {
                        st.undo.push(Undo::Shorten { pc, low, at });
                    }
                    return Ok((pc, at));
                }
                Undo::ShortenGraphemes { pc, low, at } => {
                    let next = |s: &[u8], at| self.next(s, at);
                    let previous = |s: &[u8], at| self.previous(s, at);
                    let from = unicode::start_of_grapheme(s, low, at, next, previous).max(low);
                    st.charge(at - from);
                    let at = from;
                    if at > low {
                        st.undo.push(Undo::ShortenGraphemes { pc, low, at });
                    }
                    return Ok((pc, at));
                }
                Undo::Extend { pc, at, n } => {
                    // The loop is right before.
                    let Inst::Many { set, .. } = &self.program.code[pc - 1] else {
                        continue;
                    };
                    let set = &self.program.sets[*set];
                    let Some(at) = self.one_of(&s[..st.end], at, set) else {
                        continue;
                    };
                    if at < st.end && n > 1 {
                        st.undo.push(Undo::Extend { pc, at, n: n - 1 });
                    }
                    return Ok((pc, at));
                }
                Undo::Closer { pc, at, last } => {
                    let at = self.next(s, at).1;
                    if at < last {
                        st.undo.push(Undo::Closer { pc, at, last });
                    }
                    return Ok((pc, at));
                }
                Undo::Enter => {
                    if let Some(next) = st.leave().and_then(|c| self.after_failure(&c)) {
                        return Ok(next);
                    }
                }
                Undo::Verb { pc, at } => {
                    if let Some(next) = self.unwind(st, pc, at)? {
                        return Ok(next);
                    }
                }
                u => st.restore(u),
            }
        }
        Err(Outcome::NoMatch)
    }

    /// Where to go on if the contents of a context do not match
    fn after_failure(&self, c: &Context) -> Next {
        match &self.program.code[c.pc] {
            Inst::Look { look, next, .. } if look.negative => Some((*next, c.at)),
            Inst::Look { otherwise, .. } => otherwise.map(|to| (to, c.at)),
            _ => None,
        }
    }

    /// Goes back from a verb at `pc`, past all choices up to where it has no effect any more. `None` if that is like a
    /// failure there.
    fn unwind(&self, st: &mut State, verb_pc: usize, at: usize) -> Result<Next, Outcome> {
        let Inst::Verb(verb) = &self.program.code[verb_pc] else {
            return Ok(None);
        };
        let mut kind = match verb {
            Verb::Commit => Kind::Commit,
            Verb::Skip => Kind::Skip(at),
            Verb::SkipTo(name) => Kind::SkipTo(name),
            Verb::Then => Kind::Then,
            _ => Kind::Prune,
        };
        // A group that was called does not care about verbs from outside.
        let group = st.calls.get(st.call).map(|c| c.group);
        while let Some(u) = st.undo.pop() {
            let is_inside = group == st.calls.get(st.call).map(|c| c.group);
            match u {
                Undo::Alternative { pc, at, is_called } => {
                    if kind == Kind::Then && verb_pc < pc && (is_inside || !is_called) {
                        return Ok(Some((pc, at)));
                    }
                }
                Undo::LastAlternative { end, is_called } => {
                    if kind == Kind::Then && verb_pc < end && (is_inside || !is_called) {
                        return Ok(None);
                    }
                }
                Undo::Name { pc, at } => {
                    if let (Inst::Verb(Verb::Mark(name)), Kind::SkipTo(to)) =
                        (&self.program.code[pc], kind)
                        && name == to
                    {
                        kind = Kind::Skip(at);
                    }
                }
                Undo::Held { pc, at, next } => {
                    // PCRE2 goes on as if the assertion did not hold, so it tries its other branches.
                    if kind == Kind::Then && (is_inside || group.is_none()) {
                        if next == 0 {
                            return Ok(None);
                        }
                        st.enter(pc, at);
                        return Ok(Some((next, at)));
                    }
                }
                Undo::Enter => {
                    let Some(c) = st.leave() else { continue };
                    let is_end = match (&self.program.code[c.pc], kind) {
                        (Inst::Atomic, _) | (_, Kind::SkipTo(_)) => false,
                        (_, Kind::Then) => true,
                        (
                            Inst::Look {
                                look, otherwise, ..
                            },
                            _,
                        ) => look.negative || otherwise.is_some(),
                        _ => false,
                    };
                    if is_end {
                        return Ok(self.after_failure(&c));
                    }
                }
                Undo::Call => {
                    if st.uncall().map(|c| c.group) == group {
                        return Ok(None);
                    }
                }
                u => st.restore(u),
            }
        }
        Err(match kind {
            Kind::Prune | Kind::Then => Outcome::NoMatch,
            Kind::Commit => Outcome::Never,
            Kind::Skip(at) => Outcome::After(at),
            Kind::SkipTo(_) => Outcome::Again,
        })
    }
}
