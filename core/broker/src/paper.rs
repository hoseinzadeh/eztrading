use crate::options::{self, model_price, OptionSymbol, Right, SimulatedOptions};
use crate::*;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

/// A deterministic simulated account.
///
/// * market orders fill at the last close (so an order placed while a bar is
///   being processed fills at that bar's close), or with [`FillRule::NextOpen`]
///   wait and fill at the next bar's open. With that rule no order of any kind
///   fills on the bar it was placed on;
/// * limit and stop orders rest until a later bar trades through them, and fill
///   at the limit/stop price or at the open when the bar gapped past it;
/// * fees are a rate of the traded value;
/// * shares can be sold short (market orders through [`Broker::place_short`]) while the
///   total short value stays within the account's equity; the sale's proceeds and the
///   same again as collateral are not available to buy with. There is no borrowing fee
///   and no margin call;
/// * "day" orders are treated like good-till-cancelled (bars have no session).
///
/// Options (OCC symbols) are priced, not quoted: a Black–Scholes model on the
/// underlying's last close, with the underlying's recent realised volatility (or
/// a fixed one). It needs the clock ([`Broker::on_clock`]). Expiry days, strike
/// grid, contract size, volatility and rate all come from [`SimulatedOptions`]
/// ([`PaperBroker::with_options`]). A contract that expires is settled in cash at
/// its intrinsic value (no exercise into shares). The only short positions are the covered
/// short legs of spreads, and a spread needs its worst-case loss in cash.
pub struct PaperBroker {
    name: String,
    cash: f64,
    fee: f64,
    /// Market and stop orders fill this much worse than the price (a rate).
    slippage: f64,
    fill: FillRule,
    /// Short sales among `orders` that wait for the next bar's open.
    waiting_shorts: HashSet<usize>,
    last: BTreeMap<String, f64>,
    positions: BTreeMap<String, (f64, f64)>, // qty (negative when short), average cost
    orders: Vec<Order>,
    by_client: HashMap<String, usize>,
    next: u64,
    environment: Environment,
    /// Days since 1970-01-01, once the clock has been given.
    now: Option<f64>,
    /// Recent (time, close) of each symbol, for realised volatility.
    history: BTreeMap<String, VecDeque<(f64, f64)>>,
    opts: SimulatedOptions,
    notes: Vec<String>,
}

const EPS: f64 = 1e-9;

impl PaperBroker {
    pub fn new(initial_cash: f64, fee_bps: f64) -> Self {
        Self {
            name: "paper".into(),
            cash: initial_cash,
            fee: fee_bps / 10_000.0,
            slippage: 0.0,
            fill: FillRule::default(),
            waiting_shorts: HashSet::new(),
            last: BTreeMap::new(),
            positions: BTreeMap::new(),
            orders: Vec::new(),
            by_client: HashMap::new(),
            next: 1,
            environment: Environment::Simulated,
            now: None,
            history: BTreeMap::new(),
            opts: SimulatedOptions::default(),
            notes: Vec::new(),
        }
    }

    pub fn named(mut self, name: &str, environment: Environment) -> Self {
        self.name = name.to_owned();
        self.environment = environment;
        self
    }

    /// Makes market and stop orders for shares and single options fill `bps`
    /// basis points worse than the price. Limit orders keep their price.
    pub fn with_slippage(mut self, bps: f64) -> Self {
        self.slippage = (bps / 10_000.0).clamp(0.0, 0.5);
        self
    }

    /// When market orders fill (see [`FillRule`]).
    pub fn with_fill(mut self, rule: FillRule) -> Self {
        self.fill = rule;
        self
    }

    fn slipped(&self, kind: Kind, side: Side, price: f64) -> f64 {
        match kind {
            Kind::Limit { .. } => price,
            _ if side == Side::Buy => price * (1.0 + self.slippage),
            _ => price * (1.0 - self.slippage),
        }
    }

    /// How options are listed, priced and settled (see [`SimulatedOptions`]).
    pub fn with_options(mut self, opts: SimulatedOptions) -> Self {
        self.opts = opts;
        self
    }

    fn mult(&self, symbol: &str) -> f64 {
        self.opts.multiplier(symbol)
    }

    fn expires_at(&self, o: &OptionSymbol) -> f64 {
        self.opts.expires_at(o)
    }

    pub fn set_price(&mut self, symbol: &str, price: f64) {
        self.last.insert(symbol.to_owned(), price);
    }

    /// Annualised volatility of `underlying` from its recent closes.
    pub fn volatility(&self, underlying: &str) -> f64 {
        if let Some(v) = self.opts.volatility {
            return v;
        }
        let (fallback, min_returns) = (self.opts.default_volatility, self.opts.min_returns);
        let Some(h) = self.history.get(underlying).filter(|h| h.len() > min_returns) else {
            return fallback;
        };
        let rets: Vec<f64> = h.iter().zip(h.iter().skip(1)).filter(|(a, b)| a.1 > 0.0 && b.1 > 0.0).map(|(a, b)| (b.1 / a.1).ln()).collect();
        let span = h.back().unwrap().0 - h.front().unwrap().0;
        if rets.len() < min_returns || span <= 0.0 {
            return fallback;
        }
        let n = rets.len() as f64;
        let mean = rets.iter().sum::<f64>() / n;
        let var = rets.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (n - 1.0);
        let years_per_step = span / n / 365.25;
        (var / years_per_step).sqrt().clamp(0.05, 3.0)
    }

    /// The model price of an option per share, with `spot` for the underlying (its last close by default).
    fn option_price_at(&self, o: &OptionSymbol, spot: Option<f64>) -> Option<f64> {
        let spot = spot.or_else(|| self.last.get(&o.root).copied())?;
        let now = self.now?;
        let years = (self.expires_at(o) - now) / 365.25;
        Some(model_price(o.right, spot, o.strike, years, self.volatility(&o.root), self.opts.rate))
    }

    /// The last price of a share, or the model price of an option.
    fn price_of(&self, symbol: &str) -> Option<f64> {
        match OptionSymbol::parse(symbol) {
            Some(o) => self.option_price_at(&o, None),
            None => self.last.get(symbol).copied(),
        }
    }

    fn no_price(&self, symbol: &str) -> BrokerError {
        match OptionSymbol::parse(symbol) {
            Some(o) if !self.last.contains_key(&o.root) => BrokerError::rejected(format!("no price for `{}`, the underlying of `{symbol}`", o.root)),
            Some(_) => BrokerError::rejected(format!("cannot price `{symbol}` yet: the simulated account has no clock")),
            None => BrokerError::rejected(format!("no price for `{symbol}`")),
        }
    }

