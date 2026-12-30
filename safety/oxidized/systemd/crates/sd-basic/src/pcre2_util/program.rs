//! Turns a pattern into instructions for the matcher.

use std::collections::HashMap;

use super::set::{Bytes, Set};
use super::syntax::{
    Assertion, E_GROUP_TOO_BIG, E_KEEP_IN_LOOK, E_NO_SUCH_GROUP, GROUP_MAX, Greed, Look, Node,
    Reference, Syntax, Test, Verb,
};
use super::unicode::Casing;
use super::{E_TOO_LARGE, Error, Parse};

const E_LOOKBEHIND: Error = "length of lookbehind assertion is not limited";
const E_CONDITION_BRANCHES: Error = "conditional subpattern contains more than two branches";
const E_DEFINE_BRANCHES: Error = "DEFINE subpattern contains more than one branch";
const E_LOOKBEHIND_BYTE: Error = "\\C is not allowed in a lookbehind assertion in UTF-8 mode";
const E_LOOKBEHIND_COMPLICATED: Error = "lookbehind is too complicated";
const E_LOOKBEHIND_LONG: Error = "lookbehind assertion is too long";
const E_LOOKBEHIND_BRANCH: Error = "branch too long in variable-length lookbehind assertion";

const LOOKBEHIND_MAX: usize = 65535;
/// Of a branch whose length is not fixed
const VARIABLE_LOOKBEHIND_MAX: usize = 255;
const PROGRAM_MAX: usize = 1 << 17;

pub enum Inst {
    Byte(u8),
    /// A byte, or a character in UTF-8
    Set(usize),
    NotNewline,
    AnyByte,
    Grapheme,
    /// A set repeated: the only loop that most patterns have, and the one that needs no stack entry per round
    Many {
        set: usize,
        min: usize,
        max: usize,
        lazy: bool,
    },
    /// The same for `\X`, but greedy
    ManyGraphemes(usize, usize),
    /// Tries the first, then the second.
    Split(usize, usize),
    /// Goes on, and if that fails to the next branch of the group.
    Branch {
        next: usize,
        /// Whether a call of a group leads here
        is_outermost: bool,
    },
    /// The last branch of a group begins here and ends there. Only where this matters for `(*THEN)`.
    LastBranch {
        end: usize,
        is_outermost: bool,
    },
    Jump(usize),
    Fail,
    /// Where a capturing group begins
    Open(usize),
    /// Where it ends, or where a call of it returns
    Close(usize),
    /// Before `(*ACCEPT)`: its group is still open.
    CloseEarly(usize),
    Keep,
    /// Records the position in a register.
    Mark(usize),
    /// Fails unless everything since the mark can be of one script.
    ScriptRun(usize),
    /// Goes there if nothing was matched since the mark, which would go on forever.
    ExitIfEmpty(usize, usize),
    Assertion(Assertion),
    /// To the first group of the list that is set
    Backreference(usize, Option<Casing>),
    /// Goes there unless a group of the list is set.
    UnlessGroup(usize, usize),
    /// Goes there unless a group of the list is being called, or any with an empty list.
    UnlessCalled(usize, usize),
    /// What follows up to `End` is matched once and for all.
    Atomic,
    /// The same, and then the position is as before. Goes to `next`, or to `otherwise` if there is one and the assertion
    /// does not hold.
    Look {
        look: Look,
        next: usize,
        otherwise: Option<usize>,
        /// Whether it begins with a branch of its own
        has_branches: bool,
    },
    /// Moves back by at most and at least so many characters, in a lookbehind.
    Back(usize, usize),
    /// Fails if the position is not the one before that.
    Return,
    /// Matches up to `End` within the first group of the list that is set.
    Scan {
        groups: usize,
        next: usize,
        has_branches: bool,
    },
    End,
    /// `keep` is the list of groups whose contents are not lost.
    Call {
        group: usize,
        entry: usize,
        keep: usize,
    },
    /// Whether it is in an assertion
    Accept(bool),
    Verb(Verb),
    /// The end of the pattern
    Match,
}

pub struct Program {
    pub code: Vec<Inst>,
    pub sets: Vec<Set>,
    /// Of groups
    pub lists: Vec<Vec<usize>>,
    pub n_marks: usize,
}

