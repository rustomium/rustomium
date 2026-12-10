//! Math functions in colour channels: `calc()` and friends over numbers,
//! percentages, angles and the channel keywords of relative colours
//! (`calc(l - 0.2)`), kept unresolved for specified values and
//! serialized in their simplified form (CSS Values 4 §10.12–§10.13).

use rustomium_css_parser::{BlockKind, ComponentValue, Function, Token};

use crate::input::{Input, split_commas};
use crate::values::{Context, Length, LengthUnit, angle_to_deg};

/// How deep math functions may nest.
const MAX_DEPTH: u32 = 32;

/// The type of a math expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalcType {
    /// `<number>`
    Number,
    /// `<percentage>`
    Percentage,
    /// `<angle>` (degrees)
    Angle,
    /// `<length>`: only inside functions giving other types (`sign()`),
    /// resolved at computed-value time.
    Length,
}

/// A rounding strategy of `round()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rounding {
    /// `nearest` (the default)
    Nearest,
    /// `up`
    Up,
    /// `down`
    Down,
    /// `to-zero`
    ToZero,
}

/// A math function other than `calc()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MathFn {
    /// `min()`
    Min,
    /// `max()`
    Max,
    /// `clamp()`
    Clamp,
    /// `round()`
    Round(Rounding),
    /// `mod()`
    Mod,
    /// `rem()`
    Rem,
    /// `abs()`
    Abs,
    /// `sign()`
    Sign,
    /// `sin()`
    Sin,
    /// `cos()`
    Cos,
    /// `tan()`
    Tan,
    /// `asin()`
    Asin,
    /// `acos()`
    Acos,
    /// `atan()`
    Atan,
    /// `atan2()`
    Atan2,
    /// `pow()`
    Pow,
    /// `sqrt()`
    Sqrt,
    /// `hypot()`
    Hypot,
    /// `log()`
    Log,
    /// `exp()`
    Exp,
}

impl MathFn {
    fn name(self) -> &'static str {
        match self {
            MathFn::Min => "min",
            MathFn::Max => "max",
            MathFn::Clamp => "clamp",
            MathFn::Round(_) => "round",
            MathFn::Mod => "mod",
            MathFn::Rem => "rem",
            MathFn::Abs => "abs",
            MathFn::Sign => "sign",
            MathFn::Sin => "sin",
            MathFn::Cos => "cos",
            MathFn::Tan => "tan",
            MathFn::Asin => "asin",
            MathFn::Acos => "acos",
            MathFn::Atan => "atan",
            MathFn::Atan2 => "atan2",
            MathFn::Pow => "pow",
            MathFn::Sqrt => "sqrt",
            MathFn::Hypot => "hypot",
            MathFn::Log => "log",
            MathFn::Exp => "exp",
        }
    }
}

/// A node of a calculation tree.
#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    /// A number.
    Number(f64),
    /// A percentage (`50%` is `50.0`).
    Percentage(f64),
    /// An angle in degrees.
    Angle(f64),
    /// A channel keyword: its index in the keyword list (a `<number>`).
    Keyword(u8),
    /// A length and its unit (lowercase).
    Length(f64, Box<str>),
    /// A sum.
    Sum(Vec<Node>),
    /// A product.
    Product(Vec<Node>),
    /// `-x`.
    Negate(Box<Node>),
    /// `1 / x`.
    Invert(Box<Node>),
    /// Another math function.
    Func(MathFn, Vec<Node>),
}

/// Whether `name` is a math function.
pub fn is_math_function(name: &str) -> bool {
    math_fn(&name.to_ascii_lowercase()).is_some()
}

fn math_fn(name: &str) -> Option<Option<MathFn>> {
    Some(match name {
        "calc" | "-webkit-calc" => None,
        "min" => Some(MathFn::Min),
        "max" => Some(MathFn::Max),
        "clamp" => Some(MathFn::Clamp),
        "round" => Some(MathFn::Round(Rounding::Nearest)),
        "mod" => Some(MathFn::Mod),
        "rem" => Some(MathFn::Rem),
        "abs" => Some(MathFn::Abs),
        "sign" => Some(MathFn::Sign),
        "sin" => Some(MathFn::Sin),
        "cos" => Some(MathFn::Cos),
        "tan" => Some(MathFn::Tan),
        "asin" => Some(MathFn::Asin),
        "acos" => Some(MathFn::Acos),
        "atan" => Some(MathFn::Atan),
        "atan2" => Some(MathFn::Atan2),
        "pow" => Some(MathFn::Pow),
        "sqrt" => Some(MathFn::Sqrt),
        "hypot" => Some(MathFn::Hypot),
        "log" => Some(MathFn::Log),
        "exp" => Some(MathFn::Exp),
        _ => return None,
    })
}

