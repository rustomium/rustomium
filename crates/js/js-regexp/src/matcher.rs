//! The backtracking matcher
//! ([§22.2.2 Pattern Semantics](https://tc39.es/ecma262/#sec-pattern-semantics)).
//!
//! The syntax tree is compiled to a small instruction program which is run
//! by a VM with an explicit backtracking stack (no native recursion while
//! matching). The spec's continuation-passing matchers map onto it as:
//!
//! - `Split` / choice frames implement the ordered choice of alternatives
//!   (§22.2.2.3) and quantifier iterations (`RepeatMatcher`, §22.2.2.3.1);
//! - captures and loop registers are changed through an undo log kept on the
//!   same stack, so backtracking restores the state `x` of the spec;
//! - lookarounds (§22.2.2.4) push a barrier frame; a successful positive
//!   lookaround drops the choice points above it (they are not resumable,
//!   step 2.b-c), a negative one succeeds when its barrier is popped;
//! - lookbehind bodies are compiled with `direction = backward`: sequences
//!   are reversed and character matchers read the character before the
//!   current position (§22.2.2.7.1 CharacterSetMatcher steps 2-3).

use crate::RegExpError;
use crate::charset::{CharSet, canonicalize, in_ranges, is_line_terminator};
use crate::parser::{Node, class_for_matching};

/// Returned when the step budget is exhausted (each backtracking step
/// decrements `*budget`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatchLimit;

impl std::fmt::Display for MatchLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("regular expression step limit exceeded")
    }
}

impl std::error::Error for MatchLimit {}

/// "Not set" marker for capture slots and position registers.
const NONE: usize = usize::MAX;

/// Maximum depth of the syntax tree walked by the compiler.
const MAX_COMPILE_DEPTH: u32 = 4096;

/// A compiled character set with an ASCII bitmap fast path.
#[derive(Debug, Clone)]
struct SetMatcher {
    ascii: u128,
    ranges: Vec<(u32, u32)>,
}

impl SetMatcher {
    fn new(set: &CharSet) -> SetMatcher {
        let mut ascii = 0u128;
        for &(a, b) in set.ranges() {
            if a >= 128 {
                break;
            }
            for c in a..=b.min(127) {
                ascii |= 1 << c;
            }
        }
        SetMatcher {
            ascii,
            ranges: set.ranges().to_vec(),
        }
    }

    #[inline]
    fn contains(&self, c: u32) -> bool {
        if c < 128 {
            self.ascii & (1 << c) != 0
        } else {
            in_ranges(&self.ranges, c)
        }
    }
}

/// A single-character test.
#[derive(Debug, Clone, Copy)]
enum Test {
    Char(u32),
    /// Canonicalized character, compared with `Canonicalize(input)`.
    CharIc(u32),
    Set {
        idx: usize,
        invert: bool,
        ic: bool,
    },
    Dot {
        all: bool,
    },
}

#[derive(Debug, Clone)]
enum Inst {
    /// Match one character.
    One {
        test: Test,
        back: bool,
    },
    /// `test{min,max}` on a body that always consumes exactly one character.
    Repeat1 {
        test: Test,
        back: bool,
        min: u64,
        max: Option<u64>,
        greedy: bool,
    },
    Bol {
        multiline: bool,
    },
    Eol {
        multiline: bool,
    },
    WordBoundary {
        negate: bool,
        uic: bool,
    },
    /// Try `first`; on failure resume at `second`.
    Split {
        first: usize,
        second: usize,
    },
    Jmp(usize),
    /// Remember the group's starting position in register `reg`.
    GroupOpen {
        reg: usize,
    },
    /// Set capture `group` from register `reg` and the current position.
    GroupClose {
        group: usize,
        reg: usize,
        back: bool,
    },
    BackRef {
        groups: Box<[usize]>,
        ic: bool,
        back: bool,
    },
    /// Read one character and jump to the target of its (canonicalized if
    /// `ic`) value in the sorted `table`; fail if absent.
    Switch {
        table: Vec<(u32, usize)>,
        ic: bool,
        back: bool,
    },
    LookStart {
        negate: bool,
        end: usize,
    },
    LookEnd,
    /// Loop registers: `reg` = iteration count, `reg + 1` = iteration start.
    LoopInit {
        reg: usize,
    },
    LoopHead {
        reg: usize,
        min: u64,
        max: Option<u64>,
        greedy: bool,
        enter: usize,
        exit: usize,
    },
    LoopEnter {
        reg: usize,
        cap_lo: usize,
        cap_hi: usize,
    },
    LoopTail {
        reg: usize,
        min: u64,
        head: usize,
    },
    Match,
}

/// A compiled pattern.
#[derive(Debug, Clone)]
pub(crate) struct Program {
    insts: Vec<Inst>,
    sets: Vec<SetMatcher>,
    unicode: bool,
    /// Number of capture slots (2 per group, group 0 included).
    slots: usize,
    regs: usize,
    /// A code unit every match must start with, if known.
    first_unit: Option<u16>,
    /// Matches can only start at index 0 (`^` without multiline).
    anchored: bool,
    /// `prefilter[k]`: the ASCII code units a match can have at offset `k`
    /// from its start (see [`prefilter`]); every match is at least this
    /// many characters long.
    prefilter: Vec<u128>,
}