struct Compiler<'a> {
    syntax: &'a Syntax,
    /// The first group of each number
    groups: Vec<Option<&'a Node>>,
    /// Where they are in the code, once that is known
    entries: Vec<usize>,
    program: Program,
    known_sets: HashMap<Set, usize>,
    known_lists: HashMap<Vec<usize>, usize>,
    names: HashMap<&'a [u8], Vec<usize>>,
    /// The capturing groups around this position, and in how many assertions each is
    open: Vec<(usize, usize)>,
    looking: usize,
    has_then: bool,
    behind: Behind,
    /// An error that others come before
    late_error: Option<Error>,
}

pub fn compile(syntax: &Syntax) -> Parse<Program> {
    let mut c = Compiler {
        syntax,
        groups: vec![None; syntax.n_groups + 1],
        entries: vec![usize::MAX; syntax.n_groups + 1],
        program: Program {
            code: Vec::new(),
            sets: Vec::new(),
            lists: Vec::new(),
            n_marks: 0,
        },
        known_sets: HashMap::new(),
        known_lists: HashMap::new(),
        names: HashMap::new(),
        open: Vec::new(),
        looking: 0,
        has_then: false,
        behind: Behind::new(),
        late_error: None,
    };
    for (name, n) in &syntax.names {
        c.names.entry(name).or_default().push(*n);
    }
    c.groups[0] = Some(&syntax.node);
    c.entries[0] = 0;
    visit(&syntax.node, &mut |n| match n {
        Node::Capture(n, body) if c.groups[*n].is_none() => c.groups[*n] = Some(body),
        Node::Verb(Verb::Then) => c.has_then = true,
        _ => {}
    });
    let mut lengths = Lengths {
        groups: &c.groups,
        names: &c.names,
        syntax,
        known: vec![None; syntax.n_groups + 1],
        inside: Vec::new(),
        behind: Behind::new(),
        n: 0,
    };
    lengths.lookbehinds(&syntax.node)?;
    c.behind = lengths.behind;
    c.body(&syntax.node)?;
    c.push(Inst::Match)?;
    if let Some(e) = c.late_error {
        return Err(e);
    }
    for i in &mut c.program.code {
        if let Inst::Call { group, entry, .. } = i {
            *entry = c.entries[*group];
        }
    }
    c.program.code.shrink_to_fit();
    Ok(c.program)
}

fn children(node: &Node) -> Vec<&Node> {
    match node {
        Node::Cat(nodes) | Node::Alt(nodes) => nodes.iter().collect(),
        Node::Capture(_, n)
        | Node::Atomic(n)
        | Node::ScriptRun(n)
        | Node::Look(_, n)
        | Node::Scan(_, n)
        | Node::Repeat { node: n, .. } => vec![n],
        Node::Condition(test, branches) => match &**test {
            Test::Look(_, n) => std::iter::once(n).chain(branches).collect(),
            _ => branches.iter().collect(),
        },
        _ => Vec::new(),
    }
}

/// Calls `f` for all nodes, those that are around others first.
fn visit<'a>(node: &'a Node, f: &mut impl FnMut(&'a Node)) {
    f(node);
    children(node).into_iter().for_each(|n| visit(n, f));
}

fn branches_of(node: &Node) -> &[Node] {
    match node {
        Node::Alt(branches) => branches,
        node => std::slice::from_ref(node),
    }
}

impl<'a> Compiler<'a> {
    fn push(&mut self, i: Inst) -> Parse<usize> {
        if self.program.code.len() >= PROGRAM_MAX {
            return Err(E_TOO_LARGE);
        }
        self.program.code.push(i);
        Ok(self.here() - 1)
    }

    fn here(&self) -> usize {
        self.program.code.len()
    }

    fn set(&mut self, s: &Set) -> usize {
        let sets = &mut self.program.sets;
        if let Some(n) = self.known_sets.get(s) {
            return *n;
        }
        self.known_sets.insert(s.clone(), sets.len());
        sets.push(s.clone());
        sets.len() - 1
    }

    fn list(&mut self, groups: Vec<usize>) -> usize {
        let lists = &mut self.program.lists;
        if let Some(n) = self.known_lists.get(&groups) {
            return *n;
        }
        self.known_lists.insert(groups.clone(), lists.len());
        lists.push(groups);
        lists.len() - 1
    }

    /// The numbers of a group, of which there are several if groups share a name.
    fn resolve(&self, r: &Reference) -> Parse<Vec<usize>> {
        let all = match r {
            Reference::Number(n) => vec![*n],
            Reference::Name(name) => self.names.get(&name[..]).cloned().unwrap_or_default(),
        };
        if all.is_empty() || all.iter().any(|n| *n > self.syntax.n_groups) {
            Err(E_NO_SUCH_GROUP)
        } else {
            Ok(all)
        }
    }