    /// Market value of the shares held short (a positive number).
    fn short_value(&self) -> f64 {
        self.positions
            .iter()
            .filter(|(s, p)| p.0 < 0.0 && !options::is_option(s))
            .map(|(s, p)| -p.0 * self.price_of(s).unwrap_or(p.1))
            .sum()
    }

    /// Cash free to buy with: a short sale's proceeds, and as much again, are held back.
    fn buying_power(&self) -> f64 {
        (self.cash - 2.0 * self.short_value()).max(0.0)
    }

    /// Books `qty` (positive buys, negative sells) of `symbol` at `price` per share.
    fn book(&mut self, symbol: &str, qty: f64, price: f64) -> f64 {
        let mult = self.mult(symbol);
        let fee = price * qty.abs() * mult * self.fee;
        let pos = self.positions.entry(symbol.to_owned()).or_insert((0.0, 0.0));
        if pos.0.abs() < EPS || pos.0.signum() == qty.signum() {
            pos.1 = (pos.1 * pos.0.abs() + price * qty.abs()) / (pos.0.abs() + qty.abs());
            pos.0 += qty;
        } else {
            pos.0 += qty;
            if pos.0.abs() < 1e-12 {
                *pos = (0.0, 0.0);
            }
        }
        if pos.0 == 0.0 {
            self.positions.remove(symbol);
        }
        self.cash -= qty * price * mult + fee;
        fee
    }

    /// Execute up to `want` shares of order `idx` at `price`.
    fn execute(&mut self, idx: usize, price: f64) {
        let (symbol, side, want, unslipped, price) = {
            let o = &self.orders[idx];
            (o.symbol.clone(), o.side, o.qty - o.filled_qty, price, self.slipped(o.kind, o.side, price))
        };
        let mult = self.mult(&symbol);
        let held = self.positions.get(&symbol).map_or(0.0, |p| p.0);
        let (qty, note) = match side {
            Side::Buy => {
                // Buying back a short is always allowed; anything beyond it needs buying power.
                let cover = if mult > 1.0 { 0.0 } else { want.min((-held).max(0.0)) };
                let more = (want - cover).min(self.buying_power() / (price * mult * (1.0 + self.fee)));
                ((cover + more.max(0.0)).max(0.0), "not enough cash")
            }
            Side::Sell => (want.min(held.max(0.0)), "no position to sell"),
        };
        // Contracts are whole.
        let qty = if mult > 1.0 { (qty + EPS).floor() } else { qty };
        if qty <= EPS {
            let o = &mut self.orders[idx];
            o.state = OrderState::Rejected;
            o.message = note.into();
            return;
        }
        let fee = self.book(&symbol, if side == Side::Buy { qty } else { -qty }, price);
        let o = &mut self.orders[idx];
        o.avg_price = if o.filled_qty <= 0.0 { price } else { (o.avg_price * o.filled_qty + price * qty) / (o.filled_qty + qty) };
        o.filled_qty += qty;
        o.fees += fee;
        o.slippage += (price - unslipped).abs() * qty * mult;
        if o.filled_qty >= o.qty - EPS {
            o.state = OrderState::Filled;
        } else {
            o.state = OrderState::Canceled;
            o.message = format!("reduced to {} {}: {note}", o.filled_qty, if mult > 1.0 { "contracts" } else { "shares" });
        }
    }

    /// Sells the shares of order `idx` short at `price`, as far as the account's equity allows.
    fn execute_short(&mut self, idx: usize, price: f64) {
        let (symbol, want) = (self.orders[idx].symbol.clone(), self.orders[idx].qty);
        let refused = |o: &mut Order, why: String| {
            o.state = OrderState::Rejected;
            o.message = why;
        };
        if self.positions.get(&symbol).is_some_and(|p| p.0 > EPS) {
            return refused(&mut self.orders[idx], format!("sell the {symbol} you hold before selling it short"));
        }
        let held: f64 = self.positions.iter().map(|(s, p)| p.0 * self.price_of(s).unwrap_or(p.1) * self.mult(s)).sum();
        let room = ((self.cash + held - self.short_value()) / (price * (1.0 + 2.0 * self.fee))).max(0.0);
        let qty = want.min(room);
        if qty <= EPS {
            return refused(&mut self.orders[idx], "the short positions already equal the account's equity".into());
        }
        let unslipped = price;
        let price = self.slipped(Kind::Market, Side::Sell, unslipped);
        let fee = self.book(&symbol, -qty, price);
        let o = &mut self.orders[idx];
        o.avg_price = price;
        o.filled_qty = qty;
        o.fees = fee;
        o.slippage = (unslipped - price) * qty;
        if qty >= want - EPS {
            o.state = OrderState::Filled;
        } else {
            o.state = OrderState::Canceled;
            o.message = format!("reduced to {qty} shares: short positions may not exceed the account's equity");
        }
    }

    fn marketable(kind: Kind, side: Side, last: f64) -> bool {
        match (kind, side) {
            (Kind::Market, _) => true,
            (Kind::Limit { limit }, Side::Buy) => last <= limit,
            (Kind::Limit { limit }, Side::Sell) => last >= limit,
            (Kind::Stop { stop }, Side::Buy) => last >= stop,
            (Kind::Stop { stop }, Side::Sell) => last <= stop,
        }
    }

    /// Net price of a spread per share (positive: paid, negative: received) and each leg's price.
    fn spread_prices(&self, legs: &[Leg], spot: Option<f64>) -> Option<(f64, Vec<f64>)> {
        let mut net = 0.0;
        let mut each = Vec::with_capacity(legs.len());
        for l in legs {
            let p = self.option_price_at(&OptionSymbol::parse(&l.symbol)?, spot)?;
            net += if l.side == Side::Buy { p } else { -p } * l.qty;
            each.push(p);
        }
        Some((net, each))
    }

    fn spread_marketable(price: NetPrice, net: f64) -> bool {
        match price {
            NetPrice::Market => true,
            NetPrice::Debit { price } => net <= price + EPS,
            NetPrice::Credit { price } => -net >= price - EPS,
            NetPrice::Even => net <= EPS,
        }
    }

    /// Worst-case loss of one spread at expiry (per share), for the cash check.
    fn spread_risk(legs: &[Leg], net: f64) -> f64 {
        let parsed: Vec<(OptionSymbol, &Leg)> = legs.iter().filter_map(|l| OptionSymbol::parse(&l.symbol).map(|o| (o, l))).collect();
        let mut strikes: Vec<f64> = parsed.iter().map(|(o, _)| o.strike).collect();
        strikes.push(0.0);
        let top = strikes.iter().copied().fold(0.0, f64::max);
        strikes.push(top * 2.0 + 1.0);
        // The payoff is piecewise linear in the price at expiry: its minimum is at a strike or an end.
        let worst = strikes
            .iter()
            .map(|&s| parsed.iter().map(|(o, l)| o.intrinsic(s) * l.qty * if l.side == Side::Buy { 1.0 } else { -1.0 }).sum::<f64>())
            .fold(f64::INFINITY, f64::min);
        (net - worst).max(0.0)
    }

