//! The trading session, which a strategy reads as `session.date`, `session.minute`,
//! `session.minutes_left`, `session.is_open` and `session.is_last_bar`.
//!
//! The hours come from a trading calendar ([`ezt_data::calendar`]). Calendars are kept in
//! Settings, one per market, and a run takes the one that fits its first symbol.

use crate::ast::{walk_expr, walk_stmt_exprs, walk_stmts, Expr, Stmt, StmtKind};
use crate::market;
use crate::model::{Diagnostic, Interval, Machine, Severity, Strategy};
use crate::settings::{ConnectionType, Field, Resolved, Section, Settings, TestStep};
use ezt_data::calendar::{Calendar, Moment, Schedule};
use std::sync::Arc;

/// The name a strategy reads.
pub const NAME: &str = "session";
pub const FIELDS: [&str; 5] = ["date", "minute", "minutes_left", "is_open", "is_last_bar"];
/// The Settings section that holds the calendars.
pub const SECTION: &str = "calendars";
pub(crate) const KIND: &str = "calendar";
/// The connection a calendar is filled from: `data:<provider>` or `broker:<connection>`.
pub(crate) const SOURCE: &str = "source";
/// Unix seconds.
pub(crate) const FILLED_AT: &str = "filled_at";
pub(crate) const COVERS_FROM: &str = "covers_from";
pub(crate) const COVERS_TO: &str = "covers_to";

/// Where `session` gets its values in a run.
#[derive(Debug, Clone, Default)]
pub enum Sessions {
    /// No trading calendar was chosen.
    #[default]
    Unset,
    /// Like `Unset`, with what to do about it.
    Missing(String),
    /// The prices are made up or have no time, so there is no session to speak of.
    NoDates,
    Calendar {
        schedule: Arc<Schedule>,
        /// A bar is a price at its time, not a period that starts then.
        quotes: bool,
    },
}

impl Sessions {
    pub fn new(calendar: &Calendar) -> Result<Sessions, String> {
        let schedule = calendar.schedule().map_err(|e| if calendar.name.is_empty() { format!("the trading calendar: {e}") } else { format!("the trading calendar {}: {e}", calendar.name) })?;
        Ok(Sessions::Calendar { schedule: Arc::new(schedule), quotes: false })
    }

    /// The sessions of a run: none when its prices have no real dates.
    pub fn of(calendar: Option<&Calendar>, real_dates: bool, quotes: bool) -> Result<Sessions, String> {
        let sessions = calendar.map(Sessions::new).transpose()?;
        Ok(match sessions {
            _ if !real_dates => Sessions::NoDates,
            None => Sessions::Unset,
            Some(Sessions::Calendar { schedule, .. }) => Sessions::Calendar { schedule, quotes },
            Some(other) => other,
        })
    }

    /// Whether a strategy that reads `session` can run.
    pub fn ready(&self) -> Result<(), String> {
        match self {
            Sessions::Unset => Err("`session` needs a trading calendar: choose one for this market in Settings, under Trading calendars".into()),
            Sessions::Missing(why) => Err(why.clone()),
            Sessions::NoDates => Err("`session` needs prices with real dates and times, and these prices have none (they are generated, or only a list of closes); use a market-data provider, a CSV with a time column, or `bars` in a test".into()),
            Sessions::Calendar { .. } => Ok(()),
        }
    }

    /// The values for the bar called `label`. `now` (Unix seconds) is given when the bar may
    /// still be forming.
    pub fn at(&self, label: &str, bar_secs: f64, now: Option<i64>) -> Result<Moment, String> {
        self.ready()?;
        let Sessions::Calendar { schedule, quotes } = self else { unreachable!("ready() passes only calendars") };
        let start = time_of(label)?;
        let now = if *quotes { Some(now.unwrap_or(start)) } else { now };
        schedule.at(start, bar_secs, now).ok_or_else(|| format!("the time {label} is out of range"))
    }
}

/// Unix seconds of a bar's label. Fractions of a second are left out.
fn time_of(label: &str) -> Result<i64, String> {
    let whole = match (label.find('.'), label.strip_suffix('Z')) {
        (Some(dot), Some(_)) => format!("{}Z", &label[..dot]),
        _ => label.to_owned(),
    };
    market::parse_time(&whole).map(|(t, _)| t).map_err(|e| format!("`session` cannot place this bar in time: {e}"))
}

// ---- in the strategy -----------------------------------------------------------