    fn resolve_all(&self, list: &[Reference]) -> Parse<Vec<usize>> {
        let mut all = Vec::new();
        for r in list {
            all.extend(self.resolve(r)?);
        }
        Ok(all)
    }

    fn look(&mut self, look: Look, body: &'a Node) -> Parse<usize> {
        let at = self.push(Inst::Fail)?;
        self.looking += 1;
        if look.behind {
            self.behind(body)?;
        } else {
            self.node(body)?;
        }
        self.looking -= 1;
        self.push(Inst::End)?;
        self.program.code[at] = Inst::Look {
            look,
            next: self.here(),
            otherwise: None,
            has_branches: matches!(body, Node::Alt(_)),
        };
        Ok(at)
    }

    fn behind(&mut self, body: &'a Node) -> Parse<()> {
        self.branches(branches_of(body), false, |c, b| {
            let lengths = c.behind.get(&std::ptr::from_ref(b)).copied();
            let (min, max) = lengths.unwrap_or_default();
            c.push(Inst::Back(max, min))?;
            c.node(b)?;
            if min < max {
                c.push(Inst::Return)?;
            }
            Ok(())
        })
    }

    fn branches(
        &mut self,
        branches: &'a [Node],
        is_outermost: bool,
        mut f: impl FnMut(&mut Self, &'a Node) -> Parse<()>,
    ) -> Parse<()> {
        let mut jumps = Vec::new();
        for (i, b) in branches.iter().enumerate() {
            if i + 1 < branches.len() {
                let at = self.push(Inst::Fail)?;
                f(self, b)?;
                jumps.push(self.push(Inst::Fail)?);
                let next = self.here();
                self.program.code[at] = Inst::Branch { next, is_outermost };
            } else if self.has_then && branches.len() > 1 {
                let at = self.push(Inst::Fail)?;
                f(self, b)?;
                let end = self.here();
                self.program.code[at] = Inst::LastBranch { end, is_outermost };
            } else {
                f(self, b)?;
            }
        }
        for j in jumps {
            self.program.code[j] = Inst::Jump(self.here());
        }
        Ok(())
    }

    /// Of a group that can be called
    fn body(&mut self, node: &'a Node) -> Parse<()> {
        self.branches(branches_of(node), true, |c, b| c.node(b))
    }

    fn node(&mut self, node: &'a Node) -> Parse<()> {
        match node {
            Node::Empty => {}
            Node::Char(c) => {
                let mut buffer = [0; 4];
                let bytes = encoded(*c, self.syntax.options.utf, &mut buffer);
                for b in bytes {
                    self.push(Inst::Byte(*b))?;
                }
            }
            Node::AnyByte => {
                self.push(Inst::AnyByte)?;
            }
            Node::Set(s) | Node::Class(s) => {
                let s = self.set(s);
                self.push(Inst::Set(s))?;
            }
            Node::NotNewline => {
                self.push(Inst::NotNewline)?;
            }
            Node::Grapheme => {
                self.push(Inst::Grapheme)?;
            }
            Node::Cat(nodes) => nodes.iter().try_for_each(|n| self.node(n))?,
            Node::Alt(branches) => self.branches(branches, false, |c, b| c.node(b))?,
            Node::Capture(n, body) => {
                self.push(Inst::Open(*n))?;
                if self.entries[*n] == usize::MAX {
                    self.entries[*n] = self.here();
                }
                self.open.push((*n, self.looking));
                self.body(body)?;
                self.open.pop();
                self.push(Inst::Close(*n))?;
            }
            Node::Repeat {
                node,
                min,
                max,
                greed,
            } => {
                if *greed == Greed::Possessive {
                    self.push(Inst::Atomic)?;
                }
                self.repeat(node, *min, *max, *greed == Greed::Lazy)?;
                if *greed == Greed::Possessive {
                    self.push(Inst::End)?;
                }
            }
            Node::Look(look, body) => {
                self.look(*look, body)?;
            }
            Node::Atomic(body) => {
                self.push(Inst::Atomic)?;
                self.node(body)?;
                self.push(Inst::End)?;
            }
            Node::ScriptRun(body) => {
                let mark = self.new_mark();
                self.push(Inst::Mark(mark))?;
                self.node(body)?;
                self.push(Inst::ScriptRun(mark))?;
            }
            Node::Assertion(a) => {
                self.push(Inst::Assertion(*a))?;
            }
            Node::Backreference(r, caseless) => {
                let groups = self.resolve(r)?;
                let list = self.list(groups);
                self.push(Inst::Backreference(list, *caseless))?;
            }
            Node::Condition(test, branches) => self.condition(test, branches)?,
            Node::Keep if self.looking > 0 => return Err(E_KEEP_IN_LOOK),
            Node::Keep => {
                self.push(Inst::Keep)?;
            }
            Node::Call(r, keep) => {
                // Of groups with the same name it is the first one.
                let group = self.resolve(r)?[0];
                let keep = self.resolve_all(keep)?;
                let keep = self.list(keep);
                self.push(Inst::Call {
                    group,
                    entry: 0,
                    keep,
                })?;
            }
            Node::Scan(list, body) => {
                let groups = self.resolve_all(list)?;
                let groups = self.list(groups);
                let at = self.push(Inst::Fail)?;
                self.looking += 1;
                self.node(body)?;
                self.looking -= 1;
                self.push(Inst::End)?;
                self.program.code[at] = Inst::Scan {
                    groups,
                    next: self.here(),
                    has_branches: matches!(**body, Node::Alt(_)),
                };
            }
            Node::Verb(verb) => self.verb(verb)?,
        }
        Ok(())
    }

    fn verb(&mut self, verb: &Verb) -> Parse<()> {
        match verb {
            Verb::Fail => self.push(Inst::Fail)?,
            Verb::Accept => {
                let open: Vec<usize> = (self.open.iter().rev())
                    .take_while(|(_, looking)| *looking >= self.looking)
                    .map(|(n, _)| *n)
                    .collect();
                for n in open {
                    self.push(Inst::CloseEarly(n))?;
                }
                self.push(Inst::Accept(self.looking > 0))?
            }
            verb => self.push(Inst::Verb(verb.clone()))?,
        };
        Ok(())
    }

    fn condition(&mut self, test: &'a Test, branches: &'a [Node]) -> Parse<()> {
        let is_define = matches!(test, Test::Define);
        // Where the instruction for the test is, and what it is once the place of the second branch is known
        let (at, mut inst) = match test {
            Test::Look(look, body) => (self.look(*look, body)?, None),
            // The second branch is unreachable.
            Test::Version(true) => (self.push(Inst::Jump(self.here() + 1))?, None),
            test => {
                let inst = match test {
                    Test::Group(r) => {
                        let groups = self.resolve(r)?;
                        Inst::UnlessGroup(self.list(groups), 0)
                    }
                    Test::Recursion(r) => {
                        let groups = r.as_ref().map_or(Ok(Vec::new()), |r| self.resolve(r))?;
                        Inst::UnlessCalled(self.list(groups), 0)
                    }
                    Test::GroupOrRecursion(name) => {
                        match self.resolve(&Reference::Name(name.clone())) {
                            Ok(groups) => Inst::UnlessGroup(self.list(groups), 0),
                            Err(_) => {
                                let n = name[1..].iter().fold(0usize, |n, c| {
                                    n.saturating_mul(10).saturating_add(usize::from(c - b'0'))
                                });
                                if n > GROUP_MAX {
                                    return Err(E_GROUP_TOO_BIG);
                                }
                                let mut groups = self.resolve(&Reference::Number(n))?;
                                groups.retain(|n| *n != 0);
                                Inst::UnlessCalled(self.list(groups), 0)
                            }
                        }
                    }
                    _ => Inst::Jump(0),
                };
                (self.push(Inst::Fail)?, Some(inst))
            }
        };
        if branches.len() > if is_define { 1 } else { 2 } {
            self.late_error.get_or_insert(if is_define {
                E_DEFINE_BRANCHES
            } else {
                E_CONDITION_BRANCHES
            });
        }
        self.node(&branches[0])?;
        let jump = self.push(Inst::Fail)?;
        let second = self.here();
        // More than two are refused in the end, unless there is an error in one of them.
        for b in &branches[1..] {
            self.node(b)?;
        }
        self.program.code[jump] = Inst::Jump(self.here());
        match &mut inst {
            None => {
                if let Inst::Look { otherwise, .. } = &mut self.program.code[at] {
                    *otherwise = Some(second);
                }
            }
            Some(Inst::UnlessGroup(_, to) | Inst::UnlessCalled(_, to) | Inst::Jump(to)) => {
                *to = second
            }
            Some(_) => {}
        }
        if let Some(inst) = inst {
            self.program.code[at] = inst;
        }
        Ok(())
    }

    fn new_mark(&mut self) -> usize {
        self.program.n_marks += 1;
        self.program.n_marks - 1
    }

    /// The same `n` times. If nothing comes of it once is enough, or groups with a number of times around each other would take forever.
    fn times(&mut self, n: u32, node: &'a Node) -> Parse<()> {
        for _ in 0..n {
            let before = self.here();
            self.node(node)?;
            if self.here() == before {
                break;
            }
        }
        Ok(())
    }

    fn repeat(&mut self, node: &'a Node, min: u32, max: Option<u32>, lazy: bool) -> Parse<()> {
        let single = match node {
            Node::Set(s) | Node::Class(s) => Some(Set::clone(s)),
            Node::Char(c) => Some(Set::of_chars(&[*c])),
            _ => None,
        };
        if let Some(s) = single {
            let set = self.set(&s);
            let max = max.map_or(usize::MAX, |m| m as usize);
            self.push(Inst::Many {
                set,
                min: min as usize,
                max,
                lazy,
            })?;
            return Ok(());
        }
        if matches!(node, Node::Grapheme) && !lazy {
            let max = max.map_or(usize::MAX, |m| m as usize);
            self.push(Inst::ManyGraphemes(min as usize, max))?;
            return Ok(());
        }
        if max == Some(0) {
            // What is in there can still be called.
            let at = self.push(Inst::Fail)?;
            self.node(node)?;
            self.program.code[at] = Inst::Jump(self.here());
            return Ok(());
        }
        let split = |first, second| {
            if lazy {
                Inst::Split(second, first)
            } else {
                Inst::Split(first, second)
            }
        };

        // One more than needed is as good as any number if it does not move.
        let max = match node {
            Node::Look(..) | Node::Scan(..) => max.or(Some(min + 1)),
            _ => max,
        };
        let Some(max) = max else {
            self.times(min.saturating_sub(1), node)?;
            let skip = match min {
                0 => Some(self.push(Inst::Fail)?),
                _ => None,
            };
            let mark = self.new_mark();
            let start = self.push(Inst::Mark(mark))?;
            self.node(node)?;
            let end = self.here() + 2;
            self.push(Inst::ExitIfEmpty(mark, end))?;
            self.push(split(start, end))?;
            if let Some(skip) = skip {
                self.program.code[skip] = split(start, end);
            }
            return Ok(());
        };
        self.times(min, node)?;
        let mut splits = Vec::new();
        for _ in min..max {
            let split = self.push(Inst::Fail)?;
            self.node(node)?;
            if self.here() == split + 1 {
                self.program.code.pop();
                break;
            }
            splits.push(split);
        }
        let end = self.here();
        for s in splits {
            self.program.code[s] = split(s + 1, end);
        }
        Ok(())
    }
}

/// A character as it is in the subject
fn encoded(c: u32, utf: bool, buffer: &mut [u8; 4]) -> &[u8] {
    match char::from_u32(c) {
        Some(c) if utf => c.encode_utf8(buffer).as_bytes(),
        _ => {
            buffer[0] = c as u8;
            &buffer[..1]
        }
    }
}

/// How many characters a node matches: the least and the most
type Length = (usize, usize);

/// How far the branches of the lookbehinds go back
type Behind = HashMap<*const Node, Length>;

/// Finds out about the lengths of the lookbehinds. Nodes there that match any number of characters are errors.
struct Lengths<'a, 'b> {
    groups: &'b [Option<&'a Node>],
    names: &'b HashMap<&'a [u8], Vec<usize>>,
    syntax: &'a Syntax,
    /// The lengths of groups
    known: Vec<Option<Length>>,
    /// The groups that this is in, also by a call
    inside: Vec<usize>,
    behind: Behind,
    /// So many branches were looked at for this lookbehind
    n: usize,
}