    /// Fills spread order `idx` at the model prices with the underlying at `spot`.
    fn execute_spread(&mut self, idx: usize, spot: Option<f64>) {
        let legs = self.orders[idx].legs.clone();
        let Some((net, each)) = self.spread_prices(&legs, spot) else { return };
        let qty = self.orders[idx].qty;
        let risk = Self::spread_risk(&legs, net) * self.opts.contract_size * qty;
        let fees: f64 = legs.iter().zip(&each).map(|(l, p)| p * l.qty * qty * self.opts.contract_size * self.fee).sum();
        if risk + fees > self.cash + EPS {
            let o = &mut self.orders[idx];
            o.state = OrderState::Rejected;
            o.message = format!("not enough cash for the spread's worst-case loss of {risk:.2}");
            return;
        }
        let mut fee = 0.0;
        for (l, p) in legs.iter().zip(&each) {
            let q = l.qty * qty;
            fee += self.book(&l.symbol, if l.side == Side::Buy { q } else { -q }, *p);
        }
        let o = &mut self.orders[idx];
        for (l, p) in o.legs.iter_mut().zip(&each) {
            l.price = *p;
        }
        o.avg_price = net;
        o.filled_qty = qty;
        o.fees = fee;
        o.state = OrderState::Filled;
    }

    fn new_order(&mut self, client_id: &str, symbol: &str, side: Side, qty: f64, kind: Kind, tif: Tif, legs: Vec<Leg>) -> usize {
        let id = format!("P{}", self.next);
        self.next += 1;
        self.orders.push(Order {
            id,
            client_id: client_id.to_owned(),
            symbol: symbol.to_owned(),
            side,
            qty,
            kind,
            tif,
            state: OrderState::Open,
            filled_qty: 0.0,
            avg_price: 0.0,
            fees: 0.0,
            slippage: 0.0,
            message: String::new(),
            legs,
        });
        let idx = self.orders.len() - 1;
        self.by_client.insert(client_id.to_owned(), idx);
        idx
    }

    /// Settles every option that has expired by `now` at its intrinsic value and expires its orders.
    fn expire(&mut self, now: f64) {
        let expired: Vec<(String, f64, OptionSymbol)> = self
            .positions
            .iter()
            .filter_map(|(s, p)| OptionSymbol::parse(s).filter(|o| self.expires_at(&o) <= now).map(|o| (s.clone(), p.0, o)))
            .collect();
        for (sym, qty, o) in expired {
            let Some(spot) = self.last.get(&o.root).copied() else {
                self.notes.push(format!("`{sym}` expired but `{}` has no price; it was settled at 0", o.root));
                self.positions.remove(&sym);
                continue;
            };
            let value = o.intrinsic(spot);
            self.cash += qty * value * self.opts.contract_size;
            self.positions.remove(&sym);
            self.notes.push(format!("{qty} `{sym}` expired with {} at {spot}: settled in cash at {value} per share", o.root));
        }
        let opts = self.opts.clone();
        for o in self.orders.iter_mut().filter(|o| !o.state.is_done()) {
            let syms: Vec<&str> = if o.legs.is_empty() { vec![o.symbol.as_str()] } else { o.legs.iter().map(|l| l.symbol.as_str()).collect() };
            if syms.iter().any(|s| OptionSymbol::parse(s).is_some_and(|x| opts.expires_at(&x) <= now)) {
                o.state = OrderState::Expired;
                o.message = "the option expired".into();
            }
        }
    }
}

impl Broker for PaperBroker {
    fn name(&self) -> &str {
        &self.name
    }

    fn environment(&self) -> Environment {
        self.environment
    }

    fn account(&mut self) -> Result<Account> {
        let held: f64 = self.positions.iter().map(|(s, p)| p.0 * self.price_of(s).unwrap_or(p.1) * self.mult(s)).sum();
        Ok(Account { cash: self.cash, equity: self.cash + held, buying_power: self.buying_power(), currency: "USD".into() })
    }

    fn positions(&mut self) -> Result<Vec<Position>> {
        Ok(self
            .positions
            .iter()
            .filter(|(_, p)| p.0.abs() > 1e-12)
            .map(|(s, p)| Position {
                symbol: s.clone(),
                qty: p.0,
                avg_cost: p.1,
                market_value: p.0 * self.price_of(s).unwrap_or(p.1) * self.mult(s),
            })
            .collect())
    }

    fn quote(&mut self, symbol: &str) -> Result<Quote> {
        match self.price_of(symbol) {
            Some(p) => {
                let contract = OptionSymbol::parse(symbol);
                Ok(Quote {
                    contract_size: contract.as_ref().map(|_| self.mult(symbol)),
                    expires_at: contract.as_ref().map(|o| crate::options::date_time_of(self.expires_at(o))),
                    ..Quote::new(symbol, p, p, p)
                })
            }
            None => Err(self.no_price(symbol)),
        }
    }

    fn find_by_client_id(&mut self, client_id: &str) -> Result<Option<Order>> {
        Ok(self.by_client.get(client_id).map(|&i| self.orders[i].clone()))
    }

    fn place_order(&mut self, req: &OrderRequest) -> Result<Order> {
        if let Some(&i) = self.by_client.get(&req.client_id) {
            return Ok(self.orders[i].clone());
        }
        if !(req.qty.is_finite() && req.qty > 0.0) {
            return Err(BrokerError::rejected(format!("invalid quantity {}", req.qty)));
        }
        if options::is_option(&req.symbol) && req.qty.fract() != 0.0 {
            return Err(BrokerError::rejected(format!("options trade in whole contracts, not {}", req.qty)));
        }
        if let Kind::Limit { limit: p } | Kind::Stop { stop: p } = req.kind {
            if !(p.is_finite() && p > 0.0) {
                return Err(BrokerError::rejected(format!("invalid price {p}")));
            }
        }
        if let Some(o) = OptionSymbol::parse(&req.symbol) {
            if self.now.is_some_and(|now| self.expires_at(&o) <= now) {
                return Err(BrokerError::rejected(format!("`{}` has expired", req.symbol)));
            }
        }
        let Some(last) = self.price_of(&req.symbol) else {
            return Err(self.no_price(&req.symbol));
        };
        let idx = self.new_order(&req.client_id, &req.symbol, req.side, req.qty, req.kind, req.tif, Vec::new());
        if self.fill == FillRule::SameClose && Self::marketable(req.kind, req.side, last) {
            self.execute(idx, last);
        }
        Ok(self.orders[idx].clone())
    }

