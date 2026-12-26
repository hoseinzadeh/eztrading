//! The standard library the simulator adds for bigger strategies: math,
//! strings, lists and maps, assignment into lists and maps, and `format`.
//! Indicators are in `indicators.rs` and AI calls in `ai.rs`.

use super::{Env, Fail, Interp, Value, R};
use crate::ast::{BinOp, Expr};
use std::collections::BTreeMap;

/// Functions every strategy can call (besides its own `fn`s and events).
pub(crate) const FUNCTIONS: &[&str] = &[
    "printf", "sleep", "abs", "min", "max", "sqrt", "pow", "ln", "log", "log10", "exp", "floor", "ceil", "round", "div", "clamp", "sign", "len", "str",
    "num", "format", "sum", "mean", "Map", "bar_index", "crosses_above", "crosses_below", "is_nan",
];

/// Methods that change the list or map they are called on.
pub(super) fn mutates(target: &Value, method: &str) -> bool {
    match target {
        Value::List(_) => matches!(method, "push" | "pop" | "insert" | "remove" | "clear" | "sort" | "reverse" | "extend"),
        Value::Map(_) => matches!(method, "set" | "remove" | "clear"),
        _ => false,
    }
}

/// `printf`-style formatting: `%s`, `%d`, `%f`, `%.2f`, `%%`. A conversion
/// without a precision shows the value as SML prints it.
pub(super) fn format_values(fmt: &str, args: &[Value]) -> String {
    let mut rest = args.iter();
    let mut out = String::new();
    let mut chars = fmt.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        if chars.peek() == Some(&'%') {
            chars.next();
            out.push('%');
            continue;
        }
        // Flags and width are accepted and ignored; precision is honoured.
        let mut precision: Option<usize> = None;
        while matches!(chars.peek(), Some('-' | '+' | ' ' | '#' | '0'..='9')) {
            chars.next();
        }
        if chars.peek() == Some(&'.') {
            chars.next();
            let mut digits = String::new();
            while let Some(d) = chars.peek().filter(|d| d.is_ascii_digit()) {
                digits.push(*d);
                chars.next();
            }
            precision = digits.parse().ok().or(Some(0));
        }
        while matches!(chars.peek(), Some('l' | 'h' | 'z')) {
            chars.next();
        }
        let conv = chars.next();
        let Some(v) = rest.next() else { continue };
        let n = match v {
            Value::Num(n) | Value::Dur(n) => Some(*n),
            _ => None,
        };
        match (conv, n, precision) {
            (Some('d' | 'i' | 'u'), Some(n), _) => out.push_str(&format!("{}", n.trunc() as i64)),
            (Some('f' | 'e' | 'g'), Some(n), Some(p)) => out.push_str(&format!("{n:.p$}")),
            _ => out.push_str(&v.show()),
        }
    }
    out
}

fn key_of(v: &Value) -> String {
    match v {
        Value::Str(s) => s.clone(),
        other => other.show(),
    }
}

impl<'a> Interp<'a> {
    /// `name = v`, `xs[i] = v`, `m["k"] = v`, `m.k = v`, nested as deep as needed.
    pub(super) fn assign_place(&mut self, env: &mut Env, target: &Expr, v: Value) -> R<()> {
        match target {
            Expr::Ident(name) => self.assign(env, name, v),
            Expr::Index(base, idx) if idx.len() == 1 => {
                let cur = self.eval(base, env)?;
                let i = self.eval(&idx[0], env)?;
                let changed = match cur {
                    Value::List(mut items) => {
                        let n = self.num(&i)?.floor();
                        let k = if n < 0.0 { items.len() as f64 + n } else { n };
                        if k < 0.0 || k as usize >= items.len() {
                            return self.err(format!("list index out of range (the list has {} item(s)); use push to add", items.len()));
                        }
                        items[k as usize] = v;
                        Value::List(items)
                    }
                    Value::Map(mut m) => {
                        m.insert(key_of(&i), v);
                        Value::Map(m)
                    }
                    other => return self.err(format!("cannot assign into {}", other.kind())),
                };
                self.assign_place(env, base, changed)
            }
            Expr::Member(base, field) => match self.eval(base, env)? {
                Value::Map(mut m) => {
                    m.insert(field.clone(), v);
                    self.assign_place(env, base, Value::Map(m))
                }
                other => self.err(format!("cannot assign to `.{field}` of {}", other.kind())),
            },
            other => self.err(format!("cannot assign to `{}`", crate::ast::show(other))),
        }
    }

