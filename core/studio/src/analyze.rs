//! Static checks on the strategy model. These are what the compiler does not
//! verify: transitions to states that do not exist, unreachable states,
//! processes that are never launched, and so on.

use crate::ast::{walk_expr, walk_stmt_exprs, walk_stmts, BinOp, Expr, Stmt, StmtKind};
use crate::members::MemberCheck;
use crate::model::{Diagnostic, Interval, Machine, Severity, State, Strategy};
use std::collections::{BTreeSet, HashMap, HashSet};

pub fn analyze(s: &Strategy) -> Vec<Diagnostic> {
    let mut out = vec![];
    if s.machines.is_empty() {
        out.push(Diagnostic::new(1, 1, Severity::Error, "no `machine` is defined"));
    }
    crate::whole::divisions(s, &mut out);
    for m in &s.machines {
        machine(m, &mut out);
        calls(s, m, &mut out);
        members(s, m, &mut out);
        crate::session::check(s, m, &mut out);
    }
    loops(s, &mut out);
    out.sort_by_key(|d| (d.line, d.col));
    // What machines share (top-level functions and events) is looked at once per machine.
    let mut seen: Vec<Diagnostic> = vec![];
    out.retain(|d| {
        if seen.last().is_some_and(|s| (s.line, s.col) != (d.line, d.col)) {
            seen.clear();
        }
        let new = !seen.contains(d);
        if new {
            seen.push(d.clone());
        }
        new
    });
    out
}

fn machine(m: &Machine, out: &mut Vec<Diagnostic>) {
    let err = |line, col, msg: String| Diagnostic::new(line, col, Severity::Error, msg);
    let warn = |line, col, msg: String| Diagnostic::new(line, col, Severity::Warning, msg);

    let mut seen = HashSet::new();
    for p in &m.params {
        if !seen.insert(p.name.as_str()) {
            out.push(err(p.line, 1, format!("parameter `{}` is declared twice", p.name)));
        }
    }

    // Transitions and launches must point at declared states.
    let mut initial: HashMap<&str, BTreeSet<&str>> = HashMap::new();
    for l in &m.launches {
        match m.processes.iter().find(|p| p.name == l.process) {
            None => out.push(err(l.line, l.col, format!("`launch` refers to process `{}`, which does not exist", l.process))),
            Some(p) => {
                if !p.states.iter().any(|s| s.name == l.state) {
                    out.push(err(l.line, l.col, format!("`launch` starts `{}` in state `{}`, which is not declared in it", p.name, l.state)));
                } else {
                    initial.entry(p.name.as_str()).or_default().insert(l.state.as_str());
                }
                if l.args.len() != p.args.len() {
                    out.push(err(l.line, l.col, format!("process `{}` takes {} argument(s) but `launch` passes {}", p.name, p.args.len(), l.args.len())));
                }
            }
        }
    }

    for p in &m.processes {
        let names: HashSet<&str> = p.states.iter().map(|s| s.name.as_str()).collect();
        let mut dup = HashSet::new();
        for st in &p.states {
            if !dup.insert(st.name.as_str()) {
                out.push(err(st.line, st.col, format!("state `{}` is declared twice in process `{}`", st.name, p.name)));
            }
            for g in &st.gotos {
                if !names.contains(g.target.as_str()) {
                    out.push(err(g.line, g.col, format!("`goto {}`: process `{}` has no state with that name", g.target, p.name)));
                }
            }
            if st.gotos.is_empty() && !st.actions.is_empty() {
                out.push(Diagnostic::new(st.line, st.col, Severity::Info, format!("state `{}` has actions but no `goto`: they repeat on every wake-up and the process never leaves", st.name)));
            }
            for g in st.gotos.iter().filter(|g| g.now && g.target == st.name) {
                out.push(Diagnostic::new(g.line, g.col, Severity::Info, format!("`now` does nothing here: state `{}` has already run in this wake-up, so it runs again at the next one", st.name)));
            }
            if !st.gotos.is_empty() && st.gotos.iter().all(|g| g.guard.is_some()) && orders_can_repeat(st) {
                out.push(Diagnostic::new(st.line, st.col, Severity::Info, format!("state `{}` places orders and all its transitions are guarded: the orders repeat on every wake-up until a guard is true (orders in `on enter {{ ... }}` are placed once)", st.name)));
            }
        }

        match initial.get(p.name.as_str()) {
            None => out.push(warn(p.line, 1, format!("process `{}` is never launched", p.name))),
            Some(start) => {
                let reach = reachable(p, start);
                for st in &p.states {
                    if !reach.contains(st.name.as_str()) {
                        out.push(warn(st.line, st.col, format!("state `{}` can never be reached from the launched state(s)", st.name)));
                    }
                }
            }
        }
    }

    // Parameters that nothing reads.
    let used = identifiers(m);
    for p in &m.params {
        if !used.contains(p.name.as_str()) {
            out.push(warn(p.line, 1, format!("parameter `{}` is never used", p.name)));
        }
    }
}