    fn place_short(&mut self, req: &OrderRequest) -> Result<Order> {
        if let Some(&i) = self.by_client.get(&req.client_id) {
            return Ok(self.orders[i].clone());
        }
        if !(req.qty.is_finite() && req.qty > 0.0) {
            return Err(BrokerError::rejected(format!("invalid quantity {}", req.qty)));
        }
        if req.side != Side::Sell || req.kind != Kind::Market || options::is_option(&req.symbol) {
            return Err(BrokerError::rejected("a short sale is a market sell of shares"));
        }
        // An order that waits is checked when it fills: a sale placed before it may have closed the position by then.
        let long = self.positions.get(&req.symbol).is_some_and(|p| p.0 > EPS);
        if long && self.fill == FillRule::SameClose {
            return Err(BrokerError::rejected(format!("sell the {} you hold before selling it short", req.symbol)));
        }
        let Some(price) = self.price_of(&req.symbol) else {
            return Err(self.no_price(&req.symbol));
        };
        let idx = self.new_order(&req.client_id, &req.symbol, req.side, req.qty, req.kind, req.tif, Vec::new());
        match self.fill {
            FillRule::SameClose => self.execute_short(idx, price),
            FillRule::NextOpen => {
                self.waiting_shorts.insert(idx);
            }
        }
        Ok(self.orders[idx].clone())
    }

    fn place_multileg(&mut self, req: &MultiLegRequest) -> Result<Order> {
        if let Some(&i) = self.by_client.get(&req.client_id) {
            return Ok(self.orders[i].clone());
        }
        req.validate()?;
        // No uncovered shorts: every contract sold to open needs one bought to open, of the same right.
        for right in [Right::Call, Right::Put] {
            let opening = |side: Side| -> f64 {
                req.legs
                    .iter()
                    .filter(|l| l.side == side && OptionSymbol::parse(&l.symbol).is_some_and(|o| o.right == right))
                    .filter(|l| {
                        let held = self.positions.get(&l.symbol).map_or(0.0, |p| p.0);
                        match side {
                            Side::Sell => held < l.qty - EPS,
                            Side::Buy => -held < l.qty - EPS,
                        }
                    })
                    .map(|l| l.qty)
                    .sum()
            };
            if opening(Side::Sell) > opening(Side::Buy) + EPS {
                return Err(BrokerError::rejected("the spread would leave a short option uncovered"));
            }
        }
        if let Some(now) = self.now {
            if let Some(l) = req.legs.iter().find(|l| OptionSymbol::parse(&l.symbol).is_some_and(|o| self.expires_at(&o) <= now)) {
                return Err(BrokerError::rejected(format!("`{}` has expired", l.symbol)));
            }
        }
        let Some((net, _)) = self.spread_prices(&req.legs, None) else {
            return Err(self.no_price(&req.legs[0].symbol));
        };
        let qty = req.legs.iter().map(|l| l.qty).fold(0.0, f64::max);
        // Legs are kept per spread; the order quantity counts spreads.
        let legs: Vec<Leg> = req.legs.iter().map(|l| Leg::new(l.symbol.clone(), l.side, l.qty / qty)).collect();
        let (side, kind) = match req.price {
            NetPrice::Debit { price } => (Side::Buy, Kind::Limit { limit: price }),
            NetPrice::Credit { price } => (Side::Sell, Kind::Limit { limit: price }),
            NetPrice::Even => (Side::Buy, Kind::Limit { limit: 0.0 }),
            NetPrice::Market => (if net >= 0.0 { Side::Buy } else { Side::Sell }, Kind::Market),
        };
        let idx = self.new_order(&req.client_id, &req.underlying, side, qty, kind, req.tif, legs);
        let per_spread = net / qty;
        if self.fill == FillRule::SameClose && Self::spread_marketable(req.price, per_spread) {
            self.execute_spread(idx, None);
        }
        Ok(self.orders[idx].clone())
    }

    fn cancel_order(&mut self, id: &str) -> Result<Order> {
        let Some(o) = self.orders.iter_mut().find(|o| o.id == id) else {
            return Err(BrokerError::rejected(format!("unknown order `{id}`")));
        };
        if !o.state.is_done() {
            o.state = OrderState::Canceled;
        }
        Ok(o.clone())
    }

    fn order(&mut self, id: &str) -> Result<Order> {
        self.orders.iter().find(|o| o.id == id).cloned().ok_or_else(|| BrokerError::rejected(format!("unknown order `{id}`")))
    }

    fn open_orders(&mut self) -> Result<Vec<Order>> {
        Ok(self.orders.iter().filter(|o| !o.state.is_done()).cloned().collect())
    }

    fn option_expirations(&mut self, underlying: &str) -> Result<Vec<String>> {
        let Some(now) = self.now else {
            return Err(BrokerError::rejected("the simulated account has no clock yet"));
        };
        if !self.last.contains_key(underlying) {
            return Err(BrokerError::rejected(format!("no price for `{underlying}`, so no options are listed")));
        }
        Ok(self.opts.expirations(now))
    }

    fn option_strikes(&mut self, underlying: &str, expiry: &str) -> Result<Vec<f64>> {
        if options::day_of(expiry).is_none() {
            return Err(BrokerError::rejected(format!("`{expiry}` is not a date (YYYY-MM-DD)")));
        }
        match self.last.get(underlying) {
            Some(&spot) => Ok(self.opts.strikes(spot)),
            None => Err(BrokerError::rejected(format!("no price for `{underlying}`, so no options are listed"))),
        }
    }

    /// Every listed contract at its model price, with the volatility the model uses
    /// and the model's greeks. Bid, ask and last are all the model price.
    fn option_chain(&mut self, underlying: &str, expiry: &str) -> Result<Vec<options::OptionQuote>> {
        let strikes = self.option_strikes(underlying, expiry)?;
        let expiry = &expiry[..10];
        let (spot, now) = (self.last[underlying], self.now.unwrap_or(0.0));
        let vol = self.volatility(underlying);
        let mut out = Vec::with_capacity(strikes.len() * 2);
        for strike in strikes {
            for right in [Right::Call, Right::Put] {
                let o = OptionSymbol { root: underlying.to_owned(), expiry: expiry.to_owned(), right, strike };
                let years = (self.expires_at(&o) - now) / 365.25;
                let p = model_price(right, spot, strike, years, vol, self.opts.rate);
                let greeks = options::model_greeks(right, spot, strike, years, vol, self.opts.rate);
                let row = options::OptionQuote::from_quote(&o, &Quote { contract_size: Some(self.mult(&o.occ())), ..Quote::new(o.occ(), p, p, p) });
                out.push(options::OptionQuote { iv: greeks.map(|_| vol), greeks, greeks_source: if greeks.is_some() { "model".into() } else { String::new() }, ..row });
            }
        }
        Ok(out)
    }