/// Parses a math function whose identifiers may be `keywords` (matched
/// ASCII case-insensitively), simplified, with its type.
pub fn parse(f: &Function, keywords: &[&str]) -> Option<(Node, CalcType)> {
    let node = parse_fn(f, keywords, 0)?;
    let percentages = node.has_percentages();
    let node = node.simplify();
    let ty = node.ty()?;
    // (A percentage inside a calculation of another type, `sign(50%)`,
    // has nothing to resolve against.)
    (ty != CalcType::Length && (ty == CalcType::Percentage || !percentages))
        .then_some((node, ty))
}

fn parse_fn(f: &Function, kws: &[&str], depth: u32) -> Option<Node> {
    if depth > MAX_DEPTH {
        return None;
    }
    let name = f.name.to_ascii_lowercase();
    let Some(func) = math_fn(&name)? else {
        let mut input = Input::new(&f.arguments);
        let n = parse_sum(&mut input, kws, depth)?;
        return input.is_exhausted().then_some(n);
    };
    let mut parts = split_commas(&f.arguments);
    let mut func = func;
    if let MathFn::Round(_) = func
        && let Some(first) = parts.first()
    {
        let mut input = Input::new(first);
        let strategy = input.try_parse(|i| {
            let s = match i.ident()?.to_ascii_lowercase().as_str() {
                "nearest" => Rounding::Nearest,
                "up" => Rounding::Up,
                "down" => Rounding::Down,
                "to-zero" => Rounding::ToZero,
                _ => return None,
            };
            i.is_exhausted().then_some(s)
        });
        if let Some(s) = strategy {
            func = MathFn::Round(s);
            parts.remove(0);
        }
    }
    let mut args = Vec::with_capacity(parts.len());
    for part in parts {
        let mut input = Input::new(part);
        args.push(parse_sum(&mut input, kws, depth)?);
        if !input.is_exhausted() {
            return None;
        }
    }
    let ok = match func {
        MathFn::Min | MathFn::Max | MathFn::Hypot => !args.is_empty(),
        MathFn::Clamp => args.len() == 3,
        MathFn::Round(_) => matches!(args.len(), 1 | 2),
        MathFn::Mod | MathFn::Rem | MathFn::Atan2 | MathFn::Pow => args.len() == 2,
        MathFn::Log => matches!(args.len(), 1 | 2),
        _ => args.len() == 1,
    };
    if !ok {
        return None;
    }
    let node = Node::Func(func, args);
    node.ty()?;
    Some(node)
}

fn parse_sum(input: &mut Input<'_>, kws: &[&str], depth: u32) -> Option<Node> {
    let mut items = vec![parse_product(input, kws, depth)?];
    loop {
        let pos = input.position();
        if !input.peek_raw().is_some_and(ComponentValue::is_whitespace) {
            break;
        }
        input.skip_ws();
        let op = match input.peek_raw() {
            Some(v) if v.is_delim('+') => '+',
            Some(v) if v.is_delim('-') => '-',
            _ => {
                input.reset(pos);
                break;
            }
        };
        input.next_raw();
        if !input.peek_raw().is_some_and(ComponentValue::is_whitespace) {
            return None;
        }
        let rhs = parse_product(input, kws, depth)?;
        items.push(if op == '-' {
            Node::Negate(Box::new(rhs))
        } else {
            rhs
        });
    }
    Some(if items.len() == 1 {
        items.pop()?
    } else {
        Node::Sum(items)
    })
}

fn parse_product(input: &mut Input<'_>, kws: &[&str], depth: u32) -> Option<Node> {
    let mut items = vec![parse_value(input, kws, depth)?];
    loop {
        let pos = input.position();
        let op = match input.next() {
            Some(v) if v.is_delim('*') => '*',
            Some(v) if v.is_delim('/') => '/',
            _ => {
                input.reset(pos);
                break;
            }
        };
        let rhs = parse_value(input, kws, depth)?;
        items.push(if op == '/' {
            Node::Invert(Box::new(rhs))
        } else {
            rhs
        });
    }
    Some(if items.len() == 1 {
        items.pop()?
    } else {
        Node::Product(items)
    })
}