impl<'a> Lengths<'a, '_> {
    /// All of them in this node
    fn lookbehinds(&mut self, node: &'a Node) -> Parse<()> {
        let is_behind = match node {
            Node::Look(look, body) if look.behind => {
                self.lookbehind(body)?;
                true
            }
            Node::Condition(test, _) => match &**test {
                Test::Look(look, body) if look.behind => {
                    self.lookbehind(body)?;
                    false
                }
                _ => false,
            },
            _ => false,
        };
        let n_inside = self.inside.len();
        if let Node::Capture(n, _) = node {
            self.inside.push(*n);
        }
        for n in children(node) {
            let result = self.lookbehinds(n);
            // Those that were not seen yet come after an `(*ACCEPT)` or `(*FAIL)`, where PCRE2 does not look either.
            if !is_behind {
                result?;
            }
        }
        self.inside.truncate(n_inside);
        Ok(())
    }

    fn lookbehind(&mut self, body: &'a Node) -> Parse<()> {
        let branches = branches_of(body);
        if self.behind.contains_key(&std::ptr::from_ref(&branches[0])) {
            return Ok(());
        }
        let is_outermost = self.n == 0;
        let mut lengths = Vec::new();
        for b in branches {
            lengths.push((b, self.of_branch(b)?));
        }
        if is_outermost {
            self.n = 0;
        }
        // The least of all branches is good for all.
        let least = lengths.iter().map(|(_, (min, _))| *min).min();
        let is_variable = lengths.iter().any(|(_, (min, max))| min != max);
        for (b, (_, max)) in lengths {
            if is_variable && max > VARIABLE_LOOKBEHIND_MAX {
                return Err(E_LOOKBEHIND_BRANCH);
            }
            let min = least.filter(|_| is_variable).unwrap_or(max);
            self.behind.insert(std::ptr::from_ref(b), (min, max));
        }
        Ok(())
    }

    fn of_branch(&mut self, node: &'a Node) -> Parse<Length> {
        self.n += 1;
        if self.n > 2001 {
            return Err(E_LOOKBEHIND_COMPLICATED);
        }
        let length = self.of(node)?;
        if length.1 > LOOKBEHIND_MAX {
            return Err(E_LOOKBEHIND_LONG);
        }
        Ok(length)
    }

    fn of_group(&mut self, n: usize, body: &'a Node) -> Parse<Length> {
        let is_unique = !self.syntax.same_numbers;
        if let Some(length) = self.known[n].filter(|_| is_unique) {
            return Ok(length);
        }
        self.inside.push(n);
        let length = self.of_any(body)?;
        self.inside.pop();
        self.known[n] = Some(length);
        Ok(length)
    }

    fn of(&mut self, node: &'a Node) -> Parse<Length> {
        Ok(match node {
            Node::Look(..) | Node::Scan(..) => {
                self.lookbehinds(node)?;
                (0, 0)
            }
            Node::Empty | Node::Assertion(_) | Node::Keep | Node::Verb(_) => (0, 0),
            Node::Char(_) | Node::Set(_) | Node::Class(_) | Node::NotNewline => (1, 1),
            Node::AnyByte => return Err(E_LOOKBEHIND_BYTE),
            Node::Grapheme => return Err(E_LOOKBEHIND),
            Node::Cat(nodes) => {
                let mut all = (0, 0);
                for n in nodes {
                    // What comes after these two does not count.
                    if let Node::Verb(Verb::Accept | Verb::Fail) = n {
                        break;
                    }
                    let (min, max) = self.of(n)?;
                    all = (all.0 + min, all.1 + max);
                    if all.1 > LOOKBEHIND_MAX {
                        return Err(E_LOOKBEHIND_LONG);
                    }
                }
                all
            }
            Node::Capture(n, body) => self.of_group(*n, body)?,
            Node::Alt(_) => self.of_any(node)?,
            Node::Atomic(n) | Node::ScriptRun(n) => self.of_any(n)?,
            // These may even be repeated without limit.
            Node::Repeat { node, .. }
                if matches!(
                    **node,
                    Node::Look(Look { behind: false, .. }, _) | Node::Scan(..)
                ) =>
            {
                self.of(node)?
            }
            Node::Repeat { node, min, max, .. } => {
                let one = self.of(node)?;
                let max = max.ok_or(E_LOOKBEHIND)?;
                (
                    one.0.saturating_mul(*min as usize).min(LOOKBEHIND_MAX),
                    one.1.saturating_mul(max as usize).min(LOOKBEHIND_MAX + 1),
                )
            }
            Node::Backreference(r, _) | Node::Call(r, _) => self.of_reference(node, r)?,
            Node::Condition(test, _) if matches!(**test, Test::Define) => (0, 0),
            Node::Condition(test, branches) => {
                match &**test {
                    Test::Look(look, body) if look.behind => self.lookbehind(body)?,
                    Test::Look(_, body) => self.lookbehinds(body)?,
                    _ => {}
                }
                // Without a second branch it still counts as if the first one had to match.
                self.of_all(branches)?
            }
        })
    }

    fn of_reference(&mut self, node: &Node, r: &Reference) -> Parse<Length> {
        let (n, is_ambiguous) = match r {
            Reference::Number(n) => (*n, false),
            Reference::Name(name) => {
                let all = self.names.get(&name[..]).ok_or(E_NO_SUCH_GROUP)?;
                (all[0], all.len() > 1)
            }
        };
        let is_ambiguous = is_ambiguous || self.syntax.same_numbers;
        if is_ambiguous && matches!(node, Node::Backreference(..)) {
            return Err(E_LOOKBEHIND);
        }
        let body = self
            .groups
            .get(n)
            .copied()
            .flatten()
            .ok_or(E_NO_SUCH_GROUP)?;
        if n == 0 || self.inside.contains(&n) {
            return Err(E_LOOKBEHIND);
        }
        let length = self.of_group(n, body)?;
        match node {
            Node::Call(_, keep) if !keep.is_empty() => Err(E_LOOKBEHIND),
            _ => Ok(length),
        }
    }

    fn of_any(&mut self, body: &'a Node) -> Parse<Length> {
        self.of_all(branches_of(body))
    }

    fn of_all(&mut self, branches: &'a [Node]) -> Parse<Length> {
        let mut all: Option<Length> = None;
        for b in branches {
            let (min, max) = self.of_branch(b)?;
            all = Some(all.map_or((min, max), |all| (all.0.min(min), all.1.max(max))));
        }
        Ok(all.unwrap_or_default())
    }
}