/// Calls `f` on every expression of a machine and what it shares with the others, with its line.
fn exprs(s: &Strategy, m: &Machine, f: &mut dyn FnMut(&Expr, usize)) {
    let mut lists: Vec<&[Stmt]> = vec![&s.globals, &m.vars];
    for p in &m.params {
        p.default.iter().for_each(|e| f(e, p.line));
    }
    for p in &m.processes {
        if let Interval::Every(e) = &p.interval {
            f(e, p.line);
        }
        lists.push(&p.prologue);
        for st in &p.states {
            st.gotos.iter().for_each(|g| g.guard.iter().for_each(|e| f(e, g.line)));
            lists.extend(st.bodies());
        }
    }
    for l in &m.launches {
        l.args.iter().chain(l.for_each.iter().map(|(_, e)| e)).for_each(|e| f(e, l.line));
    }
    lists.extend(s.events.iter().chain(&m.events).chain(&s.functions).chain(&m.functions).map(|e| e.body.as_slice()));
    for list in lists {
        walk_stmt_exprs(list, f);
    }
}

/// Whether the strategy uses the name for something of its own.
fn taken(s: &Strategy, m: &Machine) -> bool {
    let functions = || s.events.iter().chain(&m.events).chain(&s.functions).chain(&m.functions);
    let mut found = m.params.iter().any(|p| p.name == NAME)
        || m.processes.iter().any(|p| p.args.iter().any(|(n, _)| n == NAME))
        || m.launches.iter().any(|l| l.for_each.as_ref().is_some_and(|(n, _)| n == NAME))
        || functions().any(|f| f.name == NAME || f.params.iter().any(|n| n == NAME));
    let bodies = [s.globals.as_slice(), &m.vars].into_iter().chain(m.processes.iter().flat_map(|p| std::iter::once(p.prologue.as_slice()).chain(p.states.iter().flat_map(|st| st.bodies())))).chain(functions().map(|f| f.body.as_slice()));
    for b in bodies {
        walk_stmts(b, &mut |st| {
            if let StmtKind::Decl { name, .. } | StmtKind::For(name, ..) = &st.kind {
                found |= name == NAME;
            }
        });
    }
    found
}

fn is_session(e: &Expr) -> bool {
    matches!(e, Expr::Ident(n) if n == NAME)
}

/// Whether the machine reads the trading session.
pub fn used(s: &Strategy, m: &Machine) -> bool {
    let mut found = false;
    exprs(s, m, &mut |e, _| walk_expr(e, &mut |x| found |= is_session(x)));
    found && !taken(s, m)
}

/// Like [`used`] for the machine a run picks: the one named, or the first.
pub fn used_by(s: &Strategy, machine: Option<&str>) -> bool {
    machine.map_or(s.machines.first(), |n| s.machines.iter().find(|m| m.name == n)).is_some_and(|m| used(s, m))
}

/// Mistakes with `session`, and times of day that a simulation leaves out.
pub fn check(s: &Strategy, m: &Machine, out: &mut Vec<Diagnostic>) {
    for p in &m.processes {
        if let Some(at) = &p.at {
            let message = format!("process `{}` runs {at}, but simulations and practice bots in Studio do not follow a time of day: it wakes on its interval alone; to act at a certain time, compare `session.minute` (minutes since the open) or `session.minutes_left`", p.name);
            out.push(Diagnostic::new(p.line, 1, Severity::Warning, message));
        }
    }
    if taken(s, m) {
        return;
    }
    exprs(s, m, &mut |e, line| {
        let mut say = |message: String| {
            let d = Diagnostic::new(line, 1, Severity::Error, message);
            if !out.iter().any(|o| (o.line, &o.message) == (d.line, &d.message)) {
                out.push(d);
            }
        };
        let (mut names, mut fields) = (0, 0);
        walk_expr(e, &mut |x| match x {
            Expr::Member(o, field) if is_session(o) => {
                fields += 1;
                if !FIELDS.contains(&field.as_str()) {
                    say(format!("`session` has no `{field}`; it has {}", FIELDS.join(", ")));
                }
            }
            Expr::Assign(_, target, _) if matches!(&**target, Expr::Member(o, _) if is_session(o)) || is_session(target) => say("`session` can only be read".into()),
            x if is_session(x) => names += 1,
            _ => {}
        });
        if names > fields {
            say(alone());
        }
    });
}

pub(crate) fn alone() -> String {
    format!("`session` is not a value by itself; read one of its parts: {}", FIELDS.map(|f| format!("session.{f}")).join(", "))
}

// ---- in Settings ---------------------------------------------------------------