fn parse_value(input: &mut Input<'_>, kws: &[&str], depth: u32) -> Option<Node> {
    Some(match input.next()? {
        ComponentValue::Token(t, _) => match t {
            Token::Number(n) => Node::Number(n.value),
            Token::Percentage(n) => Node::Percentage(n.value),
            Token::Dimension(n, unit) => match angle_to_deg(1.0, unit) {
                Some(deg) => Node::Angle(f64::from(deg) * n.value),
                None => {
                    LengthUnit::from_name(unit)?;
                    Node::Length(n.value, unit.to_ascii_lowercase().into())
                }
            },
            Token::Ident(s) => {
                if let Some(i) = kws.iter().position(|k| k.eq_ignore_ascii_case(s)) {
                    return Some(Node::Keyword(i as u8));
                }
                match s.to_ascii_lowercase().as_str() {
                    "e" => Node::Number(std::f64::consts::E),
                    "pi" => Node::Number(std::f64::consts::PI),
                    "infinity" => Node::Number(f64::INFINITY),
                    "-infinity" => Node::Number(f64::NEG_INFINITY),
                    "nan" => Node::Number(f64::NAN),
                    _ => return None,
                }
            }
            _ => return None,
        },
        ComponentValue::Block(b) if b.kind == BlockKind::Paren => {
            let mut inner = Input::new(&b.contents);
            let n = parse_sum(&mut inner, kws, depth + 1)?;
            if !inner.is_exhausted() {
                return None;
            }
            n
        }
        ComponentValue::Function(f) => parse_fn(f, kws, depth + 1)?,
        ComponentValue::Block(_) => return None,
    })
}

fn same_type(items: &[Node]) -> Option<CalcType> {
    let mut ty = None;
    for n in items {
        let t = n.ty()?;
        if ty.is_some_and(|x| x != t) {
            return None;
        }
        ty = Some(t);
    }
    ty
}

fn leaf(v: f64, ty: CalcType) -> Node {
    match ty {
        CalcType::Number => Node::Number(v),
        CalcType::Percentage => Node::Percentage(v),
        CalcType::Angle => Node::Angle(v),
        CalcType::Length => Node::Length(v, "px".into()),
    }
}

impl Node {
    /// The type, or `None` when ill-typed.
    pub fn ty(&self) -> Option<CalcType> {
        use CalcType as T;
        Some(match self {
            Node::Number(_) | Node::Keyword(_) => T::Number,
            Node::Percentage(_) => T::Percentage,
            Node::Angle(_) => T::Angle,
            Node::Length(..) => T::Length,
            Node::Negate(n) => n.ty()?,
            Node::Invert(n) => {
                if n.ty()? != T::Number {
                    return None;
                }
                T::Number
            }
            Node::Sum(items) => same_type(items)?,
            Node::Product(items) => {
                let mut ty = T::Number;
                for t in items.iter().map(Node::ty) {
                    match (ty, t?) {
                        (T::Number, t) => ty = t,
                        (_, T::Number) => {}
                        _ => return None,
                    }
                }
                ty
            }
            Node::Func(f, args) => match f {
                MathFn::Min
                | MathFn::Max
                | MathFn::Clamp
                | MathFn::Round(_)
                | MathFn::Mod
                | MathFn::Rem
                | MathFn::Hypot
                | MathFn::Abs => same_type(args)?,
                MathFn::Sign => {
                    args[0].ty()?;
                    T::Number
                }
                MathFn::Sin | MathFn::Cos | MathFn::Tan => match args[0].ty()? {
                    T::Number | T::Angle => T::Number,
                    T::Percentage | T::Length => return None,
                },
                MathFn::Asin | MathFn::Acos | MathFn::Atan => {
                    if args[0].ty()? != T::Number {
                        return None;
                    }
                    T::Angle
                }
                MathFn::Atan2 => {
                    same_type(args)?;
                    T::Angle
                }
                MathFn::Pow | MathFn::Sqrt | MathFn::Log | MathFn::Exp => {
                    if same_type(args)? != T::Number {
                        return None;
                    }
                    T::Number
                }
            },
        })
    }

    /// Whether the tree has channel keywords.
    pub fn has_keywords(&self) -> bool {
        match self {
            Node::Keyword(_) => true,
            Node::Number(_) | Node::Percentage(_) | Node::Angle(_) | Node::Length(..) => false,
            Node::Negate(n) | Node::Invert(n) => n.has_keywords(),
            Node::Sum(v) | Node::Product(v) | Node::Func(_, v) => v.iter().any(Node::has_keywords),
        }
    }