    fn on_clock(&mut self, now: f64) {
        if !now.is_finite() {
            return;
        }
        self.now = Some(now);
        self.expire(now);
    }

    fn on_bar(&mut self, candles: &BTreeMap<String, Candle>) {
        if self.fill == FillRule::NextOpen {
            // Waiting orders fill at the open, so what the account is worth is measured there too.
            for (s, c) in candles {
                self.last.insert(s.clone(), c.open);
            }
        }
        for idx in 0..self.orders.len() {
            if self.orders[idx].state.is_done() {
                continue;
            }
            let o = &self.orders[idx];
            if !o.legs.is_empty() {
                // Spreads are checked at the bar's close, and at its open when orders wait for that.
                let bar = candles.get(&o.symbol).copied();
                let (price, legs) = (o.kind, o.legs.clone());
                let limit = match (price, o.side) {
                    (Kind::Limit { limit }, Side::Buy) => NetPrice::Debit { price: limit.max(EPS) },
                    (Kind::Limit { limit }, Side::Sell) => NetPrice::Credit { price: limit.max(EPS) },
                    _ => NetPrice::Market,
                };
                let spots = match bar {
                    None => vec![None],
                    Some(c) if self.fill == FillRule::NextOpen => vec![Some(c.open), Some(c.close)],
                    Some(c) => vec![Some(c.close)],
                };
                for spot in spots {
                    if self.spread_prices(&legs, spot).is_some_and(|(net, _)| Self::spread_marketable(limit, net)) {
                        self.execute_spread(idx, spot);
                        break;
                    }
                }
                continue;
            }
            let c = match OptionSymbol::parse(&o.symbol) {
                // An option's range over the bar follows from its underlying's (the model is monotonic in the price).
                Some(opt) => {
                    let Some(u) = candles.get(&opt.root) else { continue };
                    let at = |s: f64| self.option_price_at(&opt, Some(s));
                    let (Some(open), Some(a), Some(b), Some(close)) = (at(u.open), at(u.high), at(u.low), at(u.close)) else { continue };
                    Candle { open, high: a.max(b), low: a.min(b), close }
                }
                None => match candles.get(&o.symbol) {
                    Some(c) => *c,
                    None => continue,
                },
            };
            let o = &self.orders[idx];
            let price = match (o.kind, o.side) {
                // Only an order placed under `FillRule::NextOpen` is still waiting here.
                (Kind::Market, _) => Some(c.open),
                (Kind::Limit { limit }, Side::Buy) if c.low <= limit => Some(limit.min(c.open)),
                (Kind::Limit { limit }, Side::Sell) if c.high >= limit => Some(limit.max(c.open)),
                (Kind::Stop { stop }, Side::Buy) if c.high >= stop => Some(stop.max(c.open)),
                (Kind::Stop { stop }, Side::Sell) if c.low <= stop => Some(stop.min(c.open)),
                _ => None,
            };
            match price {
                Some(p) if self.waiting_shorts.remove(&idx) => self.execute_short(idx, p),
                Some(p) => self.execute(idx, p),
                None => {}
            }
        }
        let now = self.now.unwrap_or(f64::NAN);
        for (s, c) in candles {
            self.last.insert(s.clone(), c.close);
            if !options::is_option(s) && now.is_finite() {
                let h = self.history.entry(s.clone()).or_default();
                if let Some(b) = h.back_mut().filter(|b| b.0 == now) {
                    // A later price inside the same bar replaces the earlier one.
                    b.1 = c.close;
                } else if h.back().map_or(true, |b| b.0 < now) {
                    h.push_back((now, c.close));
                    if h.len() > self.opts.volatility_window + 1 {
                        h.pop_front();
                    }
                }
            }
        }
    }

    fn drain_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(side: Side, qty: f64, kind: Kind, id: &str) -> OrderRequest {
        OrderRequest { symbol: "X".into(), side, qty, kind, tif: Tif::Gtc, client_id: id.into() }
    }

    fn candle(o: f64, h: f64, l: f64, c: f64) -> BTreeMap<String, Candle> {
        BTreeMap::from([("X".to_owned(), Candle { open: o, high: h, low: l, close: c })])
    }

    fn broker() -> PaperBroker {
        let mut b = PaperBroker::new(1000.0, 0.0);
        b.set_price("X", 10.0);
        b
    }

    #[test]
    fn slippage_is_told_apart_from_the_price() {
        let mut b = PaperBroker::new(100_000.0, 0.0).with_slippage(10.0);
        b.set_price("X", 100.0);
        let o = b.place_order(&req(Side::Buy, 50.0, Kind::Market, "1")).unwrap();
        assert!((o.avg_price - 100.1).abs() < 1e-9 && (o.slippage - 5.0).abs() < 1e-9, "{o:?}");
        let o = b.place_order(&req(Side::Sell, 50.0, Kind::Market, "2")).unwrap();
        assert!((o.avg_price - 99.9).abs() < 1e-9 && (o.slippage - 5.0).abs() < 1e-9, "{o:?}");
        let limit = req(Side::Buy, 50.0, Kind::Limit { limit: 101.0 }, "3");
        assert_eq!(b.place_order(&limit).unwrap().slippage, 0.0, "a limit order never fills beyond its limit");
    }

    #[test]
    fn market_orders_fill_at_the_last_price_with_fees() {
        let mut b = PaperBroker::new(1000.0, 100.0); // 1%
        b.set_price("X", 10.0);
        let o = b.place_order(&req(Side::Buy, 50.0, Kind::Market, "a")).unwrap();
        assert_eq!((o.state, o.filled_qty, o.avg_price), (OrderState::Filled, 50.0, 10.0));
        assert!((o.fees - 5.0).abs() < 1e-9);
        assert!((b.account().unwrap().cash - 495.0).abs() < 1e-9);
        let o = b.place_order(&req(Side::Sell, 50.0, Kind::Market, "b")).unwrap();
        assert_eq!(o.state, OrderState::Filled);
        assert!((b.account().unwrap().cash - 990.0).abs() < 1e-9);
    }

