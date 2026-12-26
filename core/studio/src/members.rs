//! The fields and methods of the built-in values (tickers, indicators, the
//! account, positions and orders), in one list. The simulator refuses a name
//! that is not listed here, and the checker reports it before anything runs,
//! so the two cannot disagree.

use crate::ast::{walk_expr, walk_stmt_exprs, walk_stmts, Expr, Stmt, StmtKind};
use crate::model::{EventDef, Machine, Strategy};
use std::collections::HashMap;

/// A built-in value whose members are known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Ticker,
    Indicator,
    Account,
    Position,
    Order,
}

impl Kind {
    /// The names as they are written after `value.`, without parentheses.
    pub const fn fields(self) -> &'static [&'static str] {
        match self {
            Kind::Ticker => &["close", "open", "high", "low", "volume"],
            Kind::Indicator => &["value"],
            Kind::Position => &["shares"],
            Kind::Account | Kind::Order => &[],
        }
    }

    /// The names that are called, `value.name(...)`.
    pub const fn methods(self) -> &'static [&'static str] {
        match self {
            // `history` runs only in the compiled engine; Studio says so when it is used.
            Kind::Ticker => &["sma", "ema", "rsi", "stddev", "highest", "lowest", "atr", "change", "pct_change", "closes", "history"],
            Kind::Indicator => &[],
            Kind::Account => &[
                "buy", "sell", "short", "cover", "buy_limit", "sell_limit", "buy_stop", "sell_stop", "call_option", "put_option", "buy_spread",
                "sell_spread", "cancel", "cancel_all", "open_orders", "position", "cash", "equity", "buying_power", "bid", "ask", "last",
            ],
            Kind::Position => &["value"],
            Kind::Order => &["status", "filled", "price", "remaining", "is_open", "is_filled", "cancel"],
        }
    }

    pub const fn named(self) -> &'static str {
        match self {
            Kind::Ticker => "a ticker",
            Kind::Indicator => "an indicator",
            Kind::Account => "an account",
            Kind::Position => "a position",
            Kind::Order => "an order",
        }
    }

    /// The type name SML uses for it, if it has one.
    fn from_type(ty: &str) -> Option<Kind> {
        Some(match ty.trim().trim_start_matches("signal ").trim() {
            "Ticker" => Kind::Ticker,
            "Account" => Kind::Account,
            "Position" => Kind::Position,
            "Order" => Kind::Order,
            _ => return None,
        })
    }

    /// What is wrong with `value.name` (`called`: with parentheses), or `None` if it exists.
    pub fn problem(self, name: &str, called: bool) -> Option<String> {
        let (own, other) = if called { (self.methods(), self.fields()) } else { (self.fields(), self.methods()) };
        if own.contains(&name) {
            return None;
        }
        let what = if called { "method" } else { "field" };
        let missing = format!("{} has no {what} `{name}`", self.named());
        if other.contains(&name) {
            return Some(if called { format!("{missing}: it is a field, so write `.{name}` without parentheses") } else { format!("{missing}: it is a method, so write `.{name}(...)`") });
        }
        // The same sort of name first, so that a misspelt field suggests a field.
        if let Some(near) = nearest(name, own).or_else(|| nearest(name, other)) {
            let call = if self.methods().contains(&near) { "()" } else { "" };
            return Some(format!("{missing}: did you mean `{near}{call}`?"));
        }
        let mut has = vec![];
        if !self.fields().is_empty() {
            has.push(self.fields().join(", "));
        }
        if !self.methods().is_empty() {
            has.push(self.methods().iter().map(|m| format!("{m}()")).collect::<Vec<_>>().join(", "));
        }
        Some(format!("{missing} (it has {})", has.join(", ")))
    }
}