/// Offsets from a match start that [`prefilter`] describes at most.
const MAX_PREFILTER: usize = 8;

struct Compiler<'a> {
    insts: Vec<Inst>,
    sets: Vec<SetMatcher>,
    unicode: bool,
    regs: usize,
    names: &'a [(Vec<u32>, usize)],
    depth: u32,
}

/// Compiles a parsed pattern (§22.2.2.1 CompilePattern).
pub(crate) fn compile(
    node: &Node,
    group_count: usize,
    names: &[(Vec<u32>, usize)],
    unicode: bool,
) -> Result<Program, RegExpError> {
    let mut c = Compiler {
        insts: Vec::new(),
        sets: Vec::new(),
        unicode,
        regs: group_count,
        names,
        depth: 0,
    };
    c.node(node, false)?;
    c.insts.push(Inst::Match);
    let (first_unit, anchored) = start_info(node, unicode);
    let mut prog = Program {
        insts: c.insts,
        sets: c.sets,
        unicode,
        slots: 2 * (group_count + 1),
        regs: c.regs,
        first_unit,
        anchored,
        prefilter: Vec::new(),
    };
    if !anchored {
        prog.prefilter = prefilter(&prog);
    }
    Ok(prog)
}

/// For each offset `k` from a match start (up to [`MAX_PREFILTER`]), the
/// set of ASCII code units the character at that offset can be, as a
/// bitmap. The result stops at the first offset where a match may already
/// have ended or where nothing is known (back references, unknown
/// instructions). It is a superset: every successful match consumes at
/// least `len` characters and its `k`-th character, if ASCII, is in
/// `sets[k]`. Non-ASCII characters are never excluded, so as long as the
/// characters before an offset are ASCII it also counts code units.
///
/// `find_from` uses it to skip start positions without running the
/// matcher (scans such as regex-dna's try a pattern at every position).
fn prefilter(prog: &Program) -> Vec<u128> {
    let mut sets = [0u128; MAX_PREFILTER];
    let mut limit = MAX_PREFILTER;
    // The ASCII units each consuming instruction accepts (memoized).
    let mut bits: Vec<Option<u128>> = vec![None; prog.insts.len()];
    let mut ascii_bits = |pc: usize, test: Test| -> u128 {
        bits.get_mut(pc).map_or(u128::MAX, |b| {
            *b.get_or_insert_with(|| {
                (0..128u32)
                    .filter(|&c| prog.test_char(test, c))
                    .fold(0u128, |acc, c| acc | 1 << c)
            })
        })
    };
    // States: (pc, offset, iterations of the `Repeat1` at `pc` so far).
    let mut seen = std::collections::HashSet::new();
    let mut stack = vec![(0usize, 0usize, 0u64)];
    while let Some(state) = stack.pop() {
        let (pc, d, n) = state;
        if d >= limit || !seen.insert(state) {
            continue;
        }
        match prog.insts.get(pc) {
            Some(&Inst::One { test, back: false }) => {
                sets[d] |= ascii_bits(pc, test);
                stack.push((pc + 1, d + 1, 0));
            }
            Some(&Inst::Repeat1 {
                test,
                back: false,
                min,
                max,
                ..
            }) => {
                if n >= min {
                    stack.push((pc + 1, d, 0));
                }
                if max.is_none_or(|m| n < m) {
                    sets[d] |= ascii_bits(pc, test);
                    stack.push((pc, d + 1, n + 1));
                }
            }
            Some(Inst::Switch {
                table,
                ic,
                back: false,
            }) => {
                for &(key, target) in table {
                    for c in 0..128u32 {
                        let k = if *ic {
                            canonicalize(c, prog.unicode)
                        } else {
                            c
                        };
                        if k == key {
                            sets[d] |= 1 << c;
                        }
                    }
                    stack.push((target, d + 1, 0));
                }
            }
            Some(
                Inst::Bol { .. }
                | Inst::Eol { .. }
                | Inst::WordBoundary { .. }
                | Inst::GroupOpen { .. }
                | Inst::GroupClose { back: false, .. }
                | Inst::LoopInit { .. }
                | Inst::LoopEnter { .. },
            ) => stack.push((pc + 1, d, 0)),
            Some(&Inst::Split { first, second }) => {
                stack.push((first, d, 0));
                stack.push((second, d, 0));
            }
            Some(&Inst::Jmp(t)) => stack.push((t, d, 0)),
            // A lookaround consumes nothing: matching continues after it.
            Some(&Inst::LookStart { end, .. }) => stack.push((end, d, 0)),
            Some(&Inst::LoopHead { enter, exit, .. }) => {
                stack.push((enter, d, 0));
                stack.push((exit, d, 0));
            }
            Some(&Inst::LoopTail { head, .. }) => stack.push((head, d, 0)),
            // A match may end here (or nothing is known from here on).
            _ => limit = d,
        }
    }
    sets[..limit].to_vec()
}

/// What the prefilter says about a start position.
enum Start {
    /// No match can start here.
    Skip,
    /// A match may start here.
    Try,
    /// No match can start here or later (too few units left).
    End,
}