/// Where to try to find a match
pub enum Starts {
    Everywhere,
    /// At one of these bytes
    At(Box<Bytes>),
    /// Only at the start of the subject
    Anchored,
    /// Only at the start of a line, for example with `.*` in front: if it does not match here it does not a few bytes later.
    Lines,
}

fn first_byte(c: u32, utf: bool) -> Bytes {
    let byte = encoded(c, utf, &mut [0; 4])[0];
    Bytes::of(|b| b == byte)
}

/// The bytes a match can start with, and whether it can also be empty. `None` if that is not known.
fn first(node: &Node, utf: bool) -> Option<(Bytes, bool)> {
    let first = |n| first(n, utf);
    Some(match node {
        Node::Empty | Node::Look(..) | Node::Assertion(_) | Node::Keep | Node::Scan(..) => {
            (Bytes::EMPTY, true)
        }
        Node::Char(c) => (first_byte(*c, utf), false),
        Node::Set(s) | Node::Class(s) if utf => (s.first_bytes(), false),
        Node::Set(s) | Node::Class(s) => (*s.first(), false),
        Node::AnyByte => (Bytes::FULL, false),
        Node::Cat(nodes) => {
            let mut all = Bytes::EMPTY;
            for n in nodes {
                let (s, empty) = first(n)?;
                all.union(&s);
                if !empty {
                    return Some((all, false));
                }
            }
            (all, true)
        }
        Node::Alt(nodes) => {
            let (mut all, mut any_empty) = (Bytes::EMPTY, false);
            for n in nodes {
                let (s, empty) = first(n)?;
                all.union(&s);
                any_empty |= empty;
            }
            (all, any_empty)
        }
        Node::Capture(_, n) | Node::Atomic(n) | Node::ScriptRun(n) => first(n)?,
        Node::Repeat { max: Some(0), .. } => (Bytes::EMPTY, true),
        Node::Repeat { node, min, .. } => {
            let (s, empty) = first(node)?;
            (s, empty || *min == 0)
        }
        Node::NotNewline
        | Node::Grapheme
        | Node::Backreference(..)
        | Node::Condition(..)
        | Node::Call(..)
        | Node::Verb(_) => return None,
    })
}

