//! The text form of a graph (`OXJS_IR_DUMP`).
//!
//! ```text
//! b3 (pc 12) [v4:i v5:f]:
//!   v6:i = CheckedInt32Arith(Add) v4, v7  @14 s2
//!   FrameStore(Reg(3)) v9  @15
//!   branch v10, b4(v6), b6()
//! ```
//!
//! Values are `v<n>:<rep>` (`t` tagged, `i` int32, `f` float64, `b` bool);
//! `@<pc>` is the bytecode instruction; `s<n>` the frame state. States are
//! listed after the blocks. Stage (a) has no parser yet: the format is for
//! reading (design-jsir.md §9.6 asks for one to test passes on hand-written
//! graphs; it comes with the first pass in stage (b)).

use std::fmt::Write as _;

use super::effects;
use super::graph::{BlockKind, Edge, Graph, Term};
use super::state::Mode;
use crate::codegen::Source;

fn edge(e: &Edge) -> String {
    let args: Vec<String> = e.args.iter().map(|a| format!("{a:?}")).collect();
    format!("{:?}({})", e.to, args.join(", "))
}

/// The graph as text; `code` (optional) adds the bytecode of bridges.
pub(crate) fn write(g: &Graph, code: &Source) -> String {
    let mut s = String::new();
    for (i, b) in g.blocks.iter().enumerate() {
        let kind = match b.kind {
            BlockKind::Normal => String::new(),
            BlockKind::Entry => " entry".into(),
            BlockKind::PcEntry(pc) => format!(" entry@{pc}"),
            BlockKind::BackEdge => " backedge".into(),
        };
        let params: Vec<String> = b
            .params
            .iter()
            .map(|&p| format!("{p:?}:{}", g.inst(p).rep.name()))
            .collect();
        let _ = writeln!(s, "b{i}{kind} (pc {}) [{}]:", b.pc, params.join(" "));
        for &v in &b.insts {
            let d = g.inst(v);
            let args: Vec<String> = d.args.iter().map(|a| format!("{a:?}")).collect();
            let def = if d.op.has_result() {
                format!("{v:?}:{}<{:?}> = ", d.rep.name(), d.ty)
            } else {
                String::new()
            };
            let st = d.state.map(|st| format!(" {st:?}")).unwrap_or_default();
            let insn = match d.op {
                super::graph::Op::Insn(pc) => code
                    .insns
                    .get(pc as usize)
                    .map(|i| format!("  ; {i:?}"))
                    .unwrap_or_default(),
                _ => String::new(),
            };
            let fx = effects::describe(effects::of(
                d.op,
                match d.op {
                    super::graph::Op::Insn(pc) => code.insns.get(pc as usize),
                    _ => None,
                },
            ));
            let fx = if fx.is_empty() {
                String::new()
            } else {
                format!(" [{fx}]")
            };
            let _ = writeln!(
                s,
                "  {def}{:?} {}  @{}{st}{fx}{insn}",
                d.op,
                args.join(", "),
                d.pc
            );
        }
        let t = match &b.term {
            Term::Unset => "<no terminator>".to_owned(),
            Term::Jump(e) => format!("jump {}", edge(e)),
            Term::Branch { cond, then, else_ } => {
                format!("branch {cond:?}, {}, {}", edge(then), edge(else_))
            }
            Term::Return { pc } => format!("return  @{pc}"),
            Term::Leave(st) => format!("leave {st:?}"),
            Term::Deopt(st) => format!("deopt {st:?}"),
            Term::Bridge {
                pc,
                next,
                target,
                state,
            } => {
                let insn = code
                    .insns
                    .get(*pc as usize)
                    .map(|i| format!("  ; {i:?}"))
                    .unwrap_or_default();
                format!(
                    "bridge @{pc} next {} target {} {state:?}{insn}",
                    next.as_ref().map_or("exit".into(), edge),
                    target.as_ref().map_or("exit".into(), edge)
                )
            }
        };
        let _ = writeln!(s, "  {t}");
    }
    for (i, st) in g.states.iter().enumerate() {
        let regs: Vec<String> = st.regs.iter().map(|(r, v)| format!("r{r}={v:?}")).collect();
        let _ = writeln!(
            s,
            "s{i}: {} @{} reason {:#x}{} [{}]",
            match st.mode {
                Mode::Before => "before",
                Mode::After => "after",
            },
            st.pc,
            st.reason,
            st.acc.map(|a| format!(" acc={a:?}")).unwrap_or_default(),
            regs.join(" ")
        );
        for f in &st.inlined {
            let _ = writeln!(
                s,
                "    inlined @{} {:?} site {:?} slot {:#x}{} [{}]",
                f.pc,
                f.mode,
                f.site,
                f.callee_slot,
                f.acc.map(|a| format!(" acc={a:?}")).unwrap_or_default(),
                f.regs
                    .iter()
                    .map(|v| format!("{v:?}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
        }
    }
    s
}