    fn numeric(&self) -> Option<(f64, CalcType)> {
        match *self {
            Node::Number(v) => Some((v, CalcType::Number)),
            Node::Percentage(v) => Some((v, CalcType::Percentage)),
            Node::Angle(v) => Some((v, CalcType::Angle)),
            _ => None,
        }
    }

    /// Whether the tree has percentages.
    pub fn has_percentages(&self) -> bool {
        match self {
            Node::Percentage(_) => true,
            Node::Number(_) | Node::Angle(_) | Node::Keyword(_) | Node::Length(..) => false,
            Node::Negate(n) | Node::Invert(n) => n.has_percentages(),
            Node::Sum(v) | Node::Product(v) | Node::Func(_, v) => {
                v.iter().any(Node::has_percentages)
            }
        }
    }

    /// Whether the tree has lengths (and resolves at computed-value time).
    pub fn has_lengths(&self) -> bool {
        match self {
            Node::Length(..) => true,
            Node::Number(_) | Node::Percentage(_) | Node::Angle(_) | Node::Keyword(_) => false,
            Node::Negate(n) | Node::Invert(n) => n.has_lengths(),
            Node::Sum(v) | Node::Product(v) | Node::Func(_, v) => v.iter().any(Node::has_lengths),
        }
    }

    /// Evaluates with the channel keywords' values (missing ones are 0),
    /// lengths in px for a default context.
    pub fn eval(&self, kws: &[Option<f64>]) -> f64 {
        self.eval_in(kws, &Context::default())
    }

    /// Evaluates with the channel keywords' values (missing ones are 0),
    /// lengths in px in `ctx`.
    pub fn eval_in(&self, kws: &[Option<f64>], ctx: &Context) -> f64 {
        match self {
            Node::Number(v) | Node::Percentage(v) | Node::Angle(v) => *v,
            Node::Length(v, unit) => LengthUnit::from_name(unit).map_or(0.0, |unit| {
                f64::from(
                    Length {
                        value: *v as f32,
                        unit,
                    }
                    .to_px(ctx),
                )
            }),
            Node::Keyword(i) => kws.get(usize::from(*i)).copied().flatten().unwrap_or(0.0),
            Node::Sum(items) => items.iter().map(|n| n.eval_in(kws, ctx)).sum(),
            Node::Product(items) => items.iter().map(|n| n.eval_in(kws, ctx)).product(),
            Node::Negate(n) => -n.eval_in(kws, ctx),
            Node::Invert(n) => 1.0 / n.eval_in(kws, ctx),
            Node::Func(f, args) => {
                let a = |i: usize| args[i].eval_in(kws, ctx);
                let to_rad = |n: &Node, v: f64| {
                    if n.ty() == Some(CalcType::Angle) {
                        v.to_radians()
                    } else {
                        v
                    }
                };
                match f {
                    MathFn::Min => {
                        args.iter()
                            .map(|n| n.eval_in(kws, ctx))
                            .fold(f64::INFINITY, |m, v| {
                                if v.is_nan() || m.is_nan() {
                                    f64::NAN
                                } else {
                                    m.min(v)
                                }
                            })
                    }
                    MathFn::Max => {
                        args.iter()
                            .map(|n| n.eval_in(kws, ctx))
                            .fold(f64::NEG_INFINITY, |m, v| {
                                if v.is_nan() || m.is_nan() {
                                    f64::NAN
                                } else {
                                    m.max(v)
                                }
                            })
                    }
                    MathFn::Clamp => {
                        let (lo, v, hi) = (a(0), a(1), a(2));
                        if lo.is_nan() || v.is_nan() || hi.is_nan() {
                            f64::NAN
                        } else {
                            v.min(hi).max(lo)
                        }
                    }
                    MathFn::Round(s) => {
                        let v = a(0);
                        let step = if args.len() > 1 { a(1) } else { 1.0 };
                        if step == 0.0 {
                            return f64::NAN;
                        }
                        if step.is_infinite() {
                            return if v.is_infinite() {
                                f64::NAN
                            } else {
                                0.0 * v.signum()
                            };
                        }
                        let q = v / step;
                        let r = match s {
                            Rounding::Nearest => (q + 0.5).floor(),
                            Rounding::Up => q.ceil(),
                            Rounding::Down => q.floor(),
                            Rounding::ToZero => q.trunc(),
                        };
                        r * step
                    }
                    MathFn::Mod => {
                        let (x, y) = (a(0), a(1));
                        x - y * (x / y).floor()
                    }
                    MathFn::Rem => a(0) % a(1),
                    MathFn::Abs => a(0).abs(),
                    MathFn::Sign => {
                        let v = a(0);
                        if v == 0.0 || v.is_nan() {
                            v
                        } else {
                            v.signum()
                        }
                    }
                    MathFn::Sin => to_rad(&args[0], a(0)).sin(),
                    MathFn::Cos => to_rad(&args[0], a(0)).cos(),
                    MathFn::Tan => to_rad(&args[0], a(0)).tan(),
                    MathFn::Asin => a(0).asin().to_degrees(),
                    MathFn::Acos => a(0).acos().to_degrees(),
                    MathFn::Atan => a(0).atan().to_degrees(),
                    MathFn::Atan2 => a(0).atan2(a(1)).to_degrees(),
                    MathFn::Pow => a(0).powf(a(1)),
                    MathFn::Sqrt => a(0).sqrt(),
                    MathFn::Hypot => args
                        .iter()
                        .map(|n| n.eval_in(kws, ctx).powi(2))
                        .sum::<f64>()
                        .sqrt(),
                    MathFn::Log => {
                        if args.len() > 1 {
                            a(0).ln() / a(1).ln()
                        } else {
                            a(0).ln()
                        }
                    }
                    MathFn::Exp => a(0).exp(),
                }
            }
        }
    }