    #[test]
    fn repeated_client_ids_are_the_same_order() {
        let mut b = broker();
        let a = b.place_order(&req(Side::Buy, 10.0, Kind::Market, "same")).unwrap();
        let c = b.place_order(&req(Side::Buy, 10.0, Kind::Market, "same")).unwrap();
        assert_eq!(a.id, c.id);
        assert_eq!(b.positions().unwrap()[0].qty, 10.0);
    }

    #[test]
    fn limit_orders_rest_until_the_price_trades_through() {
        let mut b = broker();
        let o = b.place_order(&req(Side::Buy, 10.0, Kind::Limit { limit: 9.0 }, "l")).unwrap();
        assert_eq!(o.state, OrderState::Open);
        b.on_bar(&candle(10.0, 10.5, 9.5, 10.2));
        assert_eq!(b.order(&o.id).unwrap().state, OrderState::Open);
        b.on_bar(&candle(9.8, 9.9, 8.8, 9.2));
        let o = b.order(&o.id).unwrap();
        assert_eq!((o.state, o.avg_price), (OrderState::Filled, 9.0));
    }

    #[test]
    fn a_gap_fills_at_the_open_not_the_limit() {
        let mut b = broker();
        let o = b.place_order(&req(Side::Buy, 10.0, Kind::Limit { limit: 9.0 }, "l")).unwrap();
        b.on_bar(&candle(8.0, 8.5, 7.9, 8.2));
        assert_eq!(b.order(&o.id).unwrap().avg_price, 8.0);
        // a stop sell that gaps down fills at the open too
        b.place_order(&req(Side::Sell, 10.0, Kind::Stop { stop: 8.0 }, "s")).unwrap();
        b.on_bar(&candle(7.0, 7.5, 6.5, 7.2));
        let s = b.order("P2").unwrap();
        assert_eq!((s.state, s.avg_price), (OrderState::Filled, 7.0));
    }

    #[test]
    fn marketable_limits_fill_immediately_and_cancel_works() {
        let mut b = broker();
        let o = b.place_order(&req(Side::Buy, 5.0, Kind::Limit { limit: 11.0 }, "m")).unwrap();
        assert_eq!((o.state, o.avg_price), (OrderState::Filled, 10.0));
        let r = b.place_order(&req(Side::Buy, 5.0, Kind::Limit { limit: 5.0 }, "r")).unwrap();
        assert_eq!(b.open_orders().unwrap().len(), 1);
        assert_eq!(b.cancel_order(&r.id).unwrap().state, OrderState::Canceled);
        assert!(b.open_orders().unwrap().is_empty());
        b.on_bar(&candle(5.0, 5.0, 4.0, 4.5));
        assert_eq!(b.order(&r.id).unwrap().filled_qty, 0.0);
    }

    #[test]
    fn cash_and_position_limits_reduce_or_reject() {
        let mut b = broker();
        let o = b.place_order(&req(Side::Buy, 500.0, Kind::Market, "big")).unwrap();
        assert_eq!((o.state, o.filled_qty), (OrderState::Canceled, 100.0));
        assert!(o.message.contains("not enough cash"));
        let o = b.place_order(&req(Side::Sell, 300.0, Kind::Market, "s")).unwrap();
        assert_eq!(o.filled_qty, 100.0);
        let o = b.place_order(&req(Side::Sell, 1.0, Kind::Market, "s2")).unwrap();
        assert_eq!(o.state, OrderState::Rejected);
    }

    #[test]
    fn bad_requests_are_rejected() {
        let mut b = broker();
        assert!(b.place_order(&req(Side::Buy, 0.0, Kind::Market, "z")).is_err());
        assert!(b.place_order(&req(Side::Buy, f64::NAN, Kind::Market, "n")).is_err());
        assert!(b.place_order(&req(Side::Buy, 1.0, Kind::Limit { limit: -1.0 }, "p")).is_err());
        let mut other = req(Side::Buy, 1.0, Kind::Market, "u");
        other.symbol = "NOPE".into();
        assert!(b.place_order(&other).is_err());
    }

    #[test]
    fn equity_marks_positions_to_the_last_price() {
        let mut b = broker();
        b.place_order(&req(Side::Buy, 10.0, Kind::Market, "a")).unwrap();
        b.on_bar(&candle(10.0, 12.0, 10.0, 12.0));
        let a = b.account().unwrap();
        assert_eq!((a.cash, a.equity), (900.0, 1020.0));
        assert_eq!(b.positions().unwrap()[0].market_value, 120.0);
    }

    use crate::options::days_from_civil;

    const CALL: &str = "ACME240119C00100000";
    const CALL110: &str = "ACME240119C00110000";

    fn optioned() -> PaperBroker {
        let mut b = PaperBroker::new(10_000.0, 0.0).with_options(SimulatedOptions { volatility: Some(0.3), ..Default::default() });
        b.set_price("ACME", 100.0);
        b.on_clock(days_from_civil(2024, 1, 2) as f64);
        b
    }

    #[test]
    fn short_sale_proceeds_and_collateral_cannot_be_spent() {
        let mut b = PaperBroker::new(10_000.0, 0.0);
        b.set_price("X", 100.0);
        b.set_price("Y", 10.0);
        let o = b.place_short(&req(Side::Sell, 40.0, Kind::Market, "s")).unwrap();
        assert_eq!(o.state, OrderState::Filled);
        let a = b.account().unwrap();
        assert_eq!((a.cash, a.equity, a.buying_power), (14_000.0, 10_000.0, 6_000.0));
        let o = b.place_order(&OrderRequest { symbol: "Y".into(), ..req(Side::Buy, 1_000.0, Kind::Market, "y") }).unwrap();
        assert_eq!(o.filled_qty, 600.0);
        // An ordinary sell still never goes short.
        let o = b.place_order(&req(Side::Sell, 5.0, Kind::Market, "z")).unwrap();
        assert_eq!(o.state, OrderState::Rejected);
    }

    fn opt(side: Side, sym: &str, qty: f64, kind: Kind, id: &str) -> OrderRequest {
        OrderRequest { symbol: sym.into(), side, qty, kind, tif: Tif::Gtc, client_id: id.into() }
    }

    fn acme(o: f64, h: f64, l: f64, c: f64) -> BTreeMap<String, Candle> {
        BTreeMap::from([("ACME".to_owned(), Candle { open: o, high: h, low: l, close: c })])
    }

    fn next_open(cash: f64) -> PaperBroker {
        let mut b = PaperBroker::new(cash, 0.0).with_fill(FillRule::NextOpen);
        b.set_price("X", 10.0);
        b
    }