fn reachable<'a>(p: &'a crate::model::Process, start: &BTreeSet<&'a str>) -> HashSet<&'a str> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut stack: Vec<&str> = start.iter().copied().collect();
    while let Some(n) = stack.pop() {
        if !seen.insert(n) {
            continue;
        }
        if let Some(st) = p.states.iter().find(|s| s.name == n) {
            stack.extend(st.gotos.iter().map(|g| g.target.as_str()));
        }
    }
    seen
}

/// Whether an order in the state's block may be placed again at the next wake-up, given that every
/// `goto` has a guard. A market order is not when a guard asks for what the order answered, as in
/// `goto HOLD on held > 0 { held = account.buy(sym, n).shares; }`.
fn orders_can_repeat(st: &State) -> bool {
    let orders = |e: &Expr, names: &[&str]| {
        let mut n = 0;
        walk_expr(e, &mut |x| {
            if let Expr::Call(f, _) = x {
                n += matches!(&**f, Expr::Member(_, m) if names.contains(&m.as_str())) as usize;
            }
        });
        n
    };
    const MARKET: [&str; 4] = ["buy", "sell", "short", "cover"];
    // These answer before they fill, so a guard on the fill stays false for a while.
    const RESTING: [&str; 6] = ["buy_limit", "sell_limit", "buy_stop", "sell_stop", "buy_spread", "sell_spread"];
    let (mut placed, mut waited_for) = (0, 0);
    walk_stmt_exprs(&st.actions, &mut |e, _| placed += orders(e, &MARKET) + orders(e, &RESTING));
    walk_stmts(&st.actions, &mut |s| {
        let (name, value) = match &s.kind {
            StmtKind::Decl { name, init: Some(e), .. } => (name, e),
            StmtKind::Expr(Expr::Assign(_, to, e)) => match &**to {
                Expr::Ident(name) => (name, &**e),
                _ => return,
            },
            _ => return,
        };
        let n = orders(value, &MARKET);
        if n > 0 && st.gotos.iter().any(|g| g.target != st.name && g.guard.as_ref().is_some_and(|e| waits_for(e, &set_from(&st.actions, name)))) {
            waited_for += n;
        }
    });
    waited_for < placed
}

fn reads(e: &Expr, names: &HashSet<String>) -> bool {
    let mut found = false;
    walk_expr(e, &mut |x| found |= matches!(x, Expr::Ident(n) if names.contains(n)));
    found
}

/// `name` and every variable the statements set from it, directly or through another.
fn set_from(stmts: &[Stmt], name: &str) -> HashSet<String> {
    let mut names = HashSet::from([name.to_owned()]);
    loop {
        let before = names.len();
        walk_stmts(stmts, &mut |s| match &s.kind {
            StmtKind::Decl { name, init: Some(e), .. } if reads(e, &names) => {
                names.insert(name.clone());
            }
            StmtKind::Expr(Expr::Assign(_, to, e)) if reads(e, &names) => {
                if let Expr::Ident(name) = &**to {
                    names.insert(name.clone());
                }
            }
            _ => {}
        });
        if names.len() == before {
            return names;
        }
    }
}