/// The listed name a misspelt one most likely stands for: one slip in a short
/// name, two in a longer one. Swapped neighbours count as one slip.
fn nearest(name: &str, names: &[&'static str]) -> Option<&'static str> {
    let allowed = if name.chars().count() <= 4 { 1 } else { 2 };
    names.iter().map(|n| (slips(name, n), *n)).filter(|(d, n)| *d <= allowed && *d < n.len()).min_by_key(|(d, _)| *d).map(|(_, n)| n)
}

/// Edit distance, ignoring case, with a swap of two neighbours as one edit.
fn slips(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.to_lowercase().chars().collect(), b.to_lowercase().chars().collect());
    let mut rows: Vec<Vec<usize>> = vec![(0..=b.len()).collect()];
    for i in 1..=a.len() {
        let mut row = vec![i];
        for j in 1..=b.len() {
            let mut d = (rows[i - 1][j] + 1).min(row[j - 1] + 1).min(rows[i - 1][j - 1] + usize::from(a[i - 1] != b[j - 1]));
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d = d.min(rows[i - 2][j - 2] + 1);
            }
            row.push(d);
        }
        rows.push(row);
    }
    rows[a.len()][b.len()]
}

/// What the checker knows about a value without running the strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Known {
    /// Nothing says yet (a variable before its first assignment was looked at).
    Unset,
    /// The price table, `Tickers`.
    Tickers,
    One(Kind),
    /// A list of them, such as `account.open_orders()`.
    ListOf(Kind),
    /// Anything else, or different things at different times: never reported.
    Other,
}

impl Known {
    fn join(self, other: Known) -> Known {
        match (self, other) {
            (Known::Unset, x) | (x, Known::Unset) => x,
            (a, b) if a == b => a,
            _ => Known::Other,
        }
    }
}

/// What each name of a machine holds, wherever it is used in it. A name that
/// holds different things in different places counts as unknown.
struct Names(HashMap<String, Known>);

impl Names {
    fn of(s: &Strategy, m: &Machine, bodies: &[&[Stmt]]) -> Names {
        let typed = |ty: &str| Kind::from_type(ty).map_or(Known::Other, Known::One);
        let mut names = Names(HashMap::new());
        for p in &m.params {
            names.add(&p.name, typed(&p.ty));
        }
        for (name, ty) in m.processes.iter().flat_map(|p| &p.args) {
            names.add(name, typed(ty));
        }
        let shared: Vec<&EventDef> = s.events.iter().chain(&m.events).chain(&s.functions).chain(&m.functions).collect();
        for (name, ty) in shared.iter().flat_map(|e| e.params.iter().zip(&e.types)) {
            names.add(name, typed(ty));
        }
        // A variable can be set from another one, so look until nothing changes. Each
        // name only ever moves from unset to known to other, so this ends.
        loop {
            let mut found: Vec<(String, Known)> = vec![];
            for body in bodies {
                walk_stmts(body, &mut |st| match &st.kind {
                    StmtKind::Decl { name, ty, init, .. } => {
                        let k = match (ty, init) {
                            (Some(t), _) => typed(t),
                            (None, Some(e)) => names.value(e),
                            (None, None) => Known::Unset,
                        };
                        found.push((name.clone(), k));
                    }
                    StmtKind::For(name, over, _) => found.push((
                        name.clone(),
                        match names.value(over) {
                            Known::ListOf(k) => Known::One(k),
                            Known::Unset => Known::Unset,
                            _ => Known::Other,
                        },
                    )),
                    _ => {}
                });
                walk_stmt_exprs(body, &mut |e, _| {
                    walk_expr(e, &mut |x| {
                        if let Expr::Assign(op, to, v) = x {
                            if let Expr::Ident(name) = &**to {
                                found.push((name.clone(), if op.is_none() { names.value(v) } else { Known::Other }));
                            }
                        }
                    })
                });
            }
            let mut changed = false;
            for (name, k) in found {
                changed |= names.add(&name, k);
            }
            if !changed {
                return names;
            }
        }
    }

    fn add(&mut self, name: &str, k: Known) -> bool {
        let old = self.0.get(name).copied();
        let new = old.unwrap_or(Known::Unset).join(k);
        self.0.insert(name.to_owned(), new);
        old != Some(new)
    }