    #[test]
    fn with_next_open_a_market_order_waits_and_fills_at_the_next_open_plus_slippage() {
        let mut b = next_open(100_000.0).with_slippage(100.0);
        let o = b.place_order(&req(Side::Buy, 10.0, Kind::Market, "b")).unwrap();
        assert_eq!((o.state, o.filled_qty), (OrderState::Open, 0.0));
        assert_eq!((b.account().unwrap().cash, b.positions().unwrap().len(), b.open_orders().unwrap().len()), (100_000.0, 0, 1));
        b.on_bar(&candle(12.0, 13.0, 9.0, 11.0));
        let o = b.order(&o.id).unwrap();
        assert_eq!((o.state, o.filled_qty), (OrderState::Filled, 10.0));
        assert!((o.avg_price - 12.12).abs() < 1e-9 && (o.slippage - 1.2).abs() < 1e-9, "{o:?}");
        // Sells pay slippage the other way, and only the open counts.
        let s = b.place_order(&req(Side::Sell, 10.0, Kind::Market, "s")).unwrap();
        b.on_bar(&candle(20.0, 30.0, 10.0, 15.0));
        assert!((b.order(&s.id).unwrap().avg_price - 19.8).abs() < 1e-9);
        assert!(b.open_orders().unwrap().is_empty());
    }

    #[test]
    fn with_next_open_no_order_fills_on_the_bar_it_was_placed_on() {
        let mut b = next_open(100_000.0);
        // Both could fill at the last price of 10.
        let l = b.place_order(&req(Side::Buy, 1.0, Kind::Limit { limit: 11.0 }, "l")).unwrap();
        let s = b.place_order(&req(Side::Buy, 1.0, Kind::Stop { stop: 9.0 }, "s")).unwrap();
        assert_eq!((l.state, s.state), (OrderState::Open, OrderState::Open));
        b.on_bar(&candle(10.5, 12.0, 10.0, 11.5));
        assert_eq!((b.order(&l.id).unwrap().avg_price, b.order(&s.id).unwrap().avg_price), (10.5, 10.5));
    }

    #[test]
    fn with_next_open_cash_and_holdings_are_checked_at_the_open() {
        let mut b = next_open(1000.0);
        // All the cash at 10, but it opens at 12.5: fewer shares, and the order says so.
        let o = b.place_order(&req(Side::Buy, 100.0, Kind::Market, "b")).unwrap();
        b.on_bar(&candle(12.5, 13.0, 12.0, 12.0));
        let o = b.order(&o.id).unwrap();
        assert!((o.filled_qty - 80.0).abs() < 1e-9 && o.message.contains("not enough cash"), "{o:?}");
        // The orders fill in the order they were placed, so the sale is what makes the short possible.
        let sell = b.place_order(&req(Side::Sell, 80.0, Kind::Market, "s")).unwrap();
        let short = b.place_short(&req(Side::Sell, 10.0, Kind::Market, "h")).unwrap();
        let early = b.place_order(&req(Side::Sell, 1.0, Kind::Market, "n")).unwrap();
        b.on_bar(&candle(10.0, 10.0, 10.0, 10.0));
        assert_eq!((b.order(&sell.id).unwrap().state, b.order(&short.id).unwrap().state), (OrderState::Filled, OrderState::Filled));
        assert_eq!(b.positions().unwrap()[0].qty, -10.0);
        assert_eq!(b.order(&early.id).unwrap().state, OrderState::Rejected, "there is nothing left to sell");
        // Without the sale before it, a short of shares that are held is refused at the open.
        let mut b = next_open(1000.0);
        b.place_order(&req(Side::Buy, 5.0, Kind::Market, "b")).unwrap();
        let short = b.place_short(&req(Side::Sell, 5.0, Kind::Market, "h")).unwrap();
        b.on_bar(&candle(10.0, 10.0, 10.0, 10.0));
        let short = b.order(&short.id).unwrap();
        assert!(short.state == OrderState::Rejected && short.message.contains("you hold before selling it short"), "{short:?}");
    }

    #[test]
    fn with_next_open_options_and_spreads_fill_at_the_underlyings_open() {
        let mut b = optioned().with_fill(FillRule::NextOpen);
        let o = b.place_order(&opt(Side::Buy, CALL, 1.0, Kind::Market, "c")).unwrap();
        let legs = vec![Leg::new(CALL, Side::Buy, 1.0), Leg::new(CALL110, Side::Sell, 1.0)];
        let s = b.place_multileg(&MultiLegRequest { underlying: "ACME".into(), legs, price: NetPrice::Market, tif: Tif::Day, client_id: "m".into() }).unwrap();
        assert_eq!((o.state, s.state), (OrderState::Open, OrderState::Open));
        b.on_clock(days_from_civil(2024, 1, 3) as f64);
        b.set_price("ACME", 110.0);
        let (at_open, short_leg) = (b.quote(CALL).unwrap().last, b.quote(CALL110).unwrap().last);
        b.on_bar(&acme(110.0, 111.0, 90.0, 95.0));
        let (o, s) = (b.order(&o.id).unwrap(), b.order(&s.id).unwrap());
        assert_eq!((o.state, s.state), (OrderState::Filled, OrderState::Filled));
        assert!((o.avg_price - at_open).abs() < 1e-9 && (s.avg_price - (at_open - short_leg)).abs() < 1e-9, "{o:?} {s:?}");
    }

    #[test]
    fn options_are_priced_listed_and_traded_per_contract() {
        let mut b = optioned();
        let q = b.quote(CALL).unwrap();
        assert!(q.last > 2.0 && q.last < 6.0, "an at-the-money call 17 days out: {}", q.last);
        assert_eq!(b.option_expirations("ACME").unwrap()[0], "2024-01-05");
        assert!(b.option_strikes("ACME", "2024-01-19").unwrap().contains(&100.0));
        assert!(b.option_expirations("NOPE").is_err());
        let chain = b.option_chain("ACME", "2024-01-19").unwrap();
        let atm: Vec<_> = chain.iter().filter(|q| q.strike == 100.0).collect();
        assert_eq!(atm.len(), 2);
        let (call, put) = (atm.iter().find(|q| q.right == Right::Call).unwrap(), atm.iter().find(|q| q.right == Right::Put).unwrap());
        assert!(call.last > 0.0 && put.last > 0.0 && call.greeks_source == "model");
        assert!(call.greeks.unwrap().delta > 0.3 && put.greeks.unwrap().delta < -0.3);
        assert_eq!(call.symbol, b.quote(&call.symbol).map(|q| q.symbol).unwrap());
        let o = b.place_order(&opt(Side::Buy, CALL, 2.0, Kind::Market, "c")).unwrap();
        assert_eq!((o.state, o.filled_qty), (OrderState::Filled, 2.0));
        assert!((b.account().unwrap().cash - (10_000.0 - 2.0 * 100.0 * q.last)).abs() < 1e-6, "cash moves by 100 per contract");
        assert!((b.account().unwrap().equity - 10_000.0).abs() < 1e-6);
        assert!(b.place_order(&opt(Side::Buy, CALL, 1.5, Kind::Market, "f")).is_err(), "whole contracts only");
        assert_eq!(b.place_order(&opt(Side::Sell, CALL, 3.0, Kind::Market, "s")).unwrap().filled_qty, 2.0, "never sells more than held");
        assert!(b.positions().unwrap().is_empty());
    }

