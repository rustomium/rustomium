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
    /// The loop runs without a choice point per character: it counts the
    /// characters, then gives them back one at a time on backtracking.
    /// `follow` (an index into [`Program::admits`], or [`NO_ADMIT`]): what
    /// the instructions after the loop can start with, so that positions
    /// where they cannot are skipped when giving back or extending a lazy
    /// loop.
    /// `atomic`: no character the loop reads can start what follows, so it
    /// never gives back or reads one more on backtracking (no frame).
    Repeat1 {
        test: Test,
        back: bool,
        min: u64,
        max: Option<u64>,
        greedy: bool,
        follow: u32,
        atomic: bool,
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
    /// Try `first`; on failure resume at `second`. `guard` (an index into
    /// [`Program::admits`], or [`NO_ADMIT`]): what the two branches can start
    /// with (entries `guard` and `guard + 1`), so that a branch which cannot
    /// match at the current character is not tried.
    Split {
        first: usize,
        second: usize,
        guard: u32,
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
    /// `guard`: as for [`Inst::Split`], for `enter` and `exit`.
    LoopHead {
        reg: usize,
        min: u64,
        max: Option<u64>,
        greedy: bool,
        enter: usize,
        exit: usize,
        guard: u32,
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
    /// Matches can only start at index 0 (`^` without multiline).
    anchored: bool,
    /// Start positions that cannot begin a match (see [`Prefilter`]).
    pf: Prefilter,
    /// What the instructions at some targets can start with (see
    /// [`Admit`]), referenced by `Split`, `LoopHead` and `Repeat1`.
    admits: Vec<Admit>,
    /// Code units every match contains (a literal of at least two units
    /// after the start of the pattern), if any: when they do not occur
    /// after the start position there is no match.
    required: Vec<u16>,
    /// Use the fast paths (the start filter, guards, follow sets and the
    /// unit loops of `Repeat1`). Off only in [`Regex::new_reference`]
    /// (the plain matcher the tests compare against).
    ///
    /// [`Regex::new_reference`]: crate::Regex::new_reference
    fast: bool,
}

/// "No entry" in [`Program::admits`].
const NO_ADMIT: u32 = u32::MAX;

/// What the character at a position must be for some instructions to
/// match there: one of the ASCII units in `ascii`, or any non-ASCII unit.
/// When `known` is false nothing is known (they may match without
/// consuming anything, or start with something the analysis does not
/// follow), and every position, the end of the input included, is
/// admitted.
#[derive(Debug, Clone, Copy)]
struct Admit {
    ascii: u128,
    known: bool,
}

/// Admits everything.
const ANY: Admit = Admit {
    ascii: u128::MAX,
    known: false,
};

impl Admit {
    /// Whether the unit `u` at a position (`None`: the end of the input)
    /// may begin a match of the instructions. Non-ASCII units are always
    /// admitted: only ASCII units are complete characters in every mode
    /// and fold only to ASCII.
    #[inline]
    fn admits(self, u: Option<&u16>) -> bool {
        match u {
            None => !self.known,
            Some(&u) => u >= 128 || self.ascii & (1u128 << u) != 0,
        }
    }
}

/// Offsets from a match start that [`Prefilter`] describes at most.
const MAX_PREFILTER: usize = 8;

/// At most this many alternatives at the start of a pattern are described
/// separately by [`Prefilter`] (one bit each).
const MAX_LANES: usize = 8;

/// States the analysis of [`Program::walk`] visits at most for the start
/// filter, and for each guard or follow set.
const WALK_BUDGET: usize = 20_000;
const SMALL_WALK_BUDGET: usize = 512;

/// The start filter: for each offset `k` from a match start (up to
/// [`MAX_PREFILTER`]) and each of up to [`MAX_LANES`] alternatives at the
/// start of the pattern ("lanes"), the ASCII code units the character at
/// that offset can be. A position can begin a match only if some lane
/// admits each of its first units.
///
/// It is a superset: every match of a lane consumes at least that lane's
/// length in characters, and its `k`-th character, if ASCII, is in the
/// lane's set for `k`. Non-ASCII units are never excluded. Without the
/// Unicode flags each unit is a character; with them, units are counted
/// as characters only up to the first surrogate (a pair is one character).
#[derive(Debug, Clone, Default)]
struct Prefilter {
    /// `tabs[k][u]` for an ASCII unit `u` (index 128: any non-ASCII unit):
    /// the lanes (bits) that admit `u` at offset `k`. Every lane admits
    /// everything at offsets past its length.
    tabs: Vec<[u8; 129]>,
    /// `ends[k]`: the lanes whose length is at most `k` (they admit a
    /// match start `k` units before the end of the input).
    ends: Vec<u8>,
    /// All lanes.
    all: u8,
    /// The shortest lane: no match starts fewer units than this before the
    /// end of the input.
    min_len: usize,
    /// Up to three code units, one of which begins every match (repeated to
    /// fill the array), if known: then a vectorizable search for them
    /// finds the candidates.
    units: Option<[u16; 3]>,
}

/// What [`Program::walk`] finds about the instructions from a start pc.
struct Walk {
    /// Per lane: the ASCII sets of the offsets below the lane's limit.
    sets: Vec<[u128; MAX_PREFILTER]>,
    /// Per lane: the first offset where a path of the lane may already have
    /// ended, or where nothing is known.
    limits: Vec<usize>,
    /// The consuming instructions met at offset 0.
    first_pcs: Vec<usize>,
}

struct Compiler<'a> {
    insts: Vec<Inst>,
    sets: Vec<SetMatcher>,
    unicode: bool,
    regs: usize,
    names: &'a [(Vec<u32>, usize)],
    depth: u32,
}

/// Compiles a parsed pattern (§22.2.2.1 CompilePattern). `fast = false`
/// leaves out the start filter, guards and follow sets.
pub(crate) fn compile(
    node: &Node,
    group_count: usize,
    names: &[(Vec<u32>, usize)],
    unicode: bool,
    fast: bool,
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
    let anchored = starts_anchored(node);
    let mut prog = Program {
        insts: c.insts,
        sets: c.sets,
        unicode,
        slots: 2 * (group_count + 1),
        regs: c.regs,
        anchored,
        pf: Prefilter::default(),
        admits: Vec::new(),
        required: Vec::new(),
        fast,
    };
    if fast {
        prog.required = required_literal(node);
        if !anchored {
            prog.pf = prog.prefilter();
        }
        prog.add_admits();
    }
    Ok(prog)
}

/// Whether every match must start at index 0 (a leading `^` without
/// multiline).
fn starts_anchored(mut node: &Node) -> bool {
    loop {
        match node {
            Node::Seq(v) => match v.first() {
                Some(n) => node = n,
                None => return false,
            },
            Node::Group { body, .. } => node = body,
            Node::Repeat { body, min, .. } if *min >= 1 => node = body,
            Node::Bol { multiline: false } => return true,
            _ => return false,
        }
    }
}

/// The longest run of literal characters (case-sensitive) that every
/// match contains, not counting a run at the very start of the pattern
/// (the start filter covers that); empty if shorter than two units.
fn required_literal(node: &Node) -> Vec<u16> {
    struct Runs {
        cur: Vec<u16>,
        best: Vec<u16>,
        /// Something may have been consumed before the current run.
        after_start: bool,
        cur_after_start: bool,
    }
    impl Runs {
        fn push(&mut self, c: u32) {
            if self.cur.is_empty() {
                self.cur_after_start = self.after_start;
            }
            match u16::try_from(c) {
                Ok(u) => self.cur.push(u),
                Err(_) => {
                    let v = c - 0x10000;
                    self.cur.push(0xD800 + (v >> 10) as u16);
                    self.cur.push(0xDC00 + (v & 0x3FF) as u16);
                }
            }
        }
        fn flush(&mut self) {
            if self.cur_after_start && self.cur.len() > self.best.len() {
                self.best = std::mem::take(&mut self.cur);
            }
            self.cur.clear();
            self.after_start = true;
        }
        fn node(&mut self, node: &Node, depth: u32) {
            match node {
                Node::Char { c, ic: false } => self.push(*c),
                Node::Class {
                    set,
                    invert: false,
                    ic: false,
                } if set.as_single().is_some() => {
                    if let Some(c) = set.as_single() {
                        self.push(c);
                    }
                }
                // Assertions consume nothing: the run goes on.
                Node::Empty
                | Node::Bol { .. }
                | Node::Eol { .. }
                | Node::WordBoundary { .. }
                | Node::Look { .. } => {}
                Node::Seq(items) if depth < 64 => {
                    for n in items {
                        self.node(n, depth + 1);
                    }
                }
                Node::Group { body, .. } if depth < 64 => self.node(body, depth + 1),
                Node::Repeat { body, min, .. } if *min >= 1 && depth < 64 => {
                    // The body occurs at least once, but not next to what
                    // surrounds the loop.
                    self.flush();
                    self.node(body, depth + 1);
                    self.flush();
                }
                _ => self.flush(),
            }
        }
    }
    let mut r = Runs {
        cur: Vec::new(),
        best: Vec::new(),
        after_start: false,
        cur_after_start: false,
    };
    r.node(node, 0);
    r.flush();
    if r.best.len() >= 2 {
        r.best
    } else {
        Vec::new()
    }
}

/// Whether `needle` (not empty) occurs in `hay`.
fn contains_units(hay: &[u16], needle: &[u16]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return true;
    };
    let mut p = 0;
    while let Some(off) = hay.get(p..).and_then(|h| find_units(h, [first; 3])) {
        p += off + 1;
        if hay.get(p..).is_some_and(|h| h.starts_with(rest)) {
            return true;
        }
    }
    false
}