/// Registers the section. No calendar comes with Studio: `examples/calendars/` has some to import.
pub fn register(s: &Settings) {
    s.register(
        Section::connections(SECTION, "Trading calendars", vec![ConnectionType::new(KIND, "Trading calendar", vec![
            Field::text("time_zone", "Time zone").required().placeholder("Europe/London").help("The market's own time zone. Changes to and from summer time are followed."),
            Field::list("hours", "Regular hours").required().placeholder("Mon-Fri 08:00-16:30")
                .help("Days and hours, or `24 hours` for a market that never closes. A close at or before the open means that the session opens the evening before."),
            Field::list("closed", "Closed days").placeholder("2026-12-25"),
            Field::list("special", "Days with other hours").placeholder("2026-12-24 08:00-12:30").help("Half days, for example."),
            Field::list("symbols", "Symbols").placeholder("BTC/*").help("The symbols of this market. `*` stands for any text."),
            Field::bool("default", "Use for symbols that no calendar lists"),
            // Of a calendar that is filled from a provider: see `calendar_fill`.
            Field::text(SOURCE, "Filled from").hidden(),
            Field::integer(FILLED_AT, "Last filled").hidden(),
            Field::text(COVERS_FROM, "Filled from the date").hidden(),
            Field::text(COVERS_TO, "Filled to the date").hidden(),
        ])])
        .description("When each market is open. A strategy that reads `session` (the date, the minutes since the open and until the close) uses the calendar of its first symbol. Changes apply to backtests at once, and to bots started from then on.")
        .order(25),
    );
    s.register_check(SECTION, Arc::new(|r: &Resolved| calendar(r).schedule().map(|_| ())));
    s.register_tester(SECTION, KIND, Arc::new(test));
}

pub(crate) fn calendar(r: &Resolved) -> Calendar {
    Calendar { name: r.name.clone(), time_zone: r.str("time_zone"), hours: r.list("hours"), closed: r.list("closed"), special: r.list("special") }
}