/// What a match starts with according to PCRE2, for which verbs do not count: `Err` if that is not known yet, `None` if it
/// is not always the same letter.
fn first_letter(node: &Node, utf: bool) -> Result<Option<Bytes>, ()> {
    let first_letter = |n| first_letter(n, utf);
    match node {
        Node::Empty | Node::Look(..) | Node::Assertion(_) | Node::Keep | Node::Scan(..) => Err(()),
        Node::Verb(verb) if *verb != Verb::Accept => Err(()),
        Node::Condition(test, _) if matches!(**test, Test::Define) => Err(()),
        Node::Char(c) => Ok(Some(first_byte(*c, utf))),
        Node::Set(s) => {
            let is_letter = |c: u8| Set::of(|x| x.eq_ignore_ascii_case(&c)) == **s;
            Ok((b'a'..=b'z').any(is_letter).then_some(*s.first()))
        }
        Node::Cat(nodes) => nodes
            .iter()
            .map(first_letter)
            .find(|x| x.is_ok())
            .unwrap_or(Err(())),
        Node::Alt(nodes) => {
            let mut all = nodes.iter().map(first_letter);
            let first = all.next().unwrap_or(Err(()));
            if all.all(|x| x == first) {
                first
            } else {
                Ok(None)
            }
        }
        Node::Capture(_, n) | Node::Atomic(n) | Node::ScriptRun(n) => first_letter(n),
        Node::Repeat { node, min, .. } => {
            let s = first_letter(node)?;
            Ok(s.filter(|_| *min > 0))
        }
        _ => Ok(None),
    }
}

