//! Finds divisions of two whole numbers whose result is stored, such as
//! `let bar_day = bar / bars_per_day;`. In SML `/` keeps the fraction, so code
//! written with whole-number division in mind is quietly wrong. `div(a, b)` is
//! the whole-number division.

use crate::ast::{show, walk_stmts, BinOp, Expr, Stmt, StmtKind};
use crate::model::{Diagnostic, Machine, Severity, Strategy};
use std::collections::{HashMap, HashSet};

/// Functions that give a whole number whatever they are given.
const ROUNDING: [&str; 5] = ["floor", "ceil", "round", "div", "sign"];
/// Functions and methods that count something.
const COUNTS: [&str; 3] = ["bar_index", "len", "index_of"];

/// What is known about a name: everything it is ever given, by declaration, assignment or loop.
#[derive(Default)]
struct Names<'a> {
    values: HashMap<&'a str, Vec<Given<'a>>>,
    /// The names declared here (not only assigned).
    declared: HashSet<&'a str>,
}

enum Given<'a> {
    Whole,
    Fraction,
    Value(&'a Expr),
    /// `name /= value`
    DividedBy(&'a Expr),
}

pub fn divisions(s: &Strategy, out: &mut Vec<Diagnostic>) {
    for m in &s.machines {
        in_machine(s, m, out);
    }
}

fn in_machine(s: &Strategy, m: &Machine, out: &mut Vec<Diagnostic>) {
    let mut names = Names::default();
    for p in &m.params {
        names.give(&p.name, if p.ty.trim() == "int" { Given::Whole } else { Given::Fraction });
    }
    let mut bodies: Vec<&[Stmt]> = vec![&m.vars];
    for p in &m.processes {
        for (a, ty) in &p.args {
            names.give(a, if ty.trim() == "int" { Given::Whole } else { Given::Fraction });
        }
        bodies.push(&p.prologue);
        bodies.extend(p.states.iter().map(|st| st.actions.as_slice()));
    }
    for body in &bodies {
        names.collect(body);
    }
    let mut functions = vec![];
    for f in s.events.iter().chain(&m.events).chain(&s.functions).chain(&m.functions) {
        let mut own = Names::default();
        for p in &f.params {
            own.give(p, Given::Fraction);
            own.declared.insert(p);
        }
        own.collect(&f.body);
        // What a function gives a name that it does not declare goes to the machine's variable.
        let declared = std::mem::take(&mut own.declared);
        for (name, given) in std::mem::take(&mut own.values) {
            let to = if declared.contains(name) { &mut own } else { &mut names };
            to.values.entry(name).or_default().extend(given);
        }
        functions.push((&f.body, own));
    }
    for body in bodies {
        check(body, &[&names], out);
    }
    for (body, own) in &functions {
        check(body, &[own, &names], out);
    }
}

impl<'a> Names<'a> {
    fn give(&mut self, name: &'a str, g: Given<'a>) {
        self.values.entry(name).or_default().push(g);
    }

    fn collect(&mut self, body: &'a [Stmt]) {
        for st in body {
            match &st.kind {
                StmtKind::Decl { name, ty, init, .. } => {
                    self.declared.insert(name);
                    match (ty.as_deref().map(str::trim), init) {
                        (None | Some("int"), Some(e)) => self.give(name, Given::Value(e)),
                        (Some("int"), None) => self.give(name, Given::Whole),
                        _ => self.give(name, Given::Fraction),
                    }
                }
                StmtKind::Expr(Expr::Assign(op, target, value)) => {
                    if let Expr::Ident(name) = &**target {
                        self.give(name, if matches!(op, Some(BinOp::Div)) { Given::DividedBy(value) } else { Given::Value(value) });
                    }
                }
                StmtKind::If(_, a, b) => {
                    self.collect(a);
                    self.collect(b);
                }
                StmtKind::While(_, b) | StmtKind::Loop(b) => self.collect(b),
                StmtKind::For(name, over, b) => {
                    self.declared.insert(name);
                    match over {
                        Expr::Range(lo, _, _) => self.give(name, Given::Value(lo)),
                        _ => self.give(name, Given::Fraction),
                    }
                    self.collect(b);
                }
                _ => {}
            }
        }
    }
}

struct Look<'a> {
    names: &'a [&'a Names<'a>],
    /// Names being looked up, so that `n = n + 1` does not ask about `n` for ever.
    open: Vec<String>,
    /// The first division of two whole numbers met on the way.
    division: Option<(String, String)>,
    /// The name being given a value: `n = n / 2` is judged as if `n` was whole before it.
    target: Option<&'a str>,
}