    /// Simplifies the tree (CSS Values 4 §10.13, "simplify a calculation
    /// tree"): constant subtrees fold, sums and products flatten and
    /// combine their numeric terms.
    pub fn simplify(self) -> Node {
        match self {
            Node::Number(_)
            | Node::Percentage(_)
            | Node::Angle(_)
            | Node::Keyword(_)
            | Node::Length(..) => self,
            Node::Negate(n) => match n.simplify() {
                Node::Number(v) => Node::Number(-v),
                Node::Length(v, unit) => Node::Length(-v, unit),
                Node::Percentage(v) => Node::Percentage(-v),
                Node::Angle(v) => Node::Angle(-v),
                Node::Negate(inner) => *inner,
                other => Node::Negate(Box::new(other)),
            },
            Node::Invert(n) => match n.simplify() {
                Node::Number(v) => Node::Number(1.0 / v),
                Node::Invert(inner) => *inner,
                other => Node::Invert(Box::new(other)),
            },
            Node::Sum(items) => {
                let mut flat = Vec::new();
                for n in items {
                    match n.simplify() {
                        Node::Sum(inner) => flat.extend(inner),
                        other => flat.push(other),
                    }
                }
                let mut sums: [Option<f64>; 3] = [None; 3];
                let mut rest = Vec::new();
                for n in flat {
                    match n.numeric() {
                        Some((v, ty)) => {
                            let i = ty as usize;
                            sums[i] = Some(sums[i].unwrap_or(0.0) + v);
                        }
                        None => rest.push(n),
                    }
                }
                let mut out: Vec<Node> = Vec::new();
                for (i, ty) in [CalcType::Number, CalcType::Percentage, CalcType::Angle]
                    .into_iter()
                    .enumerate()
                {
                    if let Some(v) = sums[i] {
                        out.push(leaf(v, ty));
                    }
                }
                out.extend(rest);
                if out.len() == 1 {
                    out.pop().unwrap_or(Node::Number(0.0))
                } else {
                    Node::Sum(out)
                }
            }
            Node::Product(items) => {
                let mut flat = Vec::new();
                for n in items {
                    match n.simplify() {
                        Node::Product(inner) => flat.extend(inner),
                        other => flat.push(other),
                    }
                }
                let mut factor: Option<f64> = None;
                let mut rest = Vec::new();
                for n in flat {
                    match n {
                        Node::Number(v) => factor = Some(factor.unwrap_or(1.0) * v),
                        other => rest.push(other),
                    }
                }
                // A number times one numeric value folds into it.
                if rest.len() == 1
                    && let Some((v, ty)) = rest[0].numeric()
                {
                    return leaf(v * factor.unwrap_or(1.0), ty);
                }
                if rest.is_empty() {
                    return Node::Number(factor.unwrap_or(1.0));
                }
                let mut out = Vec::with_capacity(rest.len() + 1);
                if let Some(f) = factor {
                    out.push(Node::Number(f));
                }
                // Numeric values before the rest.
                rest.sort_by_key(|n| n.numeric().is_none());
                out.extend(rest);
                if out.len() == 1 {
                    out.pop().unwrap_or(Node::Number(0.0))
                } else {
                    Node::Product(out)
                }
            }
            Node::Func(f, args) => {
                let args: Vec<Node> = args.into_iter().map(Node::simplify).collect();
                let node = Node::Func(f, args);
                if !node.has_keywords()
                    && let Node::Func(_, args) = &node
                    && args.iter().all(|a| a.numeric().is_some())
                    && let Some(ty) = node.ty()
                {
                    return leaf(node.eval(&[]), ty);
                }
                node
            }
        }
    }