    /// Operators on values other than numbers: string joining and comparison,
    /// equality of lists, maps and other values. `None`: use number rules.
    pub(super) fn binop_more(&self, op: BinOp, a: &Value, b: &Value) -> R<Option<Value>> {
        use BinOp::*;
        let numeric = |v: &Value| matches!(v, Value::Num(_) | Value::Dur(_) | Value::Bool(_) | Value::Pos { .. } | Value::Tick { .. } | Value::Ind { .. });
        if numeric(a) && numeric(b) {
            return Ok(None);
        }
        Ok(Some(match (op, a, b) {
            (Add, Value::Str(_), _) | (Add, _, Value::Str(_)) => {
                let show = |v: &Value| -> R<String> {
                    Ok(match v {
                        Value::Tick { .. } | Value::Ind { .. } => Value::Num(self.num(v)?).show(),
                        other => other.show(),
                    })
                };
                Value::Str(show(a)? + &show(b)?)
            }
            (Add, Value::List(x), Value::List(y)) => Value::List(x.iter().chain(y).cloned().collect()),
            (Lt | Le | Gt | Ge, Value::Str(x), Value::Str(y)) => Value::Bool(match op {
                Lt => x < y,
                Le => x <= y,
                Gt => x > y,
                _ => x >= y,
            }),
            (Eq, x, y) => Value::Bool(x == y),
            (Ne, x, y) => Value::Bool(x != y),
            (_, Value::Str(_), _) | (_, _, Value::Str(_)) => return self.err("strings support `+` (joining), comparisons, `==` and `!=`"),
            _ => return Ok(None),
        }))
    }

    pub(super) fn field_more(&self, obj: &Value, field: &str) -> R<Value> {
        match obj {
            Value::Map(m) => match m.get(field) {
                Some(v) => Ok(v.clone()),
                None => self.err(format!("the map has no key `{field}` (use .get(\"{field}\", default) when it may be missing)")),
            },
            Value::Ind { .. } if field == "value" => Ok(Value::Num(self.num(obj)?)),
            other => self.err(format!("{} has no field `{field}`", other.kind())),
        }
    }

    pub(super) fn index_more(&self, base: Value, idx: Value) -> R<Value> {
        match (base, idx) {
            // `ticker[-3]`: three bars back.
            (Value::Tick { sym, off }, Value::Num(n)) => Ok(Value::Tick { sym, off: off + n.round() as i64 }),
            (Value::Ind { kind, sym, n, off }, Value::Num(k)) => Ok(Value::Ind { kind, sym, n, off: off + k.round() as i64 }),
            (Value::Ind { kind, sym, n, off }, Value::Dur(d)) => Ok(Value::Ind { kind, sym, n, off: off + (d / self.market.bar_secs).round() as i64 }),
            (Value::Map(m), k) => {
                let key = key_of(&k);
                match m.get(&key) {
                    Some(v) => Ok(v.clone()),
                    None => self.err(format!("the map has no key `{key}` (use .get(key, default) when it may be missing)")),
                }
            }
            (Value::Str(s), v) => {
                let chars: Vec<char> = s.chars().collect();
                let i = self.num(&v)?.floor();
                let i = if i < 0.0 { chars.len() as f64 + i } else { i };
                match chars.get(i as usize) {
                    Some(c) if i >= 0.0 => Ok(Value::Str(c.to_string())),
                    _ => self.err("string index out of range"),
                }
            }
            (b, i) => self.err(format!("cannot index {} with {}", b.kind(), i.kind())),
        }
    }

    fn nums(&self, args: &[Value]) -> R<Vec<f64>> {
        // One list argument, or the arguments themselves.
        let items: &[Value] = match args {
            [Value::List(items)] => items,
            other => other,
        };
        items.iter().map(|v| self.num(v)).collect()
    }

    fn arity(&self, name: &str, args: &[Value], n: std::ops::RangeInclusive<usize>) -> R<()> {
        if n.contains(&args.len()) {
            return Ok(());
        }
        let want = if n.start() == n.end() { format!("{}", n.start()) } else { format!("{} to {}", n.start(), n.end()) };
        self.err(format!("`{name}` takes {want} argument(s), got {}", args.len()))
    }