/// Shows the next days as the calendar has them.
fn test(r: &Resolved) -> Vec<TestStep> {
    let schedule = match calendar(r).schedule() {
        Ok(s) => s,
        Err(e) => return vec![TestStep { name: "read the calendar".into(), ok: false, detail: e }],
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    schedule
        .days(now, 7)
        .into_iter()
        .map(|(date, hours)| TestStep { name: date, ok: true, detail: hours.map_or("closed".into(), |(open, close)| format!("open {open} to {close}")) })
        .collect()
}

/// `*` stands for any text; capitals do not matter.
fn matches(pattern: &str, symbol: &str) -> bool {
    let (pattern, symbol) = (pattern.to_uppercase(), symbol.to_uppercase());
    let Some((head, rest)) = pattern.split_once('*') else { return pattern == symbol };
    let Some(mut left) = symbol.strip_prefix(head) else { return false };
    let mut parts: Vec<&str> = rest.split('*').collect();
    let tail = parts.pop().unwrap_or_default();
    for p in parts {
        match left.find(p) {
            Some(i) => left = &left[i + p.len()..],
            None => return false,
        }
    }
    left.ends_with(tail)
}

/// The calendars in Settings.
#[derive(Debug, Clone, Default)]
pub struct Calendars(Vec<Entry>);

#[derive(Debug, Clone)]
struct Entry {
    calendar: Calendar,
    symbols: Vec<String>,
    default: bool,
}

impl Calendars {
    pub fn read(s: &Settings) -> Calendars {
        Calendars(s.connections(SECTION).iter().map(|c| Entry { calendar: calendar(c), symbols: c.list("symbols"), default: c.bool("default") }).collect())
    }

    /// The calendar called `name`, or the one for `symbol`, or the default one.
    pub fn choose(&self, name: Option<&str>, symbol: &str) -> Result<Option<Calendar>, String> {
        self.choose_for(name, [symbol])
    }

    /// Like [`Calendars::choose`], for the first of `symbols` that a calendar lists.
    pub fn choose_for<'a>(&self, name: Option<&str>, symbols: impl IntoIterator<Item = &'a str>) -> Result<Option<Calendar>, String> {
        let Calendars(all) = self;
        let found = match name.map(str::trim).filter(|n| !n.is_empty()) {
            Some(n) => {
                let there_are = || match all.len() {
                    0 => "there are none yet".to_owned(),
                    _ => format!("there are: {}", all.iter().map(|e| e.calendar.name.as_str()).collect::<Vec<_>>().join(", ")),
                };
                Some(all.iter().find(|e| e.calendar.name == n).ok_or_else(|| format!("there is no trading calendar named `{n}` in Settings ({})", there_are()))?)
            }
            None => symbols.into_iter().find_map(|s| all.iter().find(|e| e.symbols.iter().any(|p| matches(p, s)))).or_else(|| all.iter().find(|e| e.default)),
        };
        Ok(found.map(|e| e.calendar.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyze::analyze;
    use crate::model::parse;
    use serde_json::json;

    fn problems(body: &str) -> Vec<(Severity, String)> {
        let s = parse(&format!("machine M {{ init {{ launch (p, A); }} process p() every 5 min {{ state A: goto A {{ {body} }} }} }}")).unwrap();
        analyze(&s).into_iter().map(|d| (d.severity, d.message)).collect()
    }

    #[test]
    fn the_checker_knows_the_session() {
        assert!(problems("if (session.minute > 30 && session.is_open) { let d = session.date; }").is_empty());
        assert!(problems("if (session.minutes > 30) { let x = 1; }")[0].1.contains("`session` has no `minutes`; it has date, minute,"));
        assert!(problems("session.minute = 3;")[0].1.contains("only be read"));
        assert!(problems("let s = session;")[0].1.contains("not a value by itself"));
        assert!(problems("let session = Map(); session.anything = 1;").is_empty(), "a name of the strategy's own");
    }

    #[test]
    fn a_time_of_day_is_named_as_left_out() {
        let of = |every: &str| {
            let s = parse(&format!("machine M {{ init {{ launch (p, A); }} process p() {every} {{ state A: goto A; }} }}")).unwrap();
            analyze(&s).into_iter().map(|d| d.message).collect::<Vec<_>>().join("\n")
        };
        assert!(of("every day at 15:55").contains("runs at 15:55, but simulations"), "{}", of("every day at 15:55"));
        assert_eq!(of("every day"), "");
    }

    #[test]
    fn a_market_gets_its_calendar() {
        let s = Settings::in_memory(Arc::new(|_| None));
        register(&s);
        let add = |name: &str, v: serde_json::Value| s.add_connection(SECTION, name, KIND, v.as_object().unwrap());
        assert!(Calendars::read(&s).choose(None, "AAA").unwrap().is_none());
        assert!(Calendars::read(&s).choose(Some("x"), "AAA").unwrap_err().contains("there are none yet"));
        add("coins", json!({ "time_zone": "UTC", "hours": ["24 hours"], "symbols": ["BTC*", "*/usd"] })).unwrap();
        add("floor", json!({ "time_zone": "Europe/London", "hours": "Mon-Fri 08:00-16:30", "closed": ["2026-12-25"], "default": true })).unwrap();
        let name = |by: Option<&str>, symbol: &str| Calendars::read(&s).choose(by, symbol).unwrap().unwrap().name;
        assert_eq!([name(None, "BTC-X"), name(None, "eth/USD"), name(None, "VOD"), name(Some("floor"), "BTC")], ["coins", "coins", "floor", "floor"]);
        assert!(Calendars::read(&s).choose(Some("x"), "AAA").unwrap_err().contains("there are: coins, floor"));
        // mistakes are refused when saving, not when a strategy runs
        assert!(add("bad", json!({ "time_zone": "Europe/London", "hours": ["8 to 4"] })).unwrap_err().to_string().contains("`8 to 4` is not trading hours"));
        assert!(s.update_connection(SECTION, "floor", None, None, json!({ "closed": ["Christmas"] }).as_object().unwrap()).is_err());
        let days = s.test(SECTION, Some("coins")).unwrap();
        assert_eq!((days["ok"].clone(), days["steps"].as_array().unwrap().len()), (json!(true), 7), "{days}");
    }

    #[test]
    fn the_example_calendars_can_be_imported() {
        let s = Settings::in_memory(Arc::new(|_| None));
        register(&s);
        for file in [include_str!("../../../examples/calendars/us-stocks.json"), include_str!("../../../examples/calendars/around-the-clock.json")] {
            s.import(&serde_json::from_str(file).unwrap()).unwrap();
        }
        let of = |symbol: &str| Calendars::read(&s).choose(None, symbol).unwrap().unwrap();
        assert_eq!((of("BTC/USD").name.as_str(), of("AAA").name.as_str()), ("around-the-clock", "us-stocks"));
        let stocks = of("AAA").schedule().unwrap();
        let minutes = |day: &str| {
            let start = crate::market::parse_time(day).unwrap().0;
            let m = stocks.at(start, 86_400.0, None).unwrap();
            m.minute + m.minutes_left
        };
        assert_eq!(["2026-12-23", "2026-12-24", "2026-12-25", "2026-12-26", "2026-12-28"].map(minutes), [390, 210, 0, 0, 390]);
    }

    #[test]
    fn patterns() {
        for (p, s, want) in [("AAA", "aaa", true), ("AAA", "AAAB", false), ("*", "X", true), ("A*C", "ABC", true), ("A*C", "AC", true), ("A*A", "A", false), ("*B*D", "ABCD", true), ("*B*D", "ACD", false)] {
            assert_eq!(matches(p, s), want, "{p} {s}");
        }
    }

    #[test]
    fn labels_are_read_as_times() {
        assert_eq!(time_of("2026-12-09T07:00:04.123Z").unwrap(), time_of("2026-12-09T07:00:04Z").unwrap());
        assert!(time_of("t+3").unwrap_err().contains("cannot place this bar in time"));
        assert!(time_of("2026-12-09 07:00:04").unwrap_err().contains("time zone"));
    }
}