    /// Serializes as a top-level math function.
    pub fn to_css(&self, kws: &[&str]) -> String {
        let mut s = String::new();
        match self {
            Node::Func(..) => self.write(&mut s, kws),
            Node::Sum(_) | Node::Product(_) | Node::Negate(_) | Node::Invert(_) => {
                s.push_str("calc");
                self.write(&mut s, kws);
            }
            _ => {
                s.push_str("calc(");
                self.write(&mut s, kws);
                s.push(')');
            }
        }
        s
    }

    fn write(&self, s: &mut String, kws: &[&str]) {
        match self {
            Node::Number(v) => s.push_str(&number(*v)),
            Node::Percentage(v) => {
                s.push_str(&number(*v));
                s.push('%');
            }
            Node::Angle(v) => {
                s.push_str(&number(*v));
                s.push_str("deg");
            }
            Node::Length(v, unit) => {
                s.push_str(&number(*v));
                s.push_str(unit);
            }
            Node::Keyword(i) => s.push_str(kws.get(usize::from(*i)).copied().unwrap_or("")),
            Node::Sum(items) => {
                s.push('(');
                for (i, n) in items.iter().enumerate() {
                    if i == 0 {
                        n.write(s, kws);
                        continue;
                    }
                    match n {
                        Node::Negate(inner) => {
                            s.push_str(" - ");
                            inner.write(s, kws);
                        }
                        Node::Length(v, unit) if *v < 0.0 => {
                            s.push_str(" - ");
                            Node::Length(-v, unit.clone()).write(s, kws);
                        }
                        _ if n.numeric().is_some_and(|(v, _)| v < 0.0) => {
                            s.push_str(" - ");
                            if let Some((v, ty)) = n.numeric() {
                                leaf(-v, ty).write(s, kws);
                            }
                        }
                        _ => {
                            s.push_str(" + ");
                            n.write(s, kws);
                        }
                    }
                }
                s.push(')');
            }
            Node::Product(items) => {
                s.push('(');
                for (i, n) in items.iter().enumerate() {
                    if i == 0 {
                        n.write(s, kws);
                        continue;
                    }
                    match n {
                        Node::Invert(inner) => {
                            s.push_str(" / ");
                            inner.write(s, kws);
                        }
                        _ => {
                            s.push_str(" * ");
                            n.write(s, kws);
                        }
                    }
                }
                s.push(')');
            }
            Node::Negate(n) => {
                s.push_str("(-1 * ");
                n.write(s, kws);
                s.push(')');
            }
            Node::Invert(n) => {
                s.push_str("(1 / ");
                n.write(s, kws);
                s.push(')');
            }
            Node::Func(f, args) => {
                s.push_str(f.name());
                s.push('(');
                if let MathFn::Round(r) = f {
                    let name = match r {
                        Rounding::Nearest => "",
                        Rounding::Up => "up, ",
                        Rounding::Down => "down, ",
                        Rounding::ToZero => "to-zero, ",
                    };
                    s.push_str(name);
                }
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        s.push_str(", ");
                    }
                    // Arguments are calculations of their own: a top-level
                    // sum or product has no parentheses.
                    match a {
                        Node::Sum(_) | Node::Product(_) => {
                            let mut inner = String::new();
                            a.write(&mut inner, kws);
                            s.push_str(&inner[1..inner.len() - 1]);
                        }
                        _ => a.write(s, kws),
                    }
                }
                s.push(')');
            }
        }
    }
}

/// Formats a number: at most six decimals, `infinity`, `-infinity`, `NaN`.
pub fn number(v: f64) -> String {
    if v.is_nan() {
        return "NaN".into();
    }
    if v.is_infinite() {
        return if v > 0.0 { "infinity" } else { "-infinity" }.into();
    }
    let r = (v * 1e6).round() / 1e6;
    let r = if r == 0.0 { 0.0 } else { r };
    let mut s = format!("{r}");
    if s.contains('e') {
        s = format!("{r:.6}");
        while s.contains('.') && (s.ends_with('0') || s.ends_with('.')) {
            s.pop();
        }
    }
    s
}