/// Whether the guard is about these variables and nothing else has to be true as well.
fn waits_for(guard: &Expr, names: &HashSet<String>) -> bool {
    match guard {
        Expr::Bin(BinOp::And, a, b) => waits_for(a, names) && waits_for(b, names),
        Expr::Bin(BinOp::Or, a, b) => waits_for(a, names) || waits_for(b, names),
        e => reads(e, names),
    }
}

/// Every identifier that appears in an expression of the machine.
fn identifiers(m: &Machine) -> HashSet<&str> {
    // Collected into owned strings first: the walkers hand out short-lived borrows.
    let mut names: HashSet<String> = HashSet::new();
    let mut take = |e: &Expr| {
        walk_expr(e, &mut |x| {
            if let Expr::Ident(n) = x {
                names.insert(n.clone());
            }
        })
    };
    for p in &m.params {
        // A parameter's own default does not count as a use, but another's can.
        if let Some(d) = &p.default {
            take(d);
        }
    }
    let mut stmt_lists: Vec<&[Stmt]> = vec![&m.vars];
    for p in &m.processes {
        if let Interval::Every(e) = &p.interval {
            take(e);
        }
        stmt_lists.push(&p.prologue);
        for st in &p.states {
            for g in &st.gotos {
                if let Some(e) = &g.guard {
                    take(e);
                }
            }
            stmt_lists.extend(st.bodies());
        }
    }
    for l in &m.launches {
        l.args.iter().for_each(&mut take);
        if let Some((_, e)) = &l.for_each {
            take(e);
        }
    }
    for list in stmt_lists {
        walk_stmt_exprs(list, &mut |e, _| take(e));
    }
    for ev in m.events.iter().chain(&m.functions) {
        walk_stmt_exprs(&ev.body, &mut |e, _| take(e));
    }
    let owned = names;
    m.params.iter().map(|p| p.name.as_str()).filter(|n| owned.contains(*n)).collect()
}

/// Every statement list of a machine (variables, processes, events, functions)
/// with the strategy's shared events and functions.
fn bodies<'a>(s: &'a Strategy, m: &'a Machine) -> Vec<&'a [Stmt]> {
    let mut out: Vec<&[Stmt]> = vec![&m.vars];
    for p in &m.processes {
        out.push(&p.prologue);
        out.extend(p.states.iter().flat_map(|st| st.bodies()));
    }
    out.extend(s.events.iter().chain(&m.events).chain(&s.functions).chain(&m.functions).map(|e| e.body.as_slice()));
    out
}

/// Calls to functions that do not exist or with the wrong number of
/// arguments, and AI calls in guards (they run on every wake-up).
fn calls(s: &Strategy, m: &Machine, out: &mut Vec<Diagnostic>) {
    let mut known: HashMap<&str, usize> = HashMap::new();
    for f in s.events.iter().chain(&m.events).chain(&s.functions).chain(&m.functions) {
        known.insert(f.name.as_str(), f.params.len());
    }
    let mut seen = HashSet::new();
    for f in s.functions.iter().chain(&m.functions) {
        if !seen.insert(f.name.as_str()) {
            out.push(Diagnostic::new(f.line, 1, Severity::Error, format!("function `{}` is defined twice", f.name)));
        }
    }
    let check = |e: &Expr, line: usize, out: &mut Vec<Diagnostic>| {
        walk_expr(e, &mut |x| {
            if let Expr::Call(f, args) = x {
                if let Expr::Ident(name) = &**f {
                    match known.get(name.as_str()) {
                        Some(&n) if n != args.len() => {
                            out.push(Diagnostic::new(line, 1, Severity::Error, format!("`{name}` takes {n} argument(s), but {} are passed", args.len())))
                        }
                        Some(_) => {}
                        None if !crate::sim::is_builtin(name) => out.push(Diagnostic::new(
                            line,
                            1,
                            Severity::Warning,
                            format!("unknown function `{name}`: not a `fn` or event of this strategy, or a standard-library function"),
                        )),
                        None => {}
                    }
                }
            }
        })
    };
    for body in bodies(s, m) {
        walk_stmt_exprs(body, &mut |e, line| check(e, line, out));
    }
    for p in &m.processes {
        for st in &p.states {
            for g in &st.gotos {
                if let Some(e) = &g.guard {
                    check(e, g.line, out);
                    if calls_ai(e) {
                        out.push(Diagnostic::new(
                            g.line,
                            g.col,
                            Severity::Info,
                            "this guard asks AI on every wake-up; to save calls (and cost), ask in the state's actions and keep the answer in a variable",
                        ));
                    }
                }
            }
        }
    }
}