/// Finds a literal first code unit / a leading `^` for `find_from`.
fn start_info(mut node: &Node, unicode: bool) -> (Option<u16>, bool) {
    loop {
        match node {
            Node::Seq(v) => match v.first() {
                Some(n) => node = n,
                None => return (None, false),
            },
            Node::Group { body, .. } => node = body,
            Node::Repeat { body, min, .. } if *min >= 1 => node = body,
            Node::Char { c, ic: false } => {
                let ok = !unicode || !(0xD800..=0xDFFF).contains(c);
                return (u16::try_from(*c).ok().filter(|_| ok), false);
            }
            Node::Bol { multiline: false } => return (None, true),
            _ => return (None, false),
        }
    }
}

impl Compiler<'_> {
    fn emit(&mut self, i: Inst) -> usize {
        self.insts.push(i);
        self.insts.len() - 1
    }

    fn patch(&mut self, at: usize, i: Inst) {
        if let Some(slot) = self.insts.get_mut(at) {
            *slot = i;
        }
    }

    fn add_set(&mut self, set: &CharSet, ic: bool) -> usize {
        let set = class_for_matching(set, ic, self.unicode);
        self.sets.push(SetMatcher::new(&set));
        self.sets.len() - 1
    }

    fn single_test(&mut self, node: &Node) -> Option<Test> {
        match node {
            Node::Char { c, ic } => Some(if *ic {
                Test::CharIc(canonicalize(*c, self.unicode))
            } else {
                Test::Char(*c)
            }),
            Node::Class { set, invert, ic } => {
                if !*invert
                    && !*ic
                    && let Some(c) = set.as_single()
                {
                    return Some(Test::Char(c));
                }
                let idx = self.add_set(set, *ic);
                Some(Test::Set {
                    idx,
                    invert: *invert,
                    ic: *ic,
                })
            }
            Node::Dot { all } => Some(Test::Dot { all: *all }),
            _ => None,
        }
    }

    fn node(&mut self, node: &Node, back: bool) -> Result<(), RegExpError> {
        self.depth += 1;
        if self.depth > MAX_COMPILE_DEPTH {
            return Err(RegExpError::new(
                "invalid regular expression: too much nesting",
                0,
            ));
        }
        self.node_inner(node, back)?;
        self.depth -= 1;
        Ok(())
    }

    fn node_inner(&mut self, node: &Node, back: bool) -> Result<(), RegExpError> {
        match node {
            Node::Empty => {}
            Node::Strings { strings, ic } => self.strings(strings, *ic, back),
            Node::Char { .. } | Node::Class { .. } | Node::Dot { .. } => {
                if let Some(test) = self.single_test(node) {
                    self.emit(Inst::One { test, back });
                }
            }
            Node::Bol { multiline } => {
                self.emit(Inst::Bol {
                    multiline: *multiline,
                });
            }
            Node::Eol { multiline } => {
                self.emit(Inst::Eol {
                    multiline: *multiline,
                });
            }
            Node::WordBoundary { negate, uic } => {
                self.emit(Inst::WordBoundary {
                    negate: *negate,
                    uic: *uic,
                });
            }
            Node::BackRef { groups, ic } => {
                self.emit(Inst::BackRef {
                    groups: groups.clone().into_boxed_slice(),
                    ic: *ic,
                    back,
                });
            }
            Node::NamedRef { name, ic } => {
                let groups: Vec<usize> = self
                    .names
                    .iter()
                    .filter(|(n, _)| n == name)
                    .map(|&(_, i)| i)
                    .collect();
                self.emit(Inst::BackRef {
                    groups: groups.into_boxed_slice(),
                    ic: *ic,
                    back,
                });
            }
            Node::Group { index, body } => {
                // §22.2.2.7 CompileAtom: Atom :: ( GroupSpecifier Disjunction ).
                let reg = index.saturating_sub(1);
                self.emit(Inst::GroupOpen { reg });
                self.node(body, back)?;
                self.emit(Inst::GroupClose {
                    group: *index,
                    reg,
                    back,
                });
            }
            Node::Look {
                behind,
                negate,
                body,
            } => {
                // §22.2.2.4 CompileAssertion: lookahead bodies are always
                // forward, lookbehind bodies always backward.
                let start = self.emit(Inst::LookStart {
                    negate: *negate,
                    end: 0,
                });
                self.node(body, *behind)?;
                self.emit(Inst::LookEnd);
                let end = self.insts.len();
                self.patch(
                    start,
                    Inst::LookStart {
                        negate: *negate,
                        end,
                    },
                );
            }
            Node::Seq(items) => {
                // §22.2.2.3 CompileSubpattern: Alternative :: Alternative Term
                // evaluates right to left in the backward direction.
                if back {
                    for n in items.iter().rev() {
                        self.node(n, back)?;
                    }
                } else {
                    for n in items {
                        self.node(n, back)?;
                    }
                }
            }
            Node::Alt(alts) => {
                let mut jumps = Vec::new();
                for (i, alt) in alts.iter().enumerate() {
                    if i + 1 < alts.len() {
                        let split = self.emit(Inst::Split {
                            first: 0,
                            second: 0,
                        });
                        self.node(alt, back)?;
                        jumps.push(self.emit(Inst::Jmp(0)));
                        let next = self.insts.len();
                        self.patch(
                            split,
                            Inst::Split {
                                first: split + 1,
                                second: next,
                            },
                        );
                    } else {
                        self.node(alt, back)?;
                    }
                }
                let end = self.insts.len();
                for j in jumps {
                    self.patch(j, Inst::Jmp(end));
                }
            }
            Node::Repeat {
                body,
                min,
                max,
                greedy,
                cap_lo,
                cap_hi,
            } => self.repeat(body, *min, *max, *greedy, *cap_lo, *cap_hi, back)?,
        }
        Ok(())
    }

    /// Alternatives of literal strings (v-mode classes, §22.2.2.7
    /// CompileAtom: longest strings first). They are emitted as a trie over
    /// the strings in matching order (reversed for the backward direction):
    /// at any position the strings that can match lie on one trie path, so
    /// trying deeper nodes before shorter terminals is "longest first".
    /// Emission uses an explicit stack, so long strings cost no native stack.
    fn strings(&mut self, strings: &[Vec<u32>], ic: bool, back: bool) {
        // Arena trie: (children (key, node), terminal).
        let mut trie: Vec<(Vec<(u32, usize)>, bool)> = vec![(Vec::new(), false)];
        for s in strings {
            let mut n = 0;
            let mut chars: Box<dyn Iterator<Item = &u32>> = if back {
                Box::new(s.iter().rev())
            } else {
                Box::new(s.iter())
            };
            for &c in &mut chars {
                let key = if ic { canonicalize(c, self.unicode) } else { c };
                let existing = trie
                    .get(n)
                    .and_then(|(ch, _)| ch.iter().find(|&&(k, _)| k == key))
                    .map(|&(_, i)| i);
                n = match existing {
                    Some(i) => i,
                    None => {
                        trie.push((Vec::new(), false));
                        let i = trie.len() - 1;
                        if let Some((ch, _)) = trie.get_mut(n) {
                            ch.push((key, i));
                        }
                        i
                    }
                };
            }
            if let Some((_, t)) = trie.get_mut(n) {
                *t = true;
            }
        }
        enum Task {
            Node(usize),
            ChildStart {
                switch_at: usize,
                key: u32,
            },
            Finish {
                split_at: Option<usize>,
                switch_at: Option<usize>,
                terminal: bool,
            },
        }
        let mut tasks = vec![Task::Node(0)];
        let mut exits = Vec::new();
        while let Some(task) = tasks.pop() {
            match task {
                Task::Node(n) => {
                    let Some((children, terminal)) = trie.get(n) else {
                        continue;
                    };
                    let terminal = *terminal;
                    let split_at = (terminal && !children.is_empty()).then(|| {
                        self.emit(Inst::Split {
                            first: 0,
                            second: 0,
                        })
                    });
                    let switch_at = (!children.is_empty() || !terminal).then(|| {
                        self.emit(Inst::Switch {
                            table: Vec::new(),
                            ic,
                            back,
                        })
                    });
                    tasks.push(Task::Finish {
                        split_at,
                        switch_at,
                        terminal,
                    });
                    if let Some(switch_at) = switch_at {
                        for &(key, child) in children.iter().rev() {
                            tasks.push(Task::Node(child));
                            tasks.push(Task::ChildStart { switch_at, key });
                        }
                    }
                }
                Task::ChildStart { switch_at, key } => {
                    let target = self.insts.len();
                    if let Some(Inst::Switch { table, .. }) = self.insts.get_mut(switch_at) {
                        table.push((key, target));
                    }
                }
                Task::Finish {
                    split_at,
                    switch_at,
                    terminal,
                } => {
                    if let Some(Inst::Switch { table, .. }) =
                        switch_at.and_then(|at| self.insts.get_mut(at))
                    {
                        table.sort_unstable();
                    }
                    if terminal {
                        let t = self.emit(Inst::Jmp(0));
                        exits.push(t);
                        if let Some(at) = split_at {
                            self.patch(
                                at,
                                Inst::Split {
                                    first: at + 1,
                                    second: t,
                                },
                            );
                        }
                    }
                }
            }
        }
        let end = self.insts.len();
        for j in exits {
            self.patch(j, Inst::Jmp(end));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn repeat(
        &mut self,
        body: &Node,
        min: u64,
        max: Option<u64>,
        greedy: bool,
        cap_lo: usize,
        cap_hi: usize,
        back: bool,
    ) -> Result<(), RegExpError> {
        if max == Some(0) {
            // RepeatMatcher step 1: max = 0 continues without the body.
            return Ok(());
        }
        if min == 1 && max == Some(1) {
            return self.node(body, back);
        }
        if let Some(test) = self.single_test(body) {
            // A body consuming exactly one character: no captures to clear
            // and it can never match the empty string.
            self.emit(Inst::Repeat1 {
                test,
                back,
                min,
                max,
                greedy,
            });
            return Ok(());
        }
        let reg = self.regs;
        self.regs += 2;
        self.emit(Inst::LoopInit { reg });
        let head = self.emit(Inst::Jmp(0));
        let enter = self.emit(Inst::LoopEnter {
            reg,
            cap_lo,
            cap_hi,
        });
        self.node(body, back)?;
        self.emit(Inst::LoopTail { reg, min, head });
        let exit = self.insts.len();
        self.patch(
            head,
            Inst::LoopHead {
                reg,
                min,
                max,
                greedy,
                enter,
                exit,
            },
        );
        Ok(())
    }
}

/// A backtracking stack entry.
#[derive(Debug, Clone, Copy)]
enum Frame {
    /// Resume at `pc` / `pos`.
    Choice { pc: usize, pos: usize },
    /// Undo: restore capture slot.
    Slot { idx: usize, old: usize },
    /// Undo: restore register.
    Reg { idx: usize, old: usize },
    /// Lookaround barrier.
    Look {
        pos: usize,
        negate: bool,
        end: usize,
    },
    /// Greedy single-character loop: give back one character (towards
    /// `limit`) and resume at `pc`.
    GreedyBack {
        pc: usize,
        pos: usize,
        limit: usize,
        back: bool,
    },
    /// Lazy single-character loop at instruction `rep`: try one more.
    LazyMore { rep: usize, pos: usize, count: u64 },
}

impl Frame {
    fn is_undo(&self) -> bool {
        matches!(self, Frame::Slot { .. } | Frame::Reg { .. })
    }
}

/// Capture spans: index 0 = whole match, `None` = did not participate.
pub(crate) type Captures = Vec<Option<(usize, usize)>>;

struct Exec<'a> {
    prog: &'a Program,
    input: &'a [u16],
    caps: Vec<usize>,
    regs: Vec<usize>,
    bt: Vec<Frame>,
    /// Number of resumable (non-undo) frames on `bt`. While it is zero no
    /// undo entries are needed: nothing could ever restore them.
    resumable: usize,
    looks: Vec<usize>,
    pc: usize,
    pos: usize,
    budget: &'a mut u64,
}