    fn value(&self, e: &Expr) -> Known {
        use Known::*;
        match e {
            Expr::Ident(n) => match self.0.get(n) {
                Some(k) => *k,
                None if n == "Tickers" => Tickers,
                None => Other,
            },
            Expr::Assign(None, _, v) => self.value(v),
            Expr::Cond(_, a, b) => self.value(a).join(self.value(b)),
            Expr::Index(base, _) => match self.value(base) {
                Tickers => One(Kind::Ticker),
                k @ One(Kind::Ticker | Kind::Indicator) => k,
                ListOf(k) => One(k),
                Unset => Unset,
                _ => Other,
            },
            Expr::Call(f, _) => match &**f {
                Expr::Member(of, name) => match self.value(of) {
                    One(kind) => returned(kind, name),
                    Unset => Unset,
                    _ => Other,
                },
                _ => Other,
            },
            _ => Other,
        }
    }
}

/// What a method of a known value gives back, when that is itself a known value.
fn returned(kind: Kind, method: &str) -> Known {
    match (kind, method) {
        (Kind::Ticker, "closes" | "history") => Known::Other,
        (Kind::Ticker, m) if Kind::Ticker.methods().contains(&m) => Known::One(Kind::Indicator),
        (Kind::Account, "buy" | "sell" | "short" | "cover" | "position") => Known::One(Kind::Position),
        (Kind::Account, "buy_limit" | "sell_limit" | "buy_stop" | "sell_stop" | "buy_spread" | "sell_spread") => Known::One(Kind::Order),
        (Kind::Account, "open_orders") => Known::ListOf(Kind::Order),
        _ => Known::Other,
    }
}

/// Finds the members of built-in values that do not exist.
pub struct MemberCheck {
    names: Names,
}

impl MemberCheck {
    pub fn new(s: &Strategy, m: &Machine, bodies: &[&[Stmt]]) -> Self {
        Self { names: Names::of(s, m, bodies) }
    }

    /// Calls `report` with a message for every unknown field or method in `e`.
    pub fn check(&self, e: &Expr, report: &mut dyn FnMut(String)) {
        self.visit(e, false, report)
    }