    /// The previous bar's value of a ticker or indicator (numbers stay).
    fn one_bar_back(v: &Value) -> Value {
        match v {
            Value::Tick { sym, off } => Value::Tick { sym: sym.clone(), off: off - 1 },
            Value::Ind { kind, sym, n, off } => Value::Ind { kind: *kind, sym: sym.clone(), n: *n, off: off - 1 },
            other => other.clone(),
        }
    }

    pub(super) fn builtin(&mut self, name: &str, args: Vec<Value>) -> R<Value> {
        let one = |s: &Self, args: &[Value]| -> R<f64> {
            s.arity(name, args, 1..=1)?;
            s.num(&args[0])
        };
        let n = |x: f64| Ok(Value::Num(x));
        match name {
            "abs" => n(one(self, &args)?.abs()),
            "sqrt" => {
                let x = one(self, &args)?;
                if x < 0.0 {
                    return self.err("sqrt of a negative number");
                }
                n(x.sqrt())
            }
            "ln" | "log" | "log10" => {
                let x = one(self, &args)?;
                if x <= 0.0 {
                    return self.err(format!("`{name}` needs a positive number"));
                }
                n(if name == "log10" { x.log10() } else { x.ln() })
            }
            "exp" => n(one(self, &args)?.exp()),
            "floor" => n(one(self, &args)?.floor()),
            "ceil" => n(one(self, &args)?.ceil()),
            "sign" => {
                let x = one(self, &args)?;
                n(if x > 0.0 { 1.0 } else if x < 0.0 { -1.0 } else { 0.0 })
            }
            "is_nan" => Ok(Value::Bool(one(self, &args)?.is_nan())),
            "round" => {
                self.arity(name, &args, 1..=2)?;
                let x = self.num(&args[0])?;
                let d = if args.len() == 2 { self.num(&args[1])?.clamp(0.0, 12.0) as i32 } else { 0 };
                let f = 10f64.powi(d);
                n((x * f).round() / f)
            }
            "div" => {
                // Rounds toward zero, so that `a == div(a, b) * b + a % b` also for negative numbers.
                self.arity(name, &args, 2..=2)?;
                let (a, b) = (self.num(&args[0])?, self.num(&args[1])?);
                if b == 0.0 {
                    return self.err("division by zero");
                }
                n(((a - a % b) / b).round() + 0.0)
            }
            "pow" => {
                self.arity(name, &args, 2..=2)?;
                n(self.num(&args[0])?.powf(self.num(&args[1])?))
            }
            "clamp" => {
                self.arity(name, &args, 3..=3)?;
                let (x, lo, hi) = (self.num(&args[0])?, self.num(&args[1])?, self.num(&args[2])?);
                if lo > hi {
                    return self.err("`clamp(x, lo, hi)` needs lo <= hi");
                }
                n(x.clamp(lo, hi))
            }
            "min" | "max" | "sum" | "mean" => {
                let xs = self.nums(&args)?;
                if xs.is_empty() {
                    return if name == "sum" { n(0.0) } else { self.err(format!("`{name}` of nothing")) };
                }
                n(match name {
                    "min" => xs.iter().copied().fold(f64::INFINITY, f64::min),
                    "max" => xs.iter().copied().fold(f64::NEG_INFINITY, f64::max),
                    "sum" => xs.iter().sum(),
                    _ => xs.iter().sum::<f64>() / xs.len() as f64,
                })
            }
            "len" => {
                self.arity(name, &args, 1..=1)?;
                match &args[0] {
                    Value::Str(s) => n(s.chars().count() as f64),
                    Value::List(v) => n(v.len() as f64),
                    Value::Map(m) => n(m.len() as f64),
                    other => self.err(format!("{} has no length", other.kind())),
                }
            }
            "str" => {
                self.arity(name, &args, 1..=1)?;
                Ok(Value::Str(match &args[0] {
                    v @ (Value::Tick { .. } | Value::Ind { .. }) => Value::Num(self.num(v)?).show(),
                    v => v.show(),
                }))
            }
            "num" => {
                self.arity(name, &args, 1..=1)?;
                match &args[0] {
                    Value::Str(s) => match s.trim().parse::<f64>() {
                        Ok(x) => n(x),
                        Err(_) => self.err(format!("`{s}` is not a number")),
                    },
                    v => n(self.num(v)?),
                }
            }
            "format" => {
                let Some(Value::Str(fmt)) = args.first() else {
                    return self.err("`format` takes a format string first, e.g. format(\"%.2f\", x)");
                };
                let mut vals = vec![];
                for a in &args[1..] {
                    vals.push(match a {
                        Value::Tick { .. } | Value::Ind { .. } => Value::Num(self.num(a)?),
                        other => other.clone(),
                    });
                }
                Ok(Value::Str(format_values(fmt, &vals)))
            }
            "Map" => {
                self.arity(name, &args, 0..=0)?;
                Ok(Value::Map(BTreeMap::new()))
            }
            "bar_index" => {
                self.arity(name, &args, 0..=0)?;
                n(self.st.bar as f64)
            }
            "crosses_above" | "crosses_below" => {
                self.arity(name, &args, 2..=2)?;
                let (a, b) = (&args[0], &args[1]);
                let (a_now, b_now) = (self.num(a)?, self.num(b)?);
                let (a_then, b_then) = (self.num(&Self::one_bar_back(a))?, self.num(&Self::one_bar_back(b))?);
                Ok(Value::Bool(if name == "crosses_above" { a_then <= b_then && a_now > b_now } else { a_then >= b_then && a_now < b_now }))
            }
            _ if super::stats::FUNCTIONS.contains(&name) => self.stats_builtin(name, &args),
            _ => self.err(format!("unknown function `{name}` (not a `fn` or event of this strategy, or a standard-library function)")),
        }
    }