fn is_lead(c: u32) -> bool {
    (0xD800..=0xDBFF).contains(&c)
}

fn is_trail(c: u32) -> bool {
    (0xDC00..=0xDFFF).contains(&c)
}

fn is_word_unit(c: u16, uic: bool) -> bool {
    let c = u32::from(c);
    if c < 128 {
        let b = c as u8;
        return b.is_ascii_alphanumeric() || b == b'_';
    }
    // extraWordChars of WordCharacters (§22.2.2.9.4): the only non-ASCII
    // characters whose simple case folding is a basic word character.
    uic && (c == 0x17F || c == 0x212A)
}

impl Program {
    /// Runs the program anchored at `start`.
    pub(crate) fn exec_at(
        &self,
        input: &[u16],
        start: usize,
        budget: &mut u64,
    ) -> Result<Option<Captures>, MatchLimit> {
        if start > input.len() {
            return Ok(None);
        }
        let mut ex = Exec::new(self, input, budget);
        ex.run(start)
    }

    /// Scans forward from `start` (§22.2.7.2 RegExpBuiltinExec step 13).
    pub(crate) fn find_from(
        &self,
        input: &[u16],
        mut start: usize,
        budget: &mut u64,
    ) -> Result<Option<Captures>, MatchLimit> {
        if start > input.len() {
            return Ok(None);
        }
        if self.anchored {
            if start != 0 {
                return Ok(None);
            }
            return self.exec_at(input, 0, budget);
        }
        let mut ex = Exec::new(self, input, budget);
        loop {
            if let Some(u) = self.first_unit {
                match input
                    .get(start..)
                    .and_then(|s| s.iter().position(|&c| c == u))
                {
                    Some(off) => start += off,
                    None => return Ok(None),
                }
            }
            if !self.prefilter.is_empty() {
                loop {
                    match self.prefilter_at(input, start) {
                        // Only ASCII units are skipped (never half a pair).
                        Start::Skip => start += 1,
                        Start::Try => break,
                        Start::End => return Ok(None),
                    }
                }
            }
            if let Some(m) = ex.run(start)? {
                return Ok(Some(m));
            }
            if start >= input.len() {
                return Ok(None);
            }
            // AdvanceStringIndex.
            start += 1;
            if self.unicode
                && input.get(start - 1).is_some_and(|&c| is_lead(u32::from(c)))
                && input.get(start).is_some_and(|&c| is_trail(u32::from(c)))
            {
                start += 1;
            }
        }
    }
}