/// Whether all branches begin with something that satisfies `f`. That gets to know whether it is in a group of which it
/// matters what it matches.
fn all_begin_with(node: &Node, in_group: bool, f: &impl Fn(&Node, bool) -> bool) -> bool {
    match node {
        Node::Cat(nodes) => (nodes.iter().find(|n| !matches!(n, Node::Empty)))
            .is_some_and(|n| all_begin_with(n, in_group, f)),
        Node::Alt(nodes) => nodes.iter().all(|n| all_begin_with(n, in_group, f)),
        Node::Capture(_, n) | Node::Atomic(n) => all_begin_with(n, true, f),
        n => f(n, in_group),
    }
}

/// A byte of the last character or letter that every match has to have
fn required(node: &Node, utf: bool) -> Option<Bytes> {
    let required = |n| required(n, utf);
    match node {
        Node::Char(_) | Node::Set(_) => first_letter(node, utf).ok().flatten(),
        Node::Cat(nodes) => nodes.iter().rev().find_map(required),
        Node::Capture(_, n) | Node::Atomic(n) | Node::ScriptRun(n) => required(n),
        Node::Repeat { node, min, .. } if *min > 0 => required(node),
        _ => None,
    }
}

pub fn required_byte(syntax: &Syntax) -> Option<Box<Bytes>> {
    let mut has_accept = false;
    visit(&syntax.node, &mut |n| {
        has_accept |= matches!(n, Node::Verb(Verb::Accept));
    });
    if has_accept || !syntax.options.optimize_start {
        return None;
    }
    required(&syntax.node, syntax.options.utf).map(Box::new)
}