    /// Methods of strings, lists, maps, indicators and AI connections.
    pub(super) fn method_more(&mut self, target: Value, method: &str, args: Vec<Value>) -> R<Value> {
        match &target {
            Value::Tick { .. } if super::indicators::IndKind::from_method(method).is_some() => self.indicator(target, method, args),
            Value::Tick { sym, off } if method == "closes" => {
                let (sym, off) = (sym.clone(), *off);
                self.closes(&sym, off, &args)
            }
            Value::Ai(conn) => {
                let conn = conn.clone();
                self.ai_method(&conn, method, args)
            }
            Value::Str(s) => self.str_method(s, method, &args),
            Value::List(items) => self.list_method(items, method, &args),
            Value::Map(m) => self.map_method(m, method, &args),
            t => self.err(format!("{} has no method `{method}`", t.kind())),
        }
    }

    fn str_method(&self, s: &str, m: &str, args: &[Value]) -> R<Value> {
        let arg_str = |i: usize| -> R<String> {
            match args.get(i) {
                Some(Value::Str(x)) => Ok(x.clone()),
                _ => self.err(format!("`string.{m}` takes a string argument")),
            }
        };
        Ok(match m {
            "len" => Value::Num(s.chars().count() as f64),
            "upper" => Value::Str(s.to_uppercase()),
            "lower" => Value::Str(s.to_lowercase()),
            "trim" => Value::Str(s.trim().to_owned()),
            "contains" => Value::Bool(s.contains(&arg_str(0)?)),
            "starts_with" => Value::Bool(s.starts_with(&arg_str(0)?)),
            "ends_with" => Value::Bool(s.ends_with(&arg_str(0)?)),
            "replace" => Value::Str(s.replace(&arg_str(0)?, &arg_str(1)?)),
            "split" => {
                let sep = arg_str(0)?;
                if sep.is_empty() {
                    return self.err("`split` needs a separator");
                }
                Value::List(s.split(sep.as_str()).map(|p| Value::Str(p.to_owned())).collect())
            }
            "num" => match s.trim().parse::<f64>() {
                Ok(x) => Value::Num(x),
                Err(_) => return self.err(format!("`{s}` is not a number")),
            },
            _ => return self.err(format!("a string has no method `{m}` (len, upper, lower, trim, contains, starts_with, ends_with, replace, split, num)")),
        })
    }

    fn list_method(&mut self, items: &[Value], m: &str, args: &[Value]) -> R<Value> {
        Ok(match (m, args) {
            ("len", []) => Value::Num(items.len() as f64),
            ("contains", [x]) => Value::Bool(items.contains(x)),
            ("index_of", [x]) => Value::Num(items.iter().position(|i| i == x).map_or(-1.0, |p| p as f64)),
            ("first", []) => items.first().cloned().ok_or(()).or_else(|_| self.err("the list is empty"))?,
            ("last", []) => items.last().cloned().ok_or(()).or_else(|_| self.err("the list is empty"))?,
            ("slice", [a, b]) => {
                let len = items.len() as f64;
                let norm = |x: f64| (if x < 0.0 { len + x } else { x }).clamp(0.0, len) as usize;
                let (a, b) = (norm(self.num(a)?.floor()), norm(self.num(b)?.floor()));
                Value::List(if a < b { items[a..b].to_vec() } else { vec![] })
            }
            ("sum" | "mean" | "min" | "max", []) => return self.builtin(m, vec![Value::List(items.to_vec())]),
            _ => return self.err(format!("a list has no method `{m}` with {} argument(s) (len, contains, index_of, first, last, slice, sum, mean, min, max, push, pop, insert, remove, clear, sort, reverse, extend)", args.len())),
        })
    }

