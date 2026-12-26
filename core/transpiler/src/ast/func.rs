
use super::*;
use crate::token;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Func {
    Fn(Fn),
    Static(Fn),
    Const(Fn),
    Index(Fn),
    Cons(Fn),
    Event(Event),
    Process(ProcFn),
}

impl Func {
    pub fn inner(&self) -> &Fn {
        match self {
            Func::Fn(f)
            | Func::Index(f)
            | Func::Static(f)
            | Func::Const(f)
            | Func::Cons(f) => f,
            Func::Event(f) => &f.func,
            Func::Process(f) => &f.func
        }
    }
    pub fn inner_mut(&mut self) -> &mut Fn {
        match self {
            Func::Fn(f)
            | Func::Static(f)
            | Func::Index(f)
            | Func::Const(f)
            | Func::Cons(f) => f,
            Func::Event(f) => &mut f.func,
            Func::Process(f) => &mut f.func
        }
    }
}

impl Func {
    fn set_directive(mut self, is_directive: bool) -> Self {
        self.inner_mut().is_directive = is_directive;
        self
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Fn {
    pub(crate) ident: Token,
    pub(crate) args: Vec<(Token, Type)>,
    pub(crate) interval: Option<Interval>,
    pub(crate) ret: Type,
    pub(crate) block: Block,
    pub(crate) is_directive: bool,
    pub(crate) initializers: String,
}

fn compile_arg(mut tokens: Pairs<Rule>, ns: &NameSpace) -> Result<(Token, Type)> {
    let mut next = tokens.next().unwrap();
    Ok(if next.as_rule() == Rule::constant {
        next = tokens.next().unwrap();
        if next.as_rule() == Rule::refr {
            next = tokens.next().unwrap();
            (token!(next), Type::compile(tokens.next().unwrap(), ns)?.into_ref().into_const())
        } else if next.as_rule() == Rule::signal_ref {
            next = tokens.next().unwrap();
            (token!(next), Type::compile(tokens.next().unwrap(), ns)?.into_signal().into_ref().into_const())
        } else {
            (token!(next), Type::compile(tokens.next().unwrap(), ns)?)
        }
    } else if next.as_rule() == Rule::refr {
        next = tokens.next().unwrap();
        (token!(next), Type::compile(tokens.next().unwrap(), ns)?.into_ref())
    } else if next.as_rule() == Rule::signal_ref {
        next = tokens.next().unwrap();
        (token!(next), Type::compile(tokens.next().unwrap(), ns)?.into_signal().into_ref())
    } else {
        (token!(next), Type::compile(tokens.next().unwrap(), ns)?)
    })
}

fn compile_args(mut tokens: Pairs<Rule>, ns: &NameSpace) -> Result<Vec<(Token, Type)>> {
    let mut args = Vec::new();
    while let Some(token) = tokens.next() {
        args.push(compile_arg(token.into_inner(), ns)?);
    }
    Ok(args)
}

impl Compile for Func {
    type Output = Self;

    fn compile(token: Pair<Rule>, ns: &NameSpace) -> Result<Self> {
        let rule = token.as_rule();
        let mut f = Fn::default();

        if rule == Rule::init || rule == Rule::launcher {
            f.ident = ns.nid.borrow().current().clone();
            f.block = ns.scoped(None, |_| {
                Block::compile(token.into_inner().next().unwrap(), ns)
            })?;
            return Ok(Func::Cons(f));
        }
        let mut tokens = token.clone().into_inner();
        let mut next = tokens.next().unwrap();
        let is_directive = next.as_rule() == Rule::directive;
        if is_directive {
            next = tokens.next().unwrap();
        }
        let is_static = (next.as_rule() == Rule::modifier) && (next.as_str() == "static");
        let is_const = (next.as_rule() == Rule::modifier) && (next.as_str() == "const");

        Ok(match rule {
            Rule::func => if is_static {
                Func::Static(Fn::compile(token, ns)?)
            } else if is_const {
                Func::Const(Fn::compile(token, ns)?)
            } else {
                Func::Fn(Fn::compile(token, ns)?)
            },
            Rule::index => {
                Func::Index(Fn::compile(token, ns)?)
            },
            Rule::event => Func::Event(Event::compile(token, ns)?),
            Rule::process => Func::Process(ProcFn::compile(token, ns)?),
            _ => unreachable!("{:?}", rule)
        }.set_directive(is_directive))
    }

    fn header(&self) -> Lines {
        if self.inner().is_directive {
            Lines::new()
        } else {
            match self {
                Func::Cons(f)
                | Func::Index(f)
                | Func::Fn(f) => f.header() << ";",
                Func::Process(f) => f.header() << ";",
                Func::Event(f) => f.header() << ";",
                Func::Static(f) => Lines::new() << "static " << f.header() << ";",
                Func::Const(f) => f.header() << " const;",
            }
        }
    }

    fn source(&self, ns: &str) -> Lines {
        if self.inner().is_directive {
            Lines::new()
        } else {
            match self {
                Func::Cons(f) | Func::Index(f) => f.source(ns),
                // a function guards against runaway recursion (32 calls deep, like Studio)
                Func::Fn(f) | Func::Static(f) => f.source_guarded(ns),
                Func::Const(f) => f.source_guarded(&format!("{}|const", ns)),
                Func::Event(f) => f.source(ns),
                Func::Process(f) => f.source(ns),
            }
        }
    }

    fn specialize(self, generics: &mut HashMap<Token, Type>, ns: &NameSpace) -> Self {
        match self {
            Func::Fn(f) => Func::Fn(f.specialize(generics, ns)),
            Func::Static(f) => Func::Static(f.specialize(generics, ns)),
            Func::Index(f) => Func::Index(f.specialize(generics, ns)),
            Func::Const(f) => Func::Const(f.specialize(generics, ns)),
            Func::Cons(f) => Func::Cons(f.specialize(generics, ns)),
            Func::Event(f) => Func::Event(f.specialize(generics, ns)),
            Func::Process(f) => Func::Process(f.specialize(generics, ns)),
        }
    }

    fn goto_def(&self) -> Option<Token> {
        self.inner().goto_def()
    }
}

impl Compile for Fn {
    type Output = Self;
    
    fn compile(token: Pair<Rule>, ns: &NameSpace) -> Result<Self::Output> {
        let mut tokens = token.into_inner();
        let mut next = tokens.next().unwrap();
        let mut f = Fn::default();
        if next.as_rule() == Rule::modifier || next.as_rule() == Rule::directive {
            next = tokens.next().unwrap();
        }
        if next.as_rule() == Rule::args {
            f.ident = Token::from("operator[]");
        } else {
            f.ident = token!(next);
            next = tokens.next().unwrap();
        }
        if next.as_rule() == Rule::args {
            f.args = compile_args(next.into_inner(), ns)?;
            next = tokens.next().unwrap();
        }
        if next.as_rule() == Rule::interval {
            f.interval = Some(Interval::compile(next, ns)?);
            next = tokens.next().unwrap();
        }
        if next.as_rule() == Rule::refr {
            f.ret = Type::compile(tokens.next().unwrap(), ns)?.into_ref();
            next = tokens.next().unwrap();
        } else if next.as_rule() == Rule::signal_ref {
            f.ret = Type::compile(tokens.next().unwrap(), ns)?.into_signal().into_ref().into_const();
            next = tokens.next().unwrap();
        } else if next.as_rule() == Rule::typ {
            f.ret = Type::compile(next, ns)?;
            next = tokens.next().unwrap();
        } else {
            f.ret = Type::Void;
        }
        f.block = ns.scoped(None, |scope| {
            for (arg, ty) in &f.args {
                scope.borrow_mut().defs.push((arg.clone(), Definition::Arg(arg.clone(), ty.clone())));
            }
            Block::compile(next, ns)
        })?;
        Ok(f)
    }

    fn header(&self) -> Lines {
        if self.is_directive { return Lines::new() }
        let mut lines = Lines::new();
        if !self.ret.is_none() {
            lines = lines << self.ret.header() << " ";
        }
        lines << &self.ident << "("
            << self.args.iter()
            .map(|(name, ty)| ty.header() << " " << name)
            .collect::<Lines>().join(", ") << ")"
    }

    fn source(&self, ns: &str) -> Lines {
        self.source_with(ns, false)
    }

    fn specialize(mut self, generics: &mut HashMap<Token, Type>, ns: &NameSpace) -> Self {
        self.args = self.args.iter().map(|(a, t)| (a.clone(), t.clone().specialize(generics, ns).clone())).collect();
        self.block = self.block.specialize(generics, ns);
        self.ret = self.ret.specialize(generics, ns);
        self
    }

    fn goto_def(&self) -> Option<Token> {
        Some(self.ident.clone())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProcFn {
    pub(crate) func: Fn
}

impl Compile for ProcFn {
    type Output = Self;

    fn compile(token: Pair<Rule>, ns: &NameSpace) -> Result<Self> {
        let mut me = Self {
            func: Fn::compile(token, ns)?
        };
        let name = me.func.ident.as_str();
        me.func.args.insert(0,
            (Token::from(format!("__{}_process", name).as_str()),
            Type::Path(vec![r#type::Path::Ident(
                Token::from(format!("__{}_process_t*", name).as_str()))], None)));
        Ok(me)
    }

    fn header(&self) -> Lines {
        // a coroutine: it gives the thread back between wakes (see package/inc/scheduler.h)
        Lines::new() << "sml::Task " << &self.func.ident << "("
            << self.func.args.iter()
            .map(|(name, ty)| ty.header() << " " << name)
            .collect::<Lines>().join(", ") << ")"
    }

    fn source(&self, ns: &str) -> Lines {
        let mut lines = Lines::new();
        let mut resubmit = false;
        let _statics = statics::enter();
        lines = lines << "sml::Task " << ns << &self.func.ident << "("
            << self.func.args.iter()
            .map(|(name, ty)| ty.header() << " " << name)
            .collect::<Lines>().join(", ") << ") {" << NewLine
            << "auto *__current_process__ = __" << &self.func.ident << "_process;" << NewLine
            << "sml::bind_machine(this);" << NewLine
            // what the runtime keeps per thread, while this process is not running
            << "sml::Wake __wake;" << NewLine
            << "__wake.begin(__current_process__);" << NewLine
            << "try {" << NewLine
            // the process's `static` variables
            << "sml::snapshot::Locals __locals;" << NewLine
            << self.func.block.source(ns) << NewLine;
        if let Some(int) = &self.func.interval {
            if !int.is_continual() {
                lines = lines << "__current_process__->set_next_cycle(system_clock::now());" << NewLine
                              << "__current_process__->reschedule();" << NewLine;
            } else {
                resubmit = true;
            }
        }

        
        lines = lines << "/* class __stack_t: public __stack_objects_t" << NewLine
            << "{" << NewLine
            << self.func.block.stack().into_iter().map(|l| l.header()).collect::<Lines>() << NewLine
            << "}" << NewLine
            << "*/" << NewLine;


        // The process's variables: what a snapshot keeps besides its state.
        let vars: Vec<Token> = match &self.func.block {
            Block::Block(statements) => statements.iter().filter_map(|s| match s {
                Statement::Def(v) if !v.is_directive && !v.ty.is_static() && !v.val_is_signal && !v.transient => Some(v.ident.clone()),
                _ => None,
            }).collect(),
            _ => vec![],
        };
        let states: Vec<Token> = self.func.block.states().iter().map(|s| s.ident.clone()).collect();
        let args: String = self.func.args[1..].iter().map(|(a, _)| format!(", {}", a.as_str())).collect();
        let load: String = vars.iter().map(|v| format!("__in.var(\"{0}\", {0});\n", v.as_str())).collect();
        // A bot saved before its strategy had an `on enter` block does not run it for the state it is in.
        let on_enter = self.func.block.states().iter().any(|s| s.on_enter.is_some());
        let load = if on_enter { format!("{load}__current_process__->__entered = true;\n__in.var(\"on enter\", __current_process__->__entered);\n") } else { load };
        let go: String = states.iter().map(|s| format!("if (__in.state() == \"{0}\") __current_process__->state = __{1}_process_t::{0};\n", s.as_str(), self.func.ident.as_str())).collect();
        lines = lines << format!("const std::string __key = sml::snapshot::key(\"{}\"{args});\nbool __restored = false;\n", self.func.ident.as_str()).as_str()
            << "while (__current_process__->is_running()) {" << NewLine

            <<    "__wake.end();" << NewLine
            <<    "co_await __current_process__->next_wake();" << NewLine
            <<    "sml::bind_machine(this);" << NewLine
            <<    "__wake.begin(__current_process__);" << NewLine
            // another process stopped the run while this one waited: hand back and exit
            <<    "if (!__current_process__->is_running()) { __current_process__->notify(); break; }" << NewLine;
        // Loaded at the first wake, when the machine has been built.
        lines = lines << format!("if (!__restored) {{\n__restored = true;\nif (auto __in = this->restored(__key)) {{\n__locals.load(__in);\n{load}{go}}}\n}}\n").as_str();

        if let Some(int) = &self.func.interval {
            if !int.is_continual() {
                lines = lines <<  "__current_process__->set_next_cycle(" << int.source("") << ");" << NewLine;
            }
        }
        // An indicator without enough bars skips the wake (as in Studio); any other error is
        // reported and stops the whole run, as in Studio.
        lines = lines << "try {" << NewLine;
        // `goto X now` runs X in this wake too, but no state twice, so a ring of them ends.
        let with_now = self.func.block.states().iter().any(|s| s.uses_now());
        if with_now {
            lines = lines << format!("bool __ran[{}] = {{}};\n__run_state:\n__ran[__current_process__->state] = true;\n", states.len()).as_str();
        }
        lines = lines << "switch (__current_process__->state) {" << NewLine;
        for state in self.func.block.states() {
            lines += state.lines(self.func.ident.as_str(), with_now);
        }
        let named: String = states.iter().map(|s| format!("case __{1}_process_t::{0}: __out.state(\"{0}\"); break;\n", s.as_str(), self.func.ident.as_str())).collect();
        let keep: String = vars.iter().map(|v| format!("__out.var(\"{0}\", {0});\n", v.as_str())).collect();
        let keep = if on_enter { format!("{keep}__out.var(\"on enter\", __current_process__->__entered);\n") } else { keep };
        let commit = format!("{{\nsml::snapshot::Writer __out;\nswitch (__current_process__->state) {{\n{named}}}\n{keep}__locals.save(__out);\nthis->commit(__key, __out);\n}}\n");
        let catch = format!(
            "}} catch (const sml::NoHistory &) {{\n}} catch (const std::exception &__e) {{\nsml::report(\"process {}\", __e.what());\n__current_process__->stop();\nthis->fail(__e.what());\n}}\n",
            self.func.ident.as_str()
        );
        if resubmit {
            lines << "}" << NewLine << catch.as_str()
                << commit.as_str()
                << "__current_process__->resubmit();" << NewLine
                << "}" << NewLine
                << catch.as_str()
                << "__wake.end();" << NewLine
                << "co_return;" << NewLine
                << "}"
        } else {
            lines << "}" << NewLine << catch.as_str()
                << commit.as_str()
                << "__current_process__->notify();" << NewLine
                << "}" << NewLine
                << catch.as_str()
                << "__wake.end();" << NewLine
                << "co_return;" << NewLine
                << "}"
        }
    }

    fn specialize(self, generics: &mut HashMap<Token, Type>, ns: &NameSpace) -> Self {
        Self {
            func: self.func.specialize(generics, ns)
        }
    }

    fn goto_def(&self) -> Option<Token> {
        self.func.goto_def()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Interval {
    Continual,
    Millis(Expr, Option<Expr>),
    Second(Expr, Option<Expr>),
    Minute(Expr, Option<Expr>),
    Hour(Expr, Option<Expr>),
    Day(Expr, Time, Option<Expr>),
    Month(Expr, u32, Time, Option<Expr>),
    Year(Expr, u32, u32, Time, Option<Expr>),
    Custom(Expr, Option<Expr>)
}

impl Interval {
    pub fn is_continual(&self) -> bool {
        if let Self::Continual = self {
            true
        } else {
            false
        }
    }
}

impl Compile for Interval {
    type Output = Self;

    fn compile(token: Pair<Rule>, ns: &NameSpace) -> Result<Self::Output> {
        let mut tokens = token.into_inner();
        let mut next = tokens.next().unwrap();
        let mut rep: Expr = Expr::Num(Token::from("1"));
        let mut expr = None;
        let mut every_day = false;
        let mut every_month = false;
        if next.as_rule() == Rule::expr {
            rep = Expr::compile(next, ns)?;
            if let Some(n) = tokens.next() {
                next = n;
            } else {
                return Ok(if let Some(next) = tokens.next() {
                    Self::Custom(rep, Some(Expr::compile(next.clone(), ns)?))
                } else {
                    Self::Custom(rep, None)
                })
            }
        }
        let rule = next.as_rule();
        if rule == Rule::expr {
            expr = Some(Expr::compile(next.clone(), ns)?);
        }
        if rule == Rule::continual {
            return Ok(Self::Continual);
        }
        if rule == Rule::milli {
            return Ok(Self::Millis(rep, expr));
        }
        if rule == Rule::second {
            return Ok(Self::Second(rep, expr));
        }
        if rule == Rule::minute {
            return Ok(Self::Minute(rep, expr));
        }
        if rule == Rule::hour {
            return Ok(Self::Hour(rep, expr));
        }
        let mut next = None;
        if rule == Rule::day {
            every_day = true;
            next = tokens.next();
        }
        if rule == Rule::month {
            every_month = true;
            next = tokens.next();
        }
        if rule == Rule::year {
            next = tokens.next();
        }

        let mut day = 1;
        if let Some(nxt) = &next {
            if nxt.as_rule() == Rule::int {
                day = nxt.as_str().parse().unwrap();
                next = tokens.next();
            }
        }
        
        let mut mon = 1;
        if let Some(nxt) = &next {
            if nxt.as_rule() == Rule::date {
                let mut date = nxt.as_str().split("/");
                mon = date.next().unwrap().trim().parse().unwrap();
                day = date.next().unwrap().trim().parse().unwrap();
                next = tokens.next();
            }
        }

        let mut at = Time { hour: 9, min: 1, sec: 0 };
        if let Some(nxt) = &next {
            if nxt.as_rule() == Rule::at {
                at = Time::compile(nxt.clone().into_inner().next().unwrap(), ns)?;
                next = tokens.next();
            }
        }
        if let Some(nxt) = &next {
            if nxt.as_rule() == Rule::expr {
                expr = Some(Expr::compile(nxt.clone(), ns)?);
            }
        }
        Ok(if every_day {
            Self::Day(rep, at, expr)
        } else if every_month {
            Self::Month(rep, day, at, expr)
        } else {
            Self::Year(rep, mon, day, at, expr)
        })
    }

    /// Returns the from expr
    fn header(&self) -> Lines {
        match self {
            Interval::Continual => Lines::new(),
            Interval::Millis(_, e)
            | Interval::Second(_, e)
            | Interval::Minute(_, e)
            | Interval::Hour(_, e)
            | Interval::Day(_, _, e) 
            | Interval::Month(_, _, _, e)
            | Interval::Year(_, _, _, _, e)
            | Interval::Custom(_, e) => if let Some(expr) = e {
                expr.header()
            } else {
                Lines::new()
            },
        }
    }

    /// Returns the next cycle
    fn source(&self, _ns: &str) -> Lines {
        match self {
            Interval::Continual => Lines::new(),
            Interval::Millis(s, _) => Lines::new() << "system_clock::now() + duration::milliseconds(" << s.source("") << ")",
            Interval::Second(s, _) => Lines::new() << "system_clock::now() + duration::seconds(" << s.source("") << ")",
            Interval::Minute(m, _) => Lines::new() << "system_clock::now() + duration::minutes(" << m.source("") << ")",
            Interval::Hour(h, _) => Lines::new() << "system_clock::now() + duration::hours(" << h.source("") << ")",
            Interval::Day(d, t, _) => Lines::new() << "duration::days_at(" << d.source("") << ", " << t.source("") << ")",
            Interval::Month(m, d, t, _) => Lines::new() << "duration::months_at(" << m.source("") << ", " << d << ", " << t.source("") << ")",
            Interval::Year(y, m, d, t, _) => Lines::new() << "duration::years_at(" << y.source("") << ", " << m << ", " << d << ", " << t.source("") << ")",
            Interval::Custom(c, _) => Lines::new() << "system_clock::now() + " << c.source("")
        }
    }

    fn goto_def(&self) -> Option<Token> {
        None
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Time {
    hour: u8,
    min: u8,
    sec: u8,
}

impl Compile for Time {
    type Output = Self;

    fn compile(token: Pair<Rule>, _ns: &NameSpace) -> Result<Self::Output> {
        let mut tokens = token.into_inner(); // clock
        let mut clock = tokens.next().unwrap().as_str().split(":"); // clock_num
        let hour = clock.next().unwrap();
        let mut hour: u8 = hour.trim().parse().unwrap();
        let min: u8 = clock.next().unwrap().trim().parse().unwrap();
        let mut sec = 0;
        if let Some(s) = clock.next() {
            sec = s.trim().parse().unwrap();
        }
        if let Some(pm) = tokens.next() {
            if pm.as_rule() == Rule::pm {
                if hour < 12 { hour += 12; }
            }
        }
        Ok(Time { hour, min, sec })
    }

    fn source(&self, _ns: &str) -> Lines {
        Lines::new() << format!("{}, {}, {}", self.hour, self.min, self.sec)
    }

    fn goto_def(&self) -> Option<Token> {
        None
    }
}


#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Event {
    func: Fn
}

impl Compile for Event {
    type Output = Self;

    fn compile(token: Pair<Rule>, ns: &NameSpace) -> Result<Self> {
        let mut me = Self {
            func: Fn::compile(token, ns)?
        };
        me.func.args.push((Token::from("__current_process__"), Type::Prim(Token::from("Worker*"))));
        me.func.ret = Type::Prim(Token::from("bool"));
        Ok(me)
    }

    fn header(&self) -> Lines {
        self.func.header()
    }

    fn source(&self, ns: &str) -> Lines {
        self.func.source(ns)
    }

    fn specialize(self, generics: &mut HashMap<Token, Type>, ns: &NameSpace) -> Self {
        Self {
            func: self.func.specialize(generics, ns)
        }
    }

    fn goto_def(&self) -> Option<Token> {
        self.func.goto_def()
    }
}
impl Fn {
    /// The function's C++ source, with a recursion guard (see `sml::CallDepth`).
    pub fn source_guarded(&self, ns: &str) -> Lines {
        self.source_with(ns, true)
    }

    fn source_with(&self, ns: &str, guarded: bool) -> Lines {
        if self.is_directive {
            return Lines::new();
        }
        let mut lines = Lines::new();
        let parts: Vec<&str> = ns.split("|").collect();
        let mut renamed = self.clone();
        renamed.ident.ident = format!("{}{}", parts[0], self.ident.ident);
        lines = lines << renamed.header()
            << self.initializers.as_str()
            << if parts.len() == 2 {" const {"} else {" {"} << NewLine;
        if guarded {
            lines = lines << "sml::CallDepth __depth;" << NewLine;
        }
        lines << self.block.source(ns) << NewLine << "}"
    }
}