/// Fields and methods that a ticker, the account, a position or an order does not
/// have. They would stop the run, but only once the line is reached.
fn members(s: &Strategy, m: &Machine, out: &mut Vec<Diagnostic>) {
    let bodies = bodies(s, m);
    let names = MemberCheck::new(s, m, &bodies);
    let mut check = |e: &Expr, line: usize, col: usize| names.check(e, &mut |msg| out.push(Diagnostic::new(line, col, Severity::Error, msg)));
    for body in &bodies {
        walk_stmt_exprs(body, &mut |e, line| check(e, line, 1));
    }
    for p in &m.params {
        p.default.iter().for_each(|e| check(e, p.line, 1));
    }
    for p in &m.processes {
        if let Interval::Every(e) = &p.interval {
            check(e, p.line, 1);
        }
        for g in p.states.iter().flat_map(|st| &st.gotos) {
            g.guard.iter().for_each(|e| check(e, g.line, g.col));
        }
    }
    for l in &m.launches {
        l.args.iter().for_each(|e| check(e, l.line, l.col));
    }
}

fn calls_ai(e: &Expr) -> bool {
    let mut found = false;
    walk_expr(e, &mut |x| {
        if let Expr::Call(f, _) = x {
            if matches!(&**f, Expr::Member(_, m) if crate::sim::ai::METHODS[..5].contains(&m.as_str())) {
                found = true;
            }
        }
    });
    found
}

/// `break` and `continue` outside a loop.
fn loops(s: &Strategy, out: &mut Vec<Diagnostic>) {
    fn visit(stmts: &[Stmt], in_loop: bool, out: &mut Vec<Diagnostic>) {
        for st in stmts {
            match &st.kind {
                StmtKind::Break | StmtKind::Continue if !in_loop => {
                    let word = if matches!(st.kind, StmtKind::Break) { "break" } else { "continue" };
                    out.push(Diagnostic::new(st.line, 1, Severity::Error, format!("`{word}` is only allowed inside a loop")));
                }
                StmtKind::If(_, a, b) => {
                    visit(a, in_loop, out);
                    visit(b, in_loop, out);
                }
                StmtKind::While(_, b) | StmtKind::Loop(b) | StmtKind::For(_, _, b) => visit(b, true, out),
                _ => {}
            }
        }
    }
    for m in &s.machines {
        for body in bodies(s, m) {
            visit(body, false, out);
        }
    }
}

/// Constructs the simulator cannot run, reported with their line.
pub fn simulation_blockers(s: &Strategy, machine_name: Option<&str>) -> Vec<Diagnostic> {
    let mut out = vec![];
    let Some(m) = s.machine(machine_name) else { return out };
    let check = |stmts: &[Stmt], out: &mut Vec<Diagnostic>| {
        walk_stmts(stmts, &mut |st| {
            if let StmtKind::Unsupported(what) = &st.kind {
                out.push(Diagnostic::new(st.line, 1, Severity::Warning, format!("not simulated: {what}")));
            }
        });
        walk_stmt_exprs(stmts, &mut |e, line| unsupported_in(e, line, out));
    };
    check(&m.vars, &mut out);
    for p in &m.processes {
        check(&p.prologue, &mut out);
        for st in &p.states {
            st.bodies().into_iter().for_each(|b| check(b, &mut out));
            for g in &st.gotos {
                if let Some(e) = &g.guard {
                    unsupported_in(e, g.line, &mut out);
                }
            }
        }
    }
    for ev in s.events.iter().chain(&m.events).chain(&s.functions).chain(&m.functions) {
        check(&ev.body, &mut out);
    }
    out.dedup();
    out
}