/// The code units an input character passing `test` can begin with, if
/// they are few and known (at most 3).
fn test_units(prog: &Program, test: Test) -> Option<Vec<u16>> {
    let unicode = prog.unicode;
    let unit = |c: u32| -> Option<u16> {
        match u16::try_from(c) {
            // A trail surrogate may be the second half of a pair: never a
            // place to start at in Unicode mode.
            Ok(u) if unicode && (0xDC00..=0xDFFF).contains(&u) => None,
            Ok(u) => Some(u),
            // A supplementary character: its lead surrogate.
            Err(_) => u16::try_from(0xD800 + ((c - 0x10000) >> 10)).ok(),
        }
    };
    match test {
        Test::Char(c) => unit(c).map(|u| vec![u]),
        Test::CharIc(x) if x < 128 => {
            // Canonicalize maps only ASCII characters to ASCII, except
            // U+017F and U+212A under simple case folding (u / v flags).
            let mut v: Vec<u16> = (0..128u16)
                .filter(|&u| canonicalize(u32::from(u), unicode) == x)
                .collect();
            if unicode {
                v.extend(
                    [0x17Fu16, 0x212A]
                        .into_iter()
                        .filter(|&u| canonicalize(u32::from(u), true) == x),
                );
            }
            Some(v)
        }
        Test::Set {
            idx,
            invert: false,
            ic: false,
        } => {
            let set = prog.sets.get(idx)?;
            let mut v = Vec::new();
            for &(a, b) in &set.ranges {
                if b.saturating_sub(a) >= 3 {
                    return None;
                }
                for c in a..=b {
                    v.push(unit(c)?);
                }
            }
            Some(v)
        }
        _ => None,
    }
}