impl Program {
    /// What [`prefilter`] says about a match starting at `start`.
    #[inline]
    fn prefilter_at(&self, input: &[u16], start: usize) -> Start {
        for (k, &set) in self.prefilter.iter().enumerate() {
            let Some(&u) = input.get(start + k) else {
                return Start::End;
            };
            if u >= 128 {
                return Start::Try;
            }
            if set & (1 << u) == 0 {
                return Start::Skip;
            }
        }
        Start::Try
    }

    /// Whether character `c` passes `t`.
    #[inline]
    fn test_char(&self, t: Test, c: u32) -> bool {
        match t {
            Test::Char(x) => c == x,
            Test::CharIc(x) => canonicalize(c, self.unicode) == x,
            Test::Set { idx, invert, ic } => {
                let c = if ic { canonicalize(c, self.unicode) } else { c };
                self.sets.get(idx).is_some_and(|s| s.contains(c)) != invert
            }
            Test::Dot { all } => all || !is_line_terminator(c),
        }
    }
}

impl<'a> Exec<'a> {
    fn new(prog: &'a Program, input: &'a [u16], budget: &'a mut u64) -> Exec<'a> {
        Exec {
            prog,
            input,
            caps: vec![NONE; prog.slots],
            regs: vec![NONE; prog.regs],
            bt: Vec::new(),
            resumable: 0,
            looks: Vec::new(),
            pc: 0,
            pos: 0,
            budget,
        }
    }

    #[inline]
    fn step(&mut self) -> Result<(), MatchLimit> {
        if *self.budget == 0 {
            return Err(MatchLimit);
        }
        *self.budget -= 1;
        Ok(())
    }

    /// Reads the character after (`back = false`) or before `pos`.
    #[inline]
    fn read(&self, pos: usize, back: bool) -> Option<(u32, usize)> {
        if back {
            let p = pos.checked_sub(1)?;
            let u = u32::from(*self.input.get(p)?);
            if self.prog.unicode
                && is_trail(u)
                && let Some(lp) = p.checked_sub(1)
                && let Some(&l) = self.input.get(lp)
                && is_lead(u32::from(l))
            {
                return Some((0x10000 + ((u32::from(l) - 0xD800) << 10) + (u - 0xDC00), lp));
            }
            Some((u, p))
        } else {
            let u = u32::from(*self.input.get(pos)?);
            if self.prog.unicode
                && is_lead(u)
                && let Some(&t) = self.input.get(pos + 1)
                && is_trail(u32::from(t))
            {
                return Some((
                    0x10000 + ((u - 0xD800) << 10) + (u32::from(t) - 0xDC00),
                    pos + 2,
                ));
            }
            Some((u, pos + 1))
        }
    }

    #[inline]
    fn test(&self, t: Test, c: u32) -> bool {
        self.prog.test_char(t, c)
    }

    #[inline]
    fn read_test(&self, pos: usize, test: Test, back: bool) -> Option<usize> {
        match self.read(pos, back) {
            Some((c, np)) if self.test(test, c) => Some(np),
            _ => None,
        }
    }

    fn push(&mut self, f: Frame) {
        if !f.is_undo() {
            self.resumable += 1;
        }
        self.bt.push(f);
    }

    fn pop(&mut self) -> Option<Frame> {
        let f = self.bt.pop()?;
        if !f.is_undo() {
            self.resumable = self.resumable.saturating_sub(1);
        }
        Some(f)
    }

    fn set_slot(&mut self, idx: usize, v: usize) {
        if let Some(s) = self.caps.get_mut(idx)
            && *s != v
        {
            if self.resumable > 0 {
                self.bt.push(Frame::Slot { idx, old: *s });
            }
            *s = v;
        }
    }

    fn set_reg(&mut self, idx: usize, v: usize) {
        if let Some(s) = self.regs.get_mut(idx)
            && *s != v
        {
            if self.resumable > 0 {
                self.bt.push(Frame::Reg { idx, old: *s });
            }
            *s = v;
        }
    }

    fn reg(&self, idx: usize) -> usize {
        self.regs.get(idx).copied().unwrap_or(NONE)
    }

    fn undo(&mut self, f: Frame) {
        match f {
            Frame::Slot { idx, old } => {
                if let Some(s) = self.caps.get_mut(idx) {
                    *s = old;
                }
            }
            Frame::Reg { idx, old } => {
                if let Some(s) = self.regs.get_mut(idx) {
                    *s = old;
                }
            }
            _ => {}
        }
    }

    /// Pops the backtracking stack to the next resumable state. Returns
    /// `false` when no alternatives remain.
    fn backtrack(&mut self) -> Result<bool, MatchLimit> {
        loop {
            let Some(f) = self.pop() else {
                return Ok(false);
            };
            match f {
                Frame::Slot { .. } | Frame::Reg { .. } => self.undo(f),
                Frame::Choice { pc, pos } => {
                    self.step()?;
                    self.pc = pc;
                    self.pos = pos;
                    return Ok(true);
                }
                Frame::Look { pos, negate, end } => {
                    self.looks.pop();
                    if negate {
                        // The body failed: the negative lookaround succeeds
                        // with the state from before it (§22.2.2.4 step 2.c).
                        self.pos = pos;
                        self.pc = end;
                        return Ok(true);
                    }
                }
                Frame::GreedyBack {
                    pc,
                    pos,
                    limit,
                    back,
                } => {
                    self.step()?;
                    let np = if back {
                        match self.read(pos, false) {
                            Some((_, p)) if p <= limit => p,
                            _ => pos + 1,
                        }
                    } else {
                        match self.read(pos, true) {
                            Some((_, p)) if p >= limit => p,
                            _ => pos - 1,
                        }
                    };
                    if np != limit {
                        self.push(Frame::GreedyBack {
                            pc,
                            pos: np,
                            limit,
                            back,
                        });
                    }
                    self.pos = np;
                    self.pc = pc;
                    return Ok(true);
                }
                Frame::LazyMore { rep, pos, count } => {
                    self.step()?;
                    let Some(&Inst::Repeat1 {
                        test, back, max, ..
                    }) = self.prog.insts.get(rep)
                    else {
                        continue;
                    };
                    if let Some(np) = self.read_test(pos, test, back) {
                        let count = count.saturating_add(1);
                        if max.is_none_or(|m| count < m) {
                            self.push(Frame::LazyMore {
                                rep,
                                pos: np,
                                count,
                            });
                        }
                        self.pos = np;
                        self.pc = rep + 1;
                        return Ok(true);
                    }
                }
            }
        }
    }

    fn run(&mut self, start: usize) -> Result<Option<Captures>, MatchLimit> {
        self.caps.fill(NONE);
        self.regs.fill(NONE);
        self.bt.clear();
        self.resumable = 0;
        self.looks.clear();
        self.pc = 0;
        self.pos = start;
        loop {
            self.step()?;
            let ok = self.exec_one()?;
            if let Some(done) = ok {
                if done {
                    if let Some(s) = self.caps.get_mut(0) {
                        *s = start;
                    }
                    if let Some(s) = self.caps.get_mut(1) {
                        *s = self.pos;
                    }
                    let caps = self
                        .caps
                        .chunks(2)
                        .map(|c| match c {
                            [a, b] if *a != NONE && *b != NONE => Some((*a, *b)),
                            _ => None,
                        })
                        .collect();
                    return Ok(Some(caps));
                }
            } else if !self.backtrack()? {
                return Ok(None);
            }
        }
    }

    /// Executes one instruction. `Some(true)`: matched; `Some(false)`:
    /// continue; `None`: fail (backtrack).
    fn exec_one(&mut self) -> Result<Option<bool>, MatchLimit> {
        let Some(inst) = self.prog.insts.get(self.pc) else {
            return Ok(None);
        };
        let pos = self.pos;
        match *inst {
            Inst::Match => return Ok(Some(true)),
            Inst::One { test, back } => match self.read_test(pos, test, back) {
                Some(np) => {
                    self.pos = np;
                    self.pc += 1;
                }
                None => return Ok(None),
            },
            Inst::Repeat1 {
                test,
                back,
                min,
                max,
                greedy,
            } => {
                let mut count: u64 = 0;
                let mut p = pos;
                while count < min {
                    match self.read_test(p, test, back) {
                        Some(np) => {
                            p = np;
                            count += 1;
                            self.step()?;
                        }
                        None => return Ok(None),
                    }
                }
                let limit = p;
                if greedy {
                    while max.is_none_or(|m| count < m) {
                        match self.read_test(p, test, back) {
                            Some(np) => {
                                p = np;
                                count += 1;
                                self.step()?;
                            }
                            None => break,
                        }
                    }
                    if p != limit {
                        self.push(Frame::GreedyBack {
                            pc: self.pc + 1,
                            pos: p,
                            limit,
                            back,
                        });
                    }
                } else if max.is_none_or(|m| count < m) {
                    self.push(Frame::LazyMore {
                        rep: self.pc,
                        pos: p,
                        count,
                    });
                }
                self.pos = p;
                self.pc += 1;
            }
            Inst::Bol { multiline } => {
                // §22.2.2.6 Assertion :: ^
                let ok = pos == 0
                    || (multiline
                        && self
                            .input
                            .get(pos - 1)
                            .is_some_and(|&c| is_line_terminator(u32::from(c))));
                if !ok {
                    return Ok(None);
                }
                self.pc += 1;
            }
            Inst::Eol { multiline } => {
                // §22.2.2.6 Assertion :: $
                let ok = pos == self.input.len()
                    || (multiline
                        && self
                            .input
                            .get(pos)
                            .is_some_and(|&c| is_line_terminator(u32::from(c))));
                if !ok {
                    return Ok(None);
                }
                self.pc += 1;
            }
            Inst::WordBoundary { negate, uic } => {
                // §22.2.2.6 Assertion :: \b, IsWordChar (§22.2.2.6.1).
                let a = pos > 0
                    && self
                        .input
                        .get(pos - 1)
                        .is_some_and(|&c| is_word_unit(c, uic));
                let b = self.input.get(pos).is_some_and(|&c| is_word_unit(c, uic));
                if (a != b) == negate {
                    return Ok(None);
                }
                self.pc += 1;
            }
            Inst::Split { first, second } => {
                self.push(Frame::Choice { pc: second, pos });
                self.pc = first;
            }
            Inst::Jmp(t) => self.pc = t,
            Inst::GroupOpen { reg } => {
                self.set_reg(reg, pos);
                self.pc += 1;
            }
            Inst::GroupClose { group, reg, back } => {
                let other = self.reg(reg);
                let (s, e) = if back { (pos, other) } else { (other, pos) };
                self.set_slot(2 * group, s);
                self.set_slot(2 * group + 1, e);
                self.pc += 1;
            }
            Inst::BackRef {
                ref groups,
                ic,
                back,
            } => {
                match self.backref(groups, ic, back) {
                    Some(np) => self.pos = np,
                    None => return Ok(None),
                }
                self.pc += 1;
            }
            Inst::Switch {
                ref table,
                ic,
                back,
            } => {
                let Some((c, np)) = self.read(pos, back) else {
                    return Ok(None);
                };
                let key = if ic {
                    canonicalize(c, self.prog.unicode)
                } else {
                    c
                };
                match table.binary_search_by_key(&key, |&(k, _)| k) {
                    Ok(i) => match table.get(i) {
                        Some(&(_, target)) => {
                            self.pos = np;
                            self.pc = target;
                        }
                        None => return Ok(None),
                    },
                    Err(_) => return Ok(None),
                }
            }
            Inst::LookStart { negate, end } => {
                self.looks.push(self.bt.len());
                self.push(Frame::Look { pos, negate, end });
                self.pc += 1;
            }
            Inst::LookEnd => {
                let Some(i) = self.looks.pop() else {
                    return Ok(None);
                };
                let Some(&Frame::Look {
                    pos: saved,
                    negate,
                    end,
                }) = self.bt.get(i)
                else {
                    return Ok(None);
                };
                if negate {
                    // The body matched: the negative lookaround fails.
                    // Undo everything done since it started.
                    while self.bt.len() > i {
                        if let Some(f) = self.pop() {
                            self.undo(f);
                        }
                    }
                    return Ok(None);
                }
                // Positive: keep the captures (undo entries) but drop the
                // choice points inside the lookaround.
                let removed = self
                    .bt
                    .get(i..)
                    .map_or(0, |t| t.iter().filter(|f| !f.is_undo()).count());
                self.resumable = self.resumable.saturating_sub(removed);
                let tail: Vec<Frame> = self.bt.drain(i..).filter(Frame::is_undo).collect();
                self.bt.extend(tail);
                self.pos = saved;
                self.pc = end;
            }
            Inst::LoopInit { reg } => {
                self.set_reg(reg, 0);
                self.pc += 1;
            }
            Inst::LoopHead {
                reg,
                min,
                max,
                greedy,
                enter,
                exit,
            } => {
                // §22.2.2.3.1 RepeatMatcher.
                let count = self.reg(reg) as u64;
                if max.is_some_and(|m| count >= m) {
                    self.pc = exit;
                } else if count < min {
                    self.pc = enter;
                } else if greedy {
                    self.push(Frame::Choice { pc: exit, pos });
                    self.pc = enter;
                } else {
                    self.push(Frame::Choice { pc: enter, pos });
                    self.pc = exit;
                }
            }
            Inst::LoopEnter {
                reg,
                cap_lo,
                cap_hi,
            } => {
                let count = self.reg(reg);
                self.set_reg(reg, count.saturating_add(1));
                self.set_reg(reg + 1, pos);
                // RepeatMatcher step 4: clear the captures of the body.
                for g in cap_lo..cap_hi {
                    self.set_slot(2 * g, NONE);
                    self.set_slot(2 * g + 1, NONE);
                }
                self.pc += 1;
            }
            Inst::LoopTail { reg, min, head } => {
                // RepeatMatcher step 2.b: an optional iteration may not
                // match the empty string.
                let iteration = (self.reg(reg) as u64).saturating_sub(1);
                if iteration >= min && pos == self.reg(reg + 1) {
                    return Ok(None);
                }
                self.pc = head;
            }
        }
        Ok(Some(false))
    }

    /// `BackreferenceMatcher` (§22.2.2.7.2). Returns the new position.
    fn backref(&mut self, groups: &[usize], ic: bool, back: bool) -> Option<usize> {
        let pos = self.pos;
        let span = groups.iter().find_map(|&g| {
            let s = *self.caps.get(2 * g)?;
            let e = *self.caps.get(2 * g + 1)?;
            (s != NONE && e != NONE && s <= e).then_some((s, e))
        });
        let Some((s, e)) = span else {
            return Some(pos);
        };
        let len = e - s;
        let (from, to) = if back {
            (pos.checked_sub(len)?, pos)
        } else {
            (pos, pos.checked_add(len)?)
        };
        let a = self.input.get(s..e)?;
        let b = self.input.get(from..to)?;
        if a == b {
            return Some(if back { from } else { to });
        }
        if !ic {
            return None;
        }
        let unicode = self.prog.unicode;
        if unicode {
            let ca = char_iter(a);
            let cb = char_iter(b);
            if ca.len() != cb.len()
                || ca
                    .iter()
                    .zip(&cb)
                    .any(|(&x, &y)| canonicalize(x, true) != canonicalize(y, true))
            {
                return None;
            }
        } else if a
            .iter()
            .zip(b)
            .any(|(&x, &y)| canonicalize(u32::from(x), false) != canonicalize(u32::from(y), false))
        {
            return None;
        }
        Some(if back { from } else { to })
    }
}

/// Decodes UTF-16 into code points, keeping lone surrogates.
fn char_iter(s: &[u16]) -> Vec<u32> {
    char::decode_utf16(s.iter().copied())
        .map(|r| r.map_or_else(|e| u32::from(e.unpaired_surrogate()), u32::from))
        .collect()
}