pub fn starts(syntax: &Syntax) -> Starts {
    let utf = syntax.options.utf;
    let as_parsed = |s: Set| if utf { s } else { s.narrow() };
    let all = as_parsed(Set::FULL);
    let others = syntax.options.newline.others().map(as_parsed);
    let has_dotstar = syntax.options.dotstar_anchor && !syntax.has_verbs;
    // `.*` that goes up to there
    let is_dotstar = |n: &Node, in_group: bool, set: Option<&Set>| match n {
        Node::Repeat {
            node,
            min: 0,
            max: None,
            greed: Greed::Greedy | Greed::Lazy,
        } => matches!(&**node, Node::Set(s) if Some(&**s) == set) && has_dotstar && !in_group,
        _ => false,
    };
    if all_begin_with(&syntax.node, false, &|n, in_group| {
        matches!(n, Node::Assertion(Assertion::Start)) || is_dotstar(n, in_group, Some(&all))
    }) {
        return Starts::Anchored;
    }
    if all_begin_with(&syntax.node, false, &|n, in_group| {
        matches!(n, Node::Assertion(Assertion::Start | Assertion::LineStart))
            || is_dotstar(n, in_group, others.as_ref())
    }) {
        return Starts::Lines;
    }
    if !syntax.options.optimize_start {
        return Starts::Everywhere;
    }
    if syntax.has_verbs
        && let Ok(Some(s)) = first_letter(&syntax.node, utf)
    {
        return Starts::At(Box::new(s));
    }
    match first(&syntax.node, utf) {
        Some((s, false)) => Starts::At(Box::new(s)),
        _ => Starts::Everywhere,
    }
}