    fn visit(&self, e: &Expr, called: bool, report: &mut dyn FnMut(String)) {
        match e {
            Expr::Member(of, name) => {
                if let Known::One(kind) = self.names.value(of) {
                    if let Some(problem) = kind.problem(name, called) {
                        report(problem);
                    }
                }
                self.visit(of, false, report);
            }
            Expr::Call(f, args) => {
                self.visit(f, true, report);
                args.iter().for_each(|a| self.visit(a, false, report));
            }
            Expr::Index(a, args) => {
                self.visit(a, false, report);
                args.iter().for_each(|x| self.visit(x, false, report));
            }
            Expr::Not(a) | Expr::Neg(a) | Expr::Unit(a, _) => self.visit(a, false, report),
            Expr::Bin(_, a, b) | Expr::Assign(_, a, b) | Expr::Range(a, b, _) => {
                self.visit(a, false, report);
                self.visit(b, false, report);
            }
            Expr::Cond(a, b, c) => [a, b, c].iter().for_each(|x| self.visit(x, false, report)),
            Expr::List(items) => items.iter().for_each(|x| self.visit(x, false, report)),
            Expr::Num(_) | Expr::Str(_) | Expr::Ident(_) | Expr::Dur(_) | Expr::Unsupported(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyze::analyze;
    use crate::model::{parse, Severity};

    /// The errors of a strategy with this action block, as (line within the block, message).
    fn errors(block: &str) -> Vec<(usize, String)> {
        let src = format!(
            "machine M {{ param account: Account; param stocks: vec<Symbol> as \"Stocks\"; init {{ launch (p(sym), A) for sym in stocks; }} process p(sym: Symbol) {{ let held: Position; state A: goto A {{\n{block}\n}} }} }}"
        );
        let s = parse(&src).unwrap_or_else(|d| panic!("line {}: {}", d.line, d.message));
        analyze(&s).into_iter().filter(|d| d.severity == Severity::Error).map(|d| (d.line - 1, d.message)).collect()
    }

    #[test]
    fn unknown_ticker_members_are_reported_with_their_lines() {
        let e = errors("let x = Tickers[sym].macd(12);\nlet y = Tickers[sym].time;\nlet z = Tickers[sym].clsoe;\nlet ok = Tickers[sym][-1].close + Tickers[sym].sma(3)[-1].value;");
        assert_eq!(e.iter().map(|x| x.0).collect::<Vec<_>>(), [1, 2, 3], "{e:?}");
        assert!(e[0].1.starts_with("a ticker has no method `macd`") && e[0].1.contains("sma()"), "{e:?}");
        assert!(e[1].1.contains("no field `time`"), "{e:?}");
        assert!(e[2].1.contains("did you mean `close`?"), "{e:?}");
    }

    #[test]
    fn a_rarely_used_branch_and_a_guard_are_checked_too() {
        assert_eq!(errors("if held > 0 {\nif Tickers[sym].close < 1 {\naccount.sel(sym, held);\n}\n}"), [(3, "an account has no method `sel`: did you mean `sell()`?".to_owned())]);
        let src = "machine M { param sym: Symbol; init { launch (p, A); } process p { state A:\n goto A on Tickers[sym].lwo > 1 ; } }";
        let d = analyze(&parse(src).unwrap());
        assert!(d.iter().any(|d| d.line == 2 && d.message.contains("did you mean `low`?")), "{d:?}");
    }

    #[test]
    fn variables_and_results_keep_their_kind() {
        let e = errors(
            "let t = Tickers[sym];\nlet a = t.cloze;\nheld = account.buy(sym, 1);\nlet b = held.share;\nlet o = account.buy_limit(sym, 1, 2);\nlet c = o.is_fild();\nfor w in account.open_orders() { w.cancell(); }\nlet d = t.sma(3).vlaue;",
        );
        assert_eq!(e.iter().map(|x| x.0).collect::<Vec<_>>(), [2, 4, 6, 7, 8], "{e:?}");
    }

    #[test]
    fn fields_and_methods_are_told_apart() {
        let e = errors("let a = Tickers[sym].close();\nlet b = Tickers[sym].sma;");
        assert!(e[0].1.contains("without parentheses"), "{e:?}");
        assert!(e[1].1.contains("write `.sma(...)`"), "{e:?}");
    }

    #[test]
    fn values_of_unknown_type_are_left_alone() {
        // A map's keys, a function's result, and a name that holds different things.
        assert_eq!(errors("let m = Map();\nm.anything = 1;\nlet a = m.anything;\nlet b = financials(sym);\nlet c = b.whatever;\nlet v = Tickers[sym];\nv = m;\nlet d = v.anything;"), []);
        // A parameter called like a built-in value.
        let src = "fn f(held: float, x: vec<float>) -> float { return x.len(); }\nmachine M { param sym: Symbol; init { launch (p, A); } process p { state A: goto A { let held = Map(); held.anything = 2; } } }";
        assert!(!analyze(&parse(src).unwrap()).iter().any(|d| d.message.contains("has no")));
    }

    #[test]
    fn typed_event_arguments_are_checked() {
        let src = "event up(t: Ticker, days: int) { return t.close > t.hgih; }\nmachine M { param sym: Symbol; init { launch (p, A); } process p { state A: goto A on up(Tickers[sym], 1); } }";
        let d = analyze(&parse(src).unwrap());
        assert!(d.iter().any(|d| d.line == 1 && d.message.contains("did you mean `high`?")), "{d:?}");
    }

    #[test]
    fn slips_count_swaps_as_one() {
        assert_eq!((slips("clsoe", "close"), slips("Close", "close"), slips("kitten", "sitting")), (1, 0, 3));
        assert_eq!(nearest("time", Kind::Ticker.fields()), None);
    }
}