    #[test]
    fn option_limits_work_on_the_underlyings_range() {
        let mut b = optioned();
        let p0 = b.quote(CALL).unwrap().last;
        let o = b.place_order(&opt(Side::Buy, CALL, 1.0, Kind::Limit { limit: p0 - 1.0 }, "l")).unwrap();
        assert_eq!(o.state, OrderState::Open);
        b.on_clock(days_from_civil(2024, 1, 3) as f64);
        b.on_bar(&acme(100.0, 101.0, 99.5, 100.5));
        assert_eq!(b.order(&o.id).unwrap().state, OrderState::Open);
        b.on_clock(days_from_civil(2024, 1, 4) as f64);
        b.on_bar(&acme(99.0, 99.0, 96.0, 97.0));
        let o = b.order(&o.id).unwrap();
        assert_eq!((o.state, o.avg_price), (OrderState::Filled, p0 - 1.0));
    }

    #[test]
    fn expired_options_settle_in_cash_at_intrinsic_value() {
        let mut b = optioned();
        b.place_order(&opt(Side::Buy, CALL, 1.0, Kind::Market, "c")).unwrap();
        let rest = b.place_order(&opt(Side::Sell, CALL, 1.0, Kind::Limit { limit: 50.0 }, "r")).unwrap();
        let cash = b.account().unwrap().cash;
        b.on_clock(days_from_civil(2024, 1, 19) as f64);
        b.on_bar(&acme(104.0, 104.0, 104.0, 104.0));
        assert!(b.quote(CALL).unwrap().last >= 4.0 - 1e-9, "on expiry day it is still worth at least its intrinsic value");
        b.on_clock(days_from_civil(2024, 1, 22) as f64);
        assert!(b.positions().unwrap().is_empty());
        assert!((b.account().unwrap().cash - (cash + 400.0)).abs() < 1e-6);
        assert_eq!(b.order(&rest.id).unwrap().state, OrderState::Expired);
        assert!(b.drain_notes()[0].contains("settled in cash at 4"));
        assert!(b.place_order(&opt(Side::Buy, CALL, 1.0, Kind::Market, "late")).is_err(), "an expired contract cannot be traded");
    }

    #[test]
    fn spreads_fill_together_need_their_risk_in_cash_and_never_go_naked() {
        let mut b = optioned();
        let spread = |legs: Vec<Leg>, price: NetPrice, id: &str| MultiLegRequest { underlying: "ACME".into(), legs, price, tif: Tif::Gtc, client_id: id.into() };
        let (c100, c110) = (b.quote(CALL).unwrap().last, b.quote(CALL110).unwrap().last);
        let debit = c100 - c110;
        let low = spread(vec![Leg::new(CALL, Side::Buy, 2.0), Leg::new(CALL110, Side::Sell, 2.0)], NetPrice::Debit { price: debit / 2.0 }, "low");
        let o = b.place_multileg(&low).unwrap();
        assert_eq!((o.state, o.qty, o.legs[0].qty), (OrderState::Open, 2.0, 1.0), "a debit limit under the market rests");
        b.cancel_order(&o.id).unwrap();
        let o = b.place_multileg(&spread(vec![Leg::new(CALL, Side::Buy, 2.0), Leg::new(CALL110, Side::Sell, 2.0)], NetPrice::Debit { price: debit + 0.5 }, "bull")).unwrap();
        assert_eq!(o.state, OrderState::Filled);
        assert!((o.avg_price - debit).abs() < 1e-9 && (o.legs[0].price - c100).abs() < 1e-9 && (o.legs[1].price - c110).abs() < 1e-9);
        let held: BTreeMap<String, f64> = b.positions().unwrap().into_iter().map(|p| (p.symbol, p.qty)).collect();
        assert_eq!((held[CALL], held[CALL110]), (2.0, -2.0));
        assert!((b.account().unwrap().equity - 10_000.0).abs() < 1e-6, "a short leg is a liability in equity");
        // a naked short call is refused
        let naked = spread(vec![Leg::new(CALL110, Side::Sell, 1.0), Leg::new("ACME240119C00120000", Side::Sell, 1.0)], NetPrice::Market, "naked");
        assert!(b.place_multileg(&naked).unwrap_err().message.contains("uncovered"));
        // a credit spread needs its worst-case loss (width - credit) in cash
        let mut poor = PaperBroker::new(500.0, 0.0).with_options(SimulatedOptions { volatility: Some(0.3), ..Default::default() });
        poor.set_price("ACME", 100.0);
        poor.on_clock(days_from_civil(2024, 1, 2) as f64);
        let credit = spread(vec![Leg::new(CALL, Side::Sell, 1.0), Leg::new(CALL110, Side::Buy, 1.0)], NetPrice::Market, "credit");
        let o = poor.place_multileg(&credit).unwrap();
        assert_eq!(o.state, OrderState::Rejected, "{}", o.message);
        // closing the bull spread: sell the long leg, buy back the short one
        let close = spread(vec![Leg::new(CALL, Side::Sell, 2.0), Leg::new(CALL110, Side::Buy, 2.0)], NetPrice::Market, "close");
        assert_eq!(b.place_multileg(&close).unwrap().state, OrderState::Filled);
        assert!(b.positions().unwrap().is_empty());
        assert!((b.account().unwrap().cash - 10_000.0).abs() < 1e-6);
    }

    #[test]
    fn volatility_is_measured_from_recent_closes() {
        let mut b = PaperBroker::new(1000.0, 0.0);
        assert_eq!(b.volatility("ACME"), SimulatedOptions::default().default_volatility);
        for i in 0..40 {
            b.on_clock(19_000.0 + i as f64);
            let p = if i % 2 == 0 { 100.0 } else { 101.0 };
            b.on_bar(&acme(p, p, p, p));
        }
        let v = b.volatility("ACME");
        // daily moves of about 1% are about 19% a year
        assert!(v > 0.15 && v < 0.25, "{v}");
    }
}