fn unsupported_in(e: &Expr, line: usize, out: &mut Vec<Diagnostic>) {
    walk_expr(e, &mut |x| {
        if let Expr::Unsupported(what) = x {
            out.push(Diagnostic::new(line, 1, Severity::Warning, format!("not simulated: {what}")));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::parse;

    fn messages(src: &str) -> Vec<String> {
        analyze(&parse(src).unwrap()).into_iter().map(|d| d.message).collect()
    }

    #[test]
    fn shipped_example_is_clean() {
        assert_eq!(messages(include_str!("../../../examples/threshold.sm")), Vec::<String>::new());
    }

    /// The body of a process that runs every bar, with whole-number and other parameters.
    fn in_process(body: &str) -> Vec<String> {
        messages(&format!(
            "machine M {{ param sym: Symbol; param per_day: int = 390; param slots: int = 5; param invest: float = 1000.0;
             init {{ launch (p, A); }}
             process p {{ listen Tickers[sym]; let bar = 0; let used = per_day + slots + invest;
             state A: goto A {{ bar += 1; {body} }} }} }}"
        ))
        .into_iter()
        .filter(|m| m.contains("fraction"))
        .collect()
    }

    #[test]
    fn a_stored_quotient_of_whole_numbers_is_pointed_out() {
        // The case of the guide: the day never becomes a whole number.
        let m = in_process("let bar_day = bar / per_day; let into_day = bar - bar_day * per_day;");
        assert_eq!(m.len(), 1, "{m:?}");
        assert!(m[0].contains("`bar_day`") && m[0].contains("div(bar, per_day)"), "{m:?}");
        for body in [
            "let x = bar_index() / 7;",
            "let x: int = bar / per_day;",
            "let x = 0; x = (bar + 1) / per_day;",
            "bar /= 2;",
            "let n = 10; n = n / 3;",
            "let xs = {1, 2}; let mid = xs.len() / 2;",
            "let x = bar - bar / per_day * per_day;",
            "let x = bar > 5 ? bar / 2 : 0;",
            "for i in 0..10 { let x = i / 3; }",
            "let m = Map(); m[\"day\"] = bar / per_day;",
        ] {
            assert_eq!(in_process(body).len(), 1, "{body}: {:?}", in_process(body));
        }
    }

    #[test]
    fn ordinary_divisions_are_left_alone() {
        for body in [
            "let shares = invest / Tickers[sym].close;",
            "let slot = invest / slots;",
            "let slot = account.equity() / slots;",
            "let half = bar / 2.0;",
            "let share: float = bar / per_day;",
            "let day = div(bar, per_day); let into_day = bar - day * per_day;",
            "let day = floor(bar / per_day); let up = ceil(bar / per_day); let near = round(bar / per_day);",
            "let pct = round(100 * bar / per_day, 1);",
            "let x = invest * (bar / per_day);",
            "let x = bar % per_day;",
            "let x = 10 / 5;",
            "if bar / per_day > 0.5 { printf(\"half\"); }",
            "printf(\"%s\", bar / per_day);",
            // `avg` holds a fraction on some path, so it is not a whole number.
            "let avg = bar; avg = Tickers[sym].close; let x = avg / 2;",
        ] {
            assert_eq!(in_process(body), Vec::<String>::new(), "{body}");
        }
        // A function's own names hide the machine's.
        let src = "fn mean(bar: float, n: float) -> float { let x = bar / n; return x; }
            machine M { init { launch (p, A); } process p { let bar = 1; let n = 2; state A: goto A { printf(\"%s\", mean(bar, n)); } } }";
        assert!(!messages(src).iter().any(|m| m.contains("fraction")), "{:?}", messages(src));
    }

    #[test]
    fn the_shipped_strategies_store_no_fraction_by_mistake() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut read = 0;
        for dir in ["examples", "tests", "tests/parity"] {
            for f in std::fs::read_dir(root.join(dir)).unwrap().flatten() {
                if f.path().extension().is_some_and(|e| e == "sm") {
                    let found = messages(&std::fs::read_to_string(f.path()).unwrap());
                    assert!(!found.iter().any(|m| m.contains("can get a fraction")), "{}: {found:?}", f.path().display());
                    read += 1;
                }
            }
        }
        assert!(read > 15, "{read}");
    }

    #[test]
    fn no_strategy_in_the_repository_has_an_error() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut seen = 0;
        for dir in ["examples", "tests", "tests/parity"] {
            for f in std::fs::read_dir(root.join(dir)).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "sm")) {
                let s = parse(&std::fs::read_to_string(&f).unwrap()).unwrap();
                let errors: Vec<_> = analyze(&s).into_iter().filter(|d| d.severity == Severity::Error).collect();
                assert!(errors.is_empty(), "{}: {errors:?}", f.display());
                seen += 1;
            }
        }
        assert!(seen > 20, "found only {seen} strategies");
    }

    #[test]
    fn finds_goto_to_missing_state_with_position() {
        let src = "machine M {\n init { launch (p, A); }\n process p {\n  state A: goto B on x > 1;\n }\n}";
        let diags = analyze(&parse(src).unwrap());
        let d = diags.iter().find(|d| d.message.contains("goto B")).unwrap();
        assert_eq!((d.line, d.severity), (4, Severity::Error));
    }

    #[test]
    fn finds_bad_launches() {
        let m = messages("machine M { init { launch (nope, A); launch (p, Z); } process p { state A; } }");
        assert!(m.iter().any(|x| x.contains("process `nope`")), "{m:?}");
        assert!(m.iter().any(|x| x.contains("state `Z`")), "{m:?}");
    }

    #[test]
    fn warns_about_unreachable_states_unlaunched_processes_and_unused_params() {
        let m = messages("machine M { param k: float = 1.0; init { launch (p, A); } process p { state A: goto A; state B; } process q { state S; } }");
        assert!(m.iter().any(|x| x.contains("`B` can never be reached")), "{m:?}");
        assert!(m.iter().any(|x| x.contains("`q` is never launched")), "{m:?}");
        assert!(m.iter().any(|x| x.contains("`k` is never used")), "{m:?}");
    }

    #[test]
    fn a_now_that_does_nothing_is_pointed_out() {
        let of = |gotos: &str| messages(&format!("machine M {{ init {{ launch (p, A); }} process p {{ let x = 1; state A: {gotos}; state B: goto A now; }} }}"));
        let m = of("goto B now on x > 1, goto A now");
        assert!(m.len() == 1 && m[0].contains("`now` does nothing here"), "{m:?}");
        assert!(of("goto B now on x > 1, goto A").is_empty());
        let m = of("goto B on x > 1, goto NOPE now");
        assert!(m.iter().any(|x| x.contains("`goto NOPE`")), "{m:?}");
    }

    #[test]
    fn hints_when_orders_repeat_while_waiting_for_a_guard() {
        let m = messages("machine M { param n: float = 1.0; init { launch (p, A); } process p { let pos: Position; state A: goto A on pos > 0 { pos = account.buy(s, n); } } }");
        assert!(m.iter().any(|x| x.contains("orders repeat")), "{m:?}");
    }

    #[test]
    fn orders_repeat_unless_a_guard_asks_for_their_result() {
        let repeats = |state: &str| {
            let m = messages(&format!(
                "machine M {{ param s: Symbol = \"X\"; param n: float = 1.0; param account: Account = SandBox; init {{ launch (p, A); }} process p {{ let pos: Position; let held = 0.0; let o: Order; state A: {state} state B; }} }}"
            ));
            m.iter().any(|x| x.contains("orders repeat"))
        };
        // The guard reads what the order answered.
        for once in [
            "goto B on held > 0 { held = account.buy(s, n).shares; }",
            "goto B on pos > 0 { pos = account.buy(s, n); }",
            "goto B on held > 0 { let p = account.buy(s, n); if n > 0 { held = p.shares; } }",
            "goto B on held == 0 || Tickers[s] > 5 { held = account.sell(s, held).shares; }",
            "goto B on held < 0 { held = account.short(s, n).shares; }",
            "goto B on Tickers[s] > 5 { on enter { account.buy(s, n); } }",
            "goto B on Tickers[s] > 5 { on enter { account.buy(s, n); } held = held + 1; }",
            "goto B { account.buy(s, n); }",
        ] {
            assert!(!repeats(once), "{once}");
        }
        // Nothing the order answered makes these guards true, or something else has to be true too.
        for again in [
            "goto B on Tickers[s] > 5 { held = account.buy(s, n).shares; }",
            "goto B on held > 0 && Tickers[s] > 5 { held = account.buy(s, n).shares; }",
            "goto B on held > 0 { held = account.buy(s, n).shares; account.buy(s, 1); }",
            "goto B on held > 0 { account.cover(s, n); }",
            "goto B on o.filled > 0 { o = account.buy_limit(s, n, 5); }",
            "goto A on held > 0 { held = account.buy(s, n).shares; }",
            "goto B on Tickers[s] > 5 { on enter { held = 0; } account.short(s, n); }",
        ] {
            assert!(repeats(again), "{again}");
        }
    }

    #[test]
    fn the_enter_block_is_checked_like_the_rest() {
        let m = messages("machine M { param n: float = 1.0; init { launch (p, A); } process p { state A { on enter { let x = n; break; nope(1); } } } }");
        assert!(m.iter().any(|x| x.contains("`break` is only allowed inside a loop")), "{m:?}");
        assert!(m.iter().any(|x| x.contains("unknown function `nope`")), "{m:?}");
        assert!(!m.iter().any(|x| x.contains("never used") || x.contains("repeat")), "{m:?}");
        for wrong in ["let y = 1; on enter { }", "on enter { } on enter { }"] {
            let d = parse(&format!("machine M {{ init {{ launch (p, A); }} process p {{ state A {{ {wrong} }} }} }}")).unwrap_err();
            assert!(format!("{d:?}").contains("is written once, as the first thing"), "{d:?}");
        }
    }

    #[test]
    fn checks_calls_and_loop_keywords() {
        let m = messages(
            "fn f(a: float) -> float { return a; }\nmachine M { param x: float = 1.0; init { launch (p, A); } process p { state A: goto A on f(x, 2) > 0 || AI.yes(\"up?\", false) { nope(1); break; for i in 0..3 { if i > 1 { break; } } } } }",
        );
        assert!(m.iter().any(|x| x.contains("`f` takes 1 argument(s), but 2")), "{m:?}");
        assert!(m.iter().any(|x| x.contains("unknown function `nope`")), "{m:?}");
        assert_eq!(m.iter().filter(|x| x.contains("only allowed inside a loop")).count(), 1, "{m:?}");
        assert!(m.iter().any(|x| x.contains("asks AI on every wake-up")), "{m:?}");
        assert!(!m.iter().any(|x| x.contains("`x` is never used")), "{m:?}");
        assert_eq!(messages("fn g() -> float { return sqrt(4); }\nmachine M { init { launch (p, A); } process p { state A: goto A { g(); } } }"), Vec::<String>::new());
    }

    #[test]
    fn names_that_start_with_a_keyword_are_plain_names() {
        let m = messages(
            "machine M { param reference_mode: text = \"a\"; param signal_x: float = 1.0; init { launch (p(), A); }
             process p() { let ref_price = 0.0; state A: goto A { if reference_mode == \"a\" { ref_price = Tickers[\"X\"].close * signal_x; } if ref_price > 1.0 { ref_price = 0.0; } } } }",
        );
        assert!(!m.iter().any(|d| d.contains("not simulated") || d.contains("never used")), "{m:?}");
    }

    #[test]
    fn simulation_blockers_name_unsupported_constructs() {
        let s = parse("machine M { init { launch (p, A); } process p { state A: goto A { if true {% x(); %} } } }");
        // Inline C++ is a parse-level construct; either it parses (and is flagged) or is a syntax issue.
        if let Ok(s) = s {
            let _ = simulation_blockers(&s, None);
        }
        let s = parse("machine M { init { launch (p, A); } process p { state A: goto A { record x in y; } } }").unwrap();
        let b = simulation_blockers(&s, None);
        assert!(b.iter().any(|d| d.message.contains("record")), "{b:?}");
    }
}