    fn map_method(&self, map: &BTreeMap<String, Value>, m: &str, args: &[Value]) -> R<Value> {
        Ok(match (m, args) {
            ("len", []) => Value::Num(map.len() as f64),
            ("has", [k]) => Value::Bool(map.contains_key(&key_of(k))),
            ("get", [k, default]) => map.get(&key_of(k)).cloned().unwrap_or_else(|| default.clone()),
            ("get", [k]) => return self.index_more(Value::Map(map.clone()), k.clone()),
            ("keys", []) => Value::List(map.keys().map(|k| Value::Str(k.clone())).collect()),
            ("values", []) => Value::List(map.values().cloned().collect()),
            _ => return self.err(format!("a map has no method `{m}` with {} argument(s) (len, has, get, keys, values, set, remove, clear)", args.len())),
        })
    }

    /// A method that changes a list or map: the result, and the changed value.
    pub(super) fn mutate(&mut self, target: Value, m: &str, args: Vec<Value>) -> R<(Value, Value)> {
        match target {
            Value::List(mut items) => {
                let result = match (m, &args[..]) {
                    ("push", [x]) => {
                        if items.len() >= 1_000_000 {
                            return self.err("the list is too long (1,000,000 items)");
                        }
                        items.push(x.clone());
                        Value::Num(items.len() as f64)
                    }
                    ("pop", []) => match items.pop() {
                        Some(v) => v,
                        None => return self.err("pop from an empty list"),
                    },
                    ("insert", [i, x]) => {
                        let i = self.num(i)?.floor();
                        if i < 0.0 || i as usize > items.len() {
                            return self.err("insert position out of range");
                        }
                        items.insert(i as usize, x.clone());
                        Value::Unit
                    }
                    ("remove", [i]) => {
                        let i = self.num(i)?.floor();
                        let k = if i < 0.0 { items.len() as f64 + i } else { i };
                        if k < 0.0 || k as usize >= items.len() {
                            return self.err("list index out of range");
                        }
                        items.remove(k as usize)
                    }
                    ("clear", []) => {
                        items.clear();
                        Value::Unit
                    }
                    ("reverse", []) => {
                        items.reverse();
                        Value::Unit
                    }
                    ("extend", [Value::List(more)]) => {
                        items.extend(more.iter().cloned());
                        Value::Num(items.len() as f64)
                    }
                    ("sort", []) => {
                        if items.iter().all(|v| matches!(v, Value::Str(_))) {
                            items.sort_by(|a, b| a.show().cmp(&b.show()));
                        } else {
                            let mut keyed = vec![];
                            for v in items.drain(..) {
                                keyed.push((self.num(&v)?, v));
                            }
                            keyed.sort_by(|a, b| a.0.total_cmp(&b.0));
                            items = keyed.into_iter().map(|(_, v)| v).collect();
                        }
                        Value::Unit
                    }
                    _ => return self.err(format!("a list has no method `{m}` with {} argument(s)", args.len())),
                };
                Ok((result, Value::List(items)))
            }
            Value::Map(mut map) => {
                let result = match (m, &args[..]) {
                    ("set", [k, v]) => {
                        map.insert(key_of(k), v.clone());
                        Value::Unit
                    }
                    ("remove", [k]) => Value::Bool(map.remove(&key_of(k)).is_some()),
                    ("clear", []) => {
                        map.clear();
                        Value::Unit
                    }
                    _ => return self.err(format!("a map has no method `{m}` with {} argument(s)", args.len())),
                };
                Ok((result, Value::Map(map)))
            }
            other => Err(Fail::Err(super::SimError { line: Some(self.st.line), bar: Some(self.st.bar), message: format!("{} cannot be changed", other.kind()) })),
        }
    }
}