impl Look<'_> {
    /// Whether an expression holds a whole number, as far as the text shows. A division of two
    /// whole numbers is noted; `strict` then says it is not whole.
    fn whole(&mut self, e: &Expr, strict: bool) -> bool {
        match e {
            Expr::Num(n) => n.whole,
            Expr::Ident(n) => self.name(n),
            Expr::Neg(x) => self.whole(x, strict),
            Expr::Bin(BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Rem, a, b) => {
                // Both sides are visited, so that a division in either is noted.
                let (a, b) = (self.whole(a, strict), self.whole(b, strict));
                a && b
            }
            Expr::Bin(BinOp::Div, a, b) => {
                let both = self.whole(a, strict) && self.whole(b, strict);
                if let (Expr::Num(x), Expr::Num(y)) = (&**a, &**b) {
                    if both && x.value % y.value == 0.0 {
                        return true;
                    }
                }
                if both && self.division.is_none() {
                    self.division = Some((show(a), show(b)));
                }
                both && !strict
            }
            Expr::Cond(_, a, b) => {
                let (a, b) = (self.whole(a, strict), self.whole(b, strict));
                a && b
            }
            Expr::Call(f, args) => match &**f {
                Expr::Ident(n) if n == "round" => args.len() == 1,
                Expr::Ident(n) => ROUNDING.contains(&n.as_str()) || COUNTS.contains(&n.as_str()),
                Expr::Member(_, n) => COUNTS.contains(&n.as_str()),
                _ => false,
            },
            _ => false,
        }
    }

    fn name(&mut self, name: &str) -> bool {
        if self.open.iter().any(|n| n == name) {
            return true; // whole, if everything else it is given is
        }
        let Some(given) = self.names.iter().find_map(|n| n.values.get(name)) else { return false };
        self.open.push(name.to_owned());
        let strict = self.target != Some(name);
        let kept = self.division.take();
        let whole = given.iter().all(|g| match g {
            Given::Whole => true,
            Given::Fraction => false,
            Given::Value(e) => self.whole(e, strict),
            Given::DividedBy(e) => !strict && self.whole(e, strict),
        });
        self.division = kept;
        self.open.pop();
        whole
    }
}

/// Reports the stored divisions of one body.
fn check(body: &[Stmt], names: &[&Names], out: &mut Vec<Diagnostic>) {
    let quotient = |e: &Expr, target: Option<&str>| {
        let mut look = Look { names, open: vec![], division: None, target };
        if look.whole(e, false) { look.division } else { None }
    };
    walk_stmts(body, &mut |st| {
        let (target, found, declared) = match &st.kind {
            StmtKind::Decl { name, ty, init: Some(e), .. } if ty.as_deref().map_or(true, |t| t.trim() == "int") => (name.clone(), quotient(e, None), true),
            StmtKind::Expr(Expr::Assign(op, target, value)) => {
                // A name that something else makes a fraction is meant to hold one.
                let name = match &**target {
                    Expr::Ident(n) => Some(n.as_str()),
                    _ => None,
                };
                let fraction = name.is_some_and(|n| declared_fraction(names, n));
                let found = match op {
                    _ if fraction => None,
                    Some(BinOp::Div) => quotient(&Expr::Bin(BinOp::Div, target.clone(), value.clone()), name),
                    _ => quotient(value, name),
                };
                (show(target), found, false)
            }
            _ => return,
        };
        let Some((a, b)) = found else { return };
        let keep = if declared { format!("declare it `{target}: float`") } else { "store it in a variable declared `: float`".to_owned() };
        let found = Diagnostic::new(
            st.line,
            1,
            Severity::Warning,
            format!("`{target}` can get a fraction: `/` does not round, even between whole numbers (7 / 2 is 3.5). For whole-number division use `div({a}, {b})`; if you want the fraction, {keep}"),
        );
        // A function that machines share is looked at once per machine.
        if !out.contains(&found) {
            out.push(found);
        }
    });
}

fn declared_fraction(names: &[&Names], name: &str) -> bool {
    names.iter().find_map(|n| n.values.get(name)).is_some_and(|given| given.iter().any(|g| matches!(g, Given::Fraction)))
}