impl Program {
    /// The ASCII units passing `test` (memoized per instruction).
    fn ascii_bits(&self, pc: usize, test: Test, memo: &mut [Option<u128>]) -> u128 {
        let compute = || {
            (0..128u32)
                .filter(|&c| self.test_char(test, c))
                .fold(0u128, |acc, c| acc | 1 << c)
        };
        match memo.get_mut(pc) {
            Some(b) => *b.get_or_insert_with(compute),
            None => compute(),
        }
    }

    /// Follows the instructions from `start` over at most `max_off`
    /// consumed characters: per lane (a new lane for each alternative met
    /// before anything is consumed, up to `max_lanes`), the ASCII units each
    /// offset can be. `None` when the analysis took more than `budget`
    /// states.
    fn walk(
        &self,
        start: usize,
        max_off: usize,
        max_lanes: usize,
        budget: usize,
        memo: &mut [Option<u128>],
    ) -> Option<Walk> {
        let max_off = max_off.min(MAX_PREFILTER);
        let mut w = Walk {
            sets: vec![[0; MAX_PREFILTER]],
            limits: vec![max_off],
            first_pcs: Vec::new(),
        };
        // States: (pc, offset, iterations of the `Repeat1` at `pc` so far, lane).
        let mut seen = std::collections::HashSet::new();
        let mut stack = vec![(start, 0usize, 0u64, 0usize)];
        let mut left = budget;
        while let Some(state) = stack.pop() {
            let (pc, d, n, lane) = state;
            if w.limits.get(lane).is_none_or(|&l| d >= l) || !seen.insert(state) {
                continue;
            }
            left = left.checked_sub(1)?;
            // A second branch met before anything is consumed gets a lane
            // of its own while there are lanes left.
            let fork = |w: &mut Walk| {
                if d == 0 && w.limits.len() < max_lanes {
                    w.sets.push([0; MAX_PREFILTER]);
                    w.limits.push(max_off);
                    w.limits.len() - 1
                } else {
                    lane
                }
            };
            match self.insts.get(pc) {
                Some(&Inst::One { test, back: false }) => {
                    if d == 0 {
                        w.first_pcs.push(pc);
                    }
                    let bits = self.ascii_bits(pc, test, memo);
                    if let Some(s) = w.sets.get_mut(lane).and_then(|s| s.get_mut(d)) {
                        *s |= bits;
                    }
                    stack.push((pc + 1, d + 1, 0, lane));
                }
                Some(&Inst::Repeat1 {
                    test,
                    back: false,
                    min,
                    max,
                    ..
                }) => {
                    if n >= min {
                        stack.push((pc + 1, d, 0, lane));
                    }
                    if max.is_none_or(|m| n < m) {
                        if d == 0 {
                            w.first_pcs.push(pc);
                        }
                        let bits = self.ascii_bits(pc, test, memo);
                        if let Some(s) = w.sets.get_mut(lane).and_then(|s| s.get_mut(d)) {
                            *s |= bits;
                        }
                        stack.push((pc, d + 1, n + 1, lane));
                    }
                }
                Some(Inst::Switch {
                    table,
                    ic,
                    back: false,
                }) => {
                    if d == 0 {
                        w.first_pcs.push(pc);
                    }
                    let mut bits = 0u128;
                    for &(key, target) in table {
                        for c in 0..128u32 {
                            let k = if *ic {
                                canonicalize(c, self.unicode)
                            } else {
                                c
                            };
                            if k == key {
                                bits |= 1 << c;
                            }
                        }
                        stack.push((target, d + 1, 0, lane));
                    }
                    if let Some(s) = w.sets.get_mut(lane).and_then(|s| s.get_mut(d)) {
                        *s |= bits;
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
                ) => stack.push((pc + 1, d, 0, lane)),
                Some(&Inst::Split { first, second, .. }) => {
                    let other = fork(&mut w);
                    stack.push((second, d, 0, other));
                    stack.push((first, d, 0, lane));
                }
                Some(&Inst::Jmp(t)) => stack.push((t, d, 0, lane)),
                // A lookaround consumes nothing: matching continues after it.
                Some(&Inst::LookStart { end, .. }) => stack.push((end, d, 0, lane)),
                Some(&Inst::LoopHead { enter, exit, .. }) => {
                    let other = fork(&mut w);
                    stack.push((exit, d, 0, other));
                    stack.push((enter, d, 0, lane));
                }
                Some(&Inst::LoopTail { head, .. }) => stack.push((head, d, 0, lane)),
                // A match may end here (or nothing is known from here on).
                _ => {
                    if let Some(l) = w.limits.get_mut(lane) {
                        *l = (*l).min(d);
                    }
                }
            }
        }
        Some(w)
    }

    /// What the instructions at `pc` can start with (one offset, one lane).
    fn admit_at(&self, pc: usize, memo: &mut [Option<u128>]) -> Admit {
        match self.walk(pc, 1, 1, SMALL_WALK_BUDGET, memo) {
            Some(w) if w.limits.first().is_some_and(|&l| l >= 1) => Admit {
                ascii: w.sets.first().map_or(u128::MAX, |s| s[0]),
                known: true,
            },
            _ => ANY,
        }
    }

    /// Computes the guards of `Split` / `LoopHead` and the follow sets of
    /// `Repeat1` (only where they can exclude something).
    fn add_admits(&mut self) {
        let mut memo = vec![None; self.insts.len()];
        let mut admits = Vec::new();
        let mut refs: Vec<(usize, u32)> = Vec::new();
        for (pc, inst) in self.insts.iter().enumerate() {
            let targets = match *inst {
                Inst::Split { first, second, .. } => [Some(first), Some(second)],
                Inst::LoopHead { enter, exit, .. } => [Some(enter), Some(exit)],
                Inst::Repeat1 { back: false, .. } => [Some(pc + 1), None],
                _ => continue,
            };
            let got: Vec<Admit> = targets
                .iter()
                .flatten()
                .map(|&t| self.admit_at(t, &mut memo))
                .collect();
            if got.iter().all(|a| !a.known) {
                continue;
            }
            let Ok(idx) = u32::try_from(admits.len()) else {
                break;
            };
            refs.push((pc, idx));
            admits.extend(got);
        }
        for (pc, idx) in refs {
            // A loop over characters that cannot start what follows it.
            let atomic = match self.insts.get(pc) {
                Some(&Inst::Repeat1 { test, .. }) => {
                    let follow = admits.get(idx as usize).copied().unwrap_or(ANY);
                    follow.known
                        && self.ascii_only(test)
                        && self.ascii_bits(pc, test, &mut memo) & follow.ascii == 0
                }
                _ => false,
            };
            match self.insts.get_mut(pc) {
                Some(Inst::Split { guard, .. } | Inst::LoopHead { guard, .. }) => *guard = idx,
                Some(Inst::Repeat1 {
                    follow, atomic: a, ..
                }) => {
                    *follow = idx;
                    *a = atomic;
                }
                _ => {}
            }
        }
        self.admits = admits;
    }

    /// Whether only ASCII characters pass `test`.
    fn ascii_only(&self, test: Test) -> bool {
        // Under simple case folding U+017F and U+212A canonicalize to ASCII
        // letters; otherwise non-ASCII characters never do.
        let folds_into = |hit: &dyn Fn(u32) -> bool| {
            self.unicode && [0x17F, 0x212A].iter().any(|&c| hit(canonicalize(c, true)))
        };
        match test {
            Test::Char(x) => x < 128,
            Test::CharIc(x) => x < 128 && !folds_into(&|k| k == x),
            Test::Set {
                idx,
                invert: false,
                ic,
            } => self.sets.get(idx).is_some_and(|set| {
                set.ranges.last().is_none_or(|&(_, b)| b < 128)
                    && !(ic && folds_into(&|k| set.contains(k)))
            }),
            _ => false,
        }
    }

    /// The entry `i` of [`Program::admits`] ([`ANY`] for [`NO_ADMIT`]).
    #[inline]
    fn admit(&self, i: u32) -> Admit {
        self.admits.get(i as usize).copied().unwrap_or(ANY)
    }

    /// Builds the start filter.
    ///
    /// `find_from` uses it to skip start positions without running the
    /// matcher (scans such as regex-dna's try a pattern at every position).
    fn prefilter(&self) -> Prefilter {
        let mut memo = vec![None; self.insts.len()];
        let Some(w) = self.walk(0, MAX_PREFILTER, MAX_LANES, WALK_BUDGET, &mut memo) else {
            return Prefilter::default();
        };
        let min_len = w.limits.iter().copied().min().unwrap_or(0);
        let len = w.limits.iter().copied().max().unwrap_or(0);
        if min_len == 0 {
            return Prefilter::default();
        }
        let mut tabs = vec![[0u8; 129]; len];
        let mut ends = vec![0u8; len];
        let mut all = 0u8;
        for (lane, (sets, &limit)) in w.sets.iter().zip(&w.limits).enumerate() {
            let bit = 1u8 << lane;
            all |= bit;
            for (k, tab) in tabs.iter_mut().enumerate() {
                let set = match sets.get(k) {
                    Some(&s) if k < limit => s,
                    _ => u128::MAX,
                };
                for (u, t) in tab.iter_mut().enumerate().take(128) {
                    if set & (1u128 << u) != 0 {
                        *t |= bit;
                    }
                }
                if let Some(t) = tab.get_mut(128) {
                    *t |= bit;
                }
            }
            for e in ends.iter_mut().skip(limit) {
                *e |= bit;
            }
        }
        // The units of the first character, when few: all consuming
        // instructions at offset 0 are known since every lane consumes.
        let mut units: Vec<u16> = Vec::new();
        let mut known = true;
        for &pc in &w.first_pcs {
            let got = match self.insts.get(pc) {
                Some(&Inst::One { test, .. } | &Inst::Repeat1 { test, .. }) => {
                    test_units(self, test)
                }
                Some(Inst::Switch {
                    table, ic: false, ..
                }) => table
                    .iter()
                    .map(|&(k, _)| test_units(self, Test::Char(k)).and_then(|v| v.first().copied()))
                    .collect(),
                _ => None,
            };
            match got {
                Some(v) => units.extend(v),
                None => known = false,
            }
        }
        units.sort_unstable();
        units.dedup();
        let units = match units.as_slice() {
            [a] if known => Some([*a; 3]),
            [a, b] if known => Some([*a, *b, *b]),
            [a, b, c] if known => Some([*a, *b, *c]),
            _ => None,
        };
        Prefilter {
            tabs,
            ends,
            all,
            min_len,
            units,
        }
    }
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

/// The first index in `hay` of one of the three `units`, 16 units at a time.
#[inline]
fn find_units(hay: &[u16], units: [u16; 3]) -> Option<usize> {
    let [a, b, c] = units;
    let hit = |u: u16| (u == a) | (u == b) | (u == c);
    let (chunks, rest) = hay.as_chunks::<16>();
    let mut base = 0;
    for chunk in chunks {
        if chunk.iter().fold(false, |acc, &u| acc | hit(u)) {
            return chunk.iter().position(|&u| hit(u)).map(|i| base + i);
        }
        base += 16;
    }
    rest.iter().position(|&u| hit(u)).map(|i| base + i)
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
                            guard: NO_ADMIT,
                        });
                        self.node(alt, back)?;
                        jumps.push(self.emit(Inst::Jmp(0)));
                        let next = self.insts.len();
                        self.patch(
                            split,
                            Inst::Split {
                                first: split + 1,
                                second: next,
                                guard: NO_ADMIT,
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
                            guard: NO_ADMIT,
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
                                    guard: NO_ADMIT,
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
                follow: NO_ADMIT,
                atomic: false,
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
                guard: NO_ADMIT,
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
    /// Greedy single-character loop at instruction `rep`, now at `pos`:
    /// give back one character (towards `limit`, where its minimum was
    /// reached) and resume after the loop.
    GreedyBack {
        rep: usize,
        pos: usize,
        limit: usize,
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

/// The matcher's buffers, kept per thread between matches so that a match
/// does not allocate them again.
#[derive(Default)]
struct Scratch {
    caps: Vec<usize>,
    regs: Vec<usize>,
    bt: Vec<Frame>,
    looks: Vec<usize>,
}

/// A backtracking stack larger than this (in frames) is not kept.
const KEEP_FRAMES: usize = 1 << 16;

thread_local! {
    static SCRATCH: std::cell::RefCell<Scratch> = const {
        std::cell::RefCell::new(Scratch {
            caps: Vec::new(),
            regs: Vec::new(),
            bt: Vec::new(),
            looks: Vec::new(),
        })
    };
}

/// Runs `f` with this thread's [`Scratch`] (fresh buffers if it is in use
/// or gone).
fn with_scratch<R>(mut f: impl FnMut(&mut Scratch) -> R) -> R {
    let done = SCRATCH.try_with(|c| {
        c.try_borrow_mut().ok().map(|mut s| {
            let r = f(&mut s);
            if s.bt.capacity() > KEEP_FRAMES {
                s.bt = Vec::new();
            }
            r
        })
    });
    match done {
        Ok(Some(r)) => r,
        _ => f(&mut Scratch::default()),
    }
}

struct Exec<'a> {
    prog: &'a Program,
    input: &'a [u16],
    /// The buffers, moved out of `home` for the search (fields of the
    /// executor itself, one load away in the matching loop) and back when
    /// it ends.
    s: Scratch,
    home: &'a mut Scratch,
    /// Number of resumable (non-undo) frames on `bt`. While it is zero no
    /// undo entries are needed: nothing could ever restore them.
    resumable: usize,
    pc: usize,
    pos: usize,
    budget: &'a mut u64,
}

impl Drop for Exec<'_> {
    fn drop(&mut self) {
        *self.home = std::mem::take(&mut self.s);
    }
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

/// Scans forward from `p` over at most `n` units passing `f`, stopping
/// before a surrogate when `unicode` (a pair is one character, handled by
/// the caller). Returns the new position and whether it stopped at a
/// surrogate.
#[inline(always)]
fn scan_units<F: Fn(u32) -> bool>(
    input: &[u16],
    p: usize,
    n: u64,
    unicode: bool,
    f: F,
) -> (usize, bool) {
    let rest = input.get(p..).unwrap_or(&[]);
    let lim = usize::try_from(n).unwrap_or(usize::MAX).min(rest.len());
    let rest = rest.get(..lim).unwrap_or(&[]);
    for (i, &u) in rest.iter().enumerate() {
        if unicode && (0xD800..=0xDFFF).contains(&u) {
            return (p + i, true);
        }
        if !f(u32::from(u)) {
            return (p + i, false);
        }
    }
    (p + rest.len(), false)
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
        with_scratch(|s| Exec::new(self, input, &mut *budget, s).run(start))
    }

    /// Scans forward from `start` (§22.2.7.2 RegExpBuiltinExec step 13).
    pub(crate) fn find_from(
        &self,
        input: &[u16],
        start: usize,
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
        if !self.required.is_empty()
            && !input
                .get(start..)
                .is_some_and(|h| contains_units(h, &self.required))
        {
            return Ok(None);
        }
        let Some(first) = self.next_start(input, start) else {
            return Ok(None);
        };
        with_scratch(|s| self.search(input, first, &mut *budget, s))
    }

    /// The loop of [`Program::find_from`] from a first candidate `start`.
    fn search(
        &self,
        input: &[u16],
        start: usize,
        budget: &mut u64,
        s: &mut Scratch,
    ) -> Result<Option<Captures>, MatchLimit> {
        let mut ex = Exec::new(self, input, budget, s);
        let mut start = start;
        loop {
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
            match self.next_start(input, start) {
                Some(p) => start = p,
                None => return Ok(None),
            }
        }
    }

    /// The first position at or after `p` where the start filter admits a
    /// match (positions it skips are never inside a surrogate pair).
    fn next_start(&self, input: &[u16], mut p: usize) -> Option<usize> {
        let pf = &self.pf;
        if pf.tabs.is_empty() {
            return (p <= input.len()).then_some(p);
        }
        if let Some(units) = pf.units {
            loop {
                p += find_units(input.get(p..)?, units)?;
                match self.lanes_at(input, p) {
                    Start::Try => return Some(p),
                    Start::Skip => p += 1,
                    Start::End => return None,
                }
            }
        }
        // A few positions one at a time (a global regexp often matches
        // right where the previous match ended), then blocks.
        for _ in 0..16 {
            match self.lanes_at(input, p) {
                Start::Try => return Some(p),
                Start::Skip => p += 1,
                Start::End => return None,
            }
        }
        match pf.tabs.len() {
            _ if self.unicode => self.scan_blocks::<1>(input, p),
            1 => self.scan_blocks::<1>(input, p),
            2 => self.scan_blocks::<2>(input, p),
            _ => self.scan_blocks::<3>(input, p),
        }
    }

    /// What the start filter says about a match starting at `start`.
    #[inline]
    fn lanes_at(&self, input: &[u16], start: usize) -> Start {
        let pf = &self.pf;
        let Some(rest) = input.get(start..) else {
            return Start::End;
        };
        if rest.len() < pf.min_len {
            return Start::End;
        }
        let mut m = pf.all;
        for (k, tab) in pf.tabs.iter().enumerate() {
            let Some(&u) = rest.get(k) else {
                m &= pf.ends.get(k).copied().unwrap_or(0);
                break;
            };
            if self.unicode && (0xD800..=0xDFFF).contains(&u) {
                // Offsets after a surrogate pair are not character offsets.
                break;
            }
            m &= tab[usize::from(u.min(128))];
            if m == 0 {
                return Start::Skip;
            }
        }
        if m == 0 { Start::Skip } else { Start::Try }
    }

    /// [`Program::next_start`] over blocks of 64 positions: a bit mask of
    /// the positions whose first `K` units the filter admits, computed
    /// without branches, then the full check of the candidates.
    fn scan_blocks<const K: usize>(&self, input: &[u16], mut p: usize) -> Option<usize> {
        let pf = &self.pf;
        let tabs: &[[u8; 129]; K] = pf.tabs.get(..K)?.try_into().ok()?;
        // Without Unicode mode the mask is the whole check when the filter
        // has no more offsets.
        let exact = !self.unicode && pf.tabs.len() <= K;
        let need = K.max(pf.min_len);
        loop {
            let hi = (input.len() + 1).checked_sub(need)?;
            if p >= hi {
                break;
            }
            let n = (hi - p).min(64);
            let w = input.get(p..p + n + K - 1)?;
            let mut m: u64 = 0;
            for (j, win) in w.windows(K).enumerate() {
                let mut b = 0xFFu8;
                for (tab, &u) in tabs.iter().zip(win) {
                    b &= tab[usize::from(u.min(128))];
                }
                m |= u64::from(b != 0) << j;
            }
            while m != 0 {
                let q = p + m.trailing_zeros() as usize;
                m &= m - 1;
                if exact {
                    return Some(q);
                }
                match self.lanes_at(input, q) {
                    Start::Try => return Some(q),
                    Start::Skip => {}
                    Start::End => return None,
                }
            }
            p += n;
        }
        loop {
            match self.lanes_at(input, p) {
                Start::Try => return Some(p),
                Start::Skip => p += 1,
                Start::End => return None,
            }
        }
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
    fn new(
        prog: &'a Program,
        input: &'a [u16],
        budget: &'a mut u64,
        home: &'a mut Scratch,
    ) -> Exec<'a> {
        let mut s = std::mem::take(home);
        // `run` fills them.
        s.caps.resize(prog.slots, NONE);
        s.caps.truncate(prog.slots);
        s.regs.resize(prog.regs, NONE);
        s.regs.truncate(prog.regs);
        Exec {
            prog,
            input,
            s,
            home,
            resumable: 0,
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

    /// `n` steps at once.
    #[inline]
    fn charge(&mut self, n: u64) -> Result<(), MatchLimit> {
        match self.budget.checked_sub(n) {
            Some(b) => {
                *self.budget = b;
                Ok(())
            }
            None => {
                *self.budget = 0;
                Err(MatchLimit)
            }
        }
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

    /// Reads up to `n` characters passing `test` from `p` (one step each):
    /// the new position and the number read.
    fn advance(
        &mut self,
        mut p: usize,
        test: Test,
        back: bool,
        n: u64,
    ) -> Result<(usize, u64), MatchLimit> {
        let mut count = 0u64;
        if !back && self.prog.fast {
            let (input, unicode) = (self.input, self.prog.unicode);
            loop {
                let left = n - count;
                let (np, at_surrogate) = match test {
                    Test::Char(x) => scan_units(input, p, left, unicode, |c| c == x),
                    Test::CharIc(x) => {
                        scan_units(input, p, left, unicode, |c| canonicalize(c, unicode) == x)
                    }
                    Test::Set { idx, invert, ic } => {
                        let Some(s) = self.prog.sets.get(idx) else {
                            break;
                        };
                        if ic {
                            scan_units(input, p, left, unicode, |c| {
                                s.contains(canonicalize(c, unicode)) != invert
                            })
                        } else {
                            scan_units(input, p, left, unicode, |c| s.contains(c) != invert)
                        }
                    }
                    Test::Dot { all: true } => scan_units(input, p, left, unicode, |_| true),
                    Test::Dot { all: false } => {
                        scan_units(input, p, left, unicode, |c| !is_line_terminator(c))
                    }
                };
                count += (np - p) as u64;
                p = np;
                if !at_surrogate || count >= n {
                    break;
                }
                match self.read_test(p, test, false) {
                    Some(np) => {
                        p = np;
                        count += 1;
                    }
                    None => break,
                }
            }
        } else {
            while count < n {
                match self.read_test(p, test, back) {
                    Some(np) => {
                        p = np;
                        count += 1;
                    }
                    None => break,
                }
            }
        }
        self.charge(count)?;
        Ok((p, count))
    }

    /// One character from `pos` towards `limit` (backwards for a forward
    /// loop), on character boundaries.
    #[inline]
    fn give_back_one(&self, pos: usize, limit: usize, back: bool) -> usize {
        if back {
            match self.read(pos, false) {
                Some((_, p)) if p <= limit => p,
                _ => pos + 1,
            }
        } else {
            match self.read(pos, true) {
                Some((_, p)) if p >= limit => p,
                _ => pos - 1,
            }
        }
    }

    /// From `pos` towards `limit` (both included), the first position where
    /// what follows the greedy loop at `rep` can start; `None` if there is
    /// none.
    fn give_back(
        &mut self,
        mut pos: usize,
        limit: usize,
        back: bool,
        follow: u32,
    ) -> Result<Option<usize>, MatchLimit> {
        let follow = self.prog.admit(follow);
        if back || !follow.known {
            return Ok(Some(pos));
        }
        loop {
            if follow.admits(self.input.get(pos)) {
                return Ok(Some(pos));
            }
            if pos == limit {
                return Ok(None);
            }
            self.step()?;
            pos = self.give_back_one(pos, limit, false);
        }
    }

    /// A lazy loop at `pos` after `count` characters: reads more characters
    /// while what follows the loop cannot start (it would fail there).
    /// `None` if the loop runs out first.
    #[allow(clippy::too_many_arguments)]
    fn lazy_extend(
        &mut self,
        mut pos: usize,
        mut count: u64,
        test: Test,
        back: bool,
        max: u64,
        follow: u32,
    ) -> Result<Option<(usize, u64)>, MatchLimit> {
        let follow = self.prog.admit(follow);
        if back || !follow.known {
            return Ok(Some((pos, count)));
        }
        loop {
            if follow.admits(self.input.get(pos)) {
                return Ok(Some((pos, count)));
            }
            if count >= max {
                return Ok(None);
            }
            match self.read_test(pos, test, false) {
                Some(np) => {
                    self.step()?;
                    pos = np;
                    count += 1;
                }
                None => return Ok(None),
            }
        }
    }

    fn push(&mut self, f: Frame) {
        if !f.is_undo() {
            self.resumable += 1;
        }
        self.s.bt.push(f);
    }

    fn pop(&mut self) -> Option<Frame> {
        let f = self.s.bt.pop()?;
        if !f.is_undo() {
            self.resumable = self.resumable.saturating_sub(1);
        }
        Some(f)
    }

    fn set_slot(&mut self, idx: usize, v: usize) {
        if let Some(s) = self.s.caps.get_mut(idx)
            && *s != v
        {
            if self.resumable > 0 {
                self.s.bt.push(Frame::Slot { idx, old: *s });
            }
            *s = v;
        }
    }

    fn set_reg(&mut self, idx: usize, v: usize) {
        if let Some(s) = self.s.regs.get_mut(idx)
            && *s != v
        {
            if self.resumable > 0 {
                self.s.bt.push(Frame::Reg { idx, old: *s });
            }
            *s = v;
        }
    }

    fn reg(&self, idx: usize) -> usize {
        self.s.regs.get(idx).copied().unwrap_or(NONE)
    }

    fn undo(&mut self, f: Frame) {
        match f {
            Frame::Slot { idx, old } => {
                if let Some(s) = self.s.caps.get_mut(idx) {
                    *s = old;
                }
            }
            Frame::Reg { idx, old } => {
                if let Some(s) = self.s.regs.get_mut(idx) {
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
                    self.s.looks.pop();
                    if negate {
                        // The body failed: the negative lookaround succeeds
                        // with the state from before it (§22.2.2.4 step 2.c).
                        self.pos = pos;
                        self.pc = end;
                        return Ok(true);
                    }
                }
                Frame::GreedyBack { rep, pos, limit } => {
                    self.step()?;
                    let Some(&Inst::Repeat1 { back, follow, .. }) = self.prog.insts.get(rep) else {
                        continue;
                    };
                    let np = self.give_back_one(pos, limit, back);
                    let Some(np) = self.give_back(np, limit, back, follow)? else {
                        continue;
                    };
                    if np != limit {
                        self.push(Frame::GreedyBack {
                            rep,
                            pos: np,
                            limit,
                        });
                    }
                    self.pos = np;
                    self.pc = rep + 1;
                    return Ok(true);
                }
                Frame::LazyMore { rep, pos, count } => {
                    self.step()?;
                    let Some(&Inst::Repeat1 {
                        test,
                        back,
                        max,
                        follow,
                        ..
                    }) = self.prog.insts.get(rep)
                    else {
                        continue;
                    };
                    let Some(np) = self.read_test(pos, test, back) else {
                        continue;
                    };
                    let max = max.unwrap_or(u64::MAX);
                    let Some((np, count)) =
                        self.lazy_extend(np, count.saturating_add(1), test, back, max, follow)?
                    else {
                        continue;
                    };
                    if count < max {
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

    fn run(&mut self, start: usize) -> Result<Option<Captures>, MatchLimit> {
        self.s.caps.fill(NONE);
        self.s.regs.fill(NONE);
        self.s.bt.clear();
        self.resumable = 0;
        self.s.looks.clear();
        self.pc = 0;
        self.pos = start;
        loop {
            self.step()?;
            let ok = self.exec_one()?;
            if let Some(done) = ok {
                if done {
                    if let Some(s) = self.s.caps.get_mut(0) {
                        *s = start;
                    }
                    if let Some(s) = self.s.caps.get_mut(1) {
                        *s = self.pos;
                    }
                    let caps = self
                        .s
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

    /// Which of the two branches of the guarded `Split` / `LoopHead` with
    /// admit entries `guard`, `guard + 1` can match at the current position.
    #[inline]
    fn guarded(&self, guard: u32) -> (bool, bool) {
        if guard == NO_ADMIT {
            return (true, true);
        }
        let u = self.input.get(self.pos);
        (
            self.prog.admit(guard).admits(u),
            self.prog.admit(guard.saturating_add(1)).admits(u),
        )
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
                follow,
                atomic,
            } => {
                let max = max.unwrap_or(u64::MAX);
                let (limit, count) = self.advance(pos, test, back, min)?;
                if count < min {
                    return Ok(None);
                }
                let rep = self.pc;
                if greedy {
                    let (p, _) = self.advance(limit, test, back, max.saturating_sub(min))?;
                    if atomic {
                        if !self.prog.admit(follow).admits(self.input.get(p)) {
                            return Ok(None);
                        }
                        self.pos = p;
                        self.pc = rep + 1;
                        return Ok(Some(false));
                    }
                    let Some(p) = self.give_back(p, limit, back, follow)? else {
                        return Ok(None);
                    };
                    if p != limit {
                        self.push(Frame::GreedyBack { rep, pos: p, limit });
                    }
                    self.pos = p;
                } else {
                    let Some((p, count)) =
                        self.lazy_extend(limit, count, test, back, max, follow)?
                    else {
                        return Ok(None);
                    };
                    if count < max && !atomic {
                        self.push(Frame::LazyMore { rep, pos: p, count });
                    }
                    self.pos = p;
                }
                self.pc = rep + 1;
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
            Inst::Split {
                first,
                second,
                guard,
            } => match self.guarded(guard) {
                (true, true) => {
                    self.push(Frame::Choice { pc: second, pos });
                    self.pc = first;
                }
                (true, false) => self.pc = first,
                (false, true) => self.pc = second,
                (false, false) => return Ok(None),
            },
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
                self.s.looks.push(self.s.bt.len());
                self.push(Frame::Look { pos, negate, end });
                self.pc += 1;
            }
            Inst::LookEnd => {
                let Some(i) = self.s.looks.pop() else {
                    return Ok(None);
                };
                let Some(&Frame::Look {
                    pos: saved,
                    negate,
                    end,
                }) = self.s.bt.get(i)
                else {
                    return Ok(None);
                };
                if negate {
                    // The body matched: the negative lookaround fails.
                    // Undo everything done since it started.
                    while self.s.bt.len() > i {
                        if let Some(f) = self.pop() {
                            self.undo(f);
                        }
                    }
                    return Ok(None);
                }
                // Positive: keep the captures (undo entries) but drop the
                // choice points inside the lookaround (in place).
                let mut kept = i;
                for r in i..self.s.bt.len() {
                    let Some(&f) = self.s.bt.get(r) else { break };
                    if f.is_undo() {
                        if let Some(slot) = self.s.bt.get_mut(kept) {
                            *slot = f;
                        }
                        kept += 1;
                    } else {
                        self.resumable = self.resumable.saturating_sub(1);
                    }
                }
                self.s.bt.truncate(kept);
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
                guard,
            } => {
                // §22.2.2.3.1 RepeatMatcher.
                let count = self.reg(reg) as u64;
                if max.is_some_and(|m| count >= m) {
                    self.pc = exit;
                } else if count < min {
                    self.pc = enter;
                } else {
                    let (can_enter, can_exit) = self.guarded(guard);
                    let (first, second, take_first, take_second) = if greedy {
                        (enter, exit, can_enter, can_exit)
                    } else {
                        (exit, enter, can_exit, can_enter)
                    };
                    match (take_first, take_second) {
                        (true, true) => {
                            self.push(Frame::Choice { pc: second, pos });
                            self.pc = first;
                        }
                        (true, false) => self.pc = first,
                        (false, true) => self.pc = second,
                        (false, false) => return Ok(None),
                    }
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
            let s = *self.s.caps.get(2 * g)?;
            let e = *self.s.caps.get(2 * g + 1)?;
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
