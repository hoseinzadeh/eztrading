use crate::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// A shared emergency stop. While tripped no *buy* order can be placed; selling
/// and cancelling still work, so positions and working orders can always be closed.
#[derive(Clone, Default)]
pub struct KillSwitch(Arc<AtomicBool>);

impl KillSwitch {
    pub fn trip(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
    pub fn reset(&self) {
        self.0.store(false, Ordering::SeqCst);
    }
    pub fn is_tripped(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Limits enforced *outside* the strategy: no strategy bug can get past them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Limits {
    /// Largest single order, in account currency.
    pub max_order_value: Option<f64>,
    /// Largest position after an order fills.
    pub max_position_value: Option<f64>,
    /// Most orders this deployment may place.
    pub max_orders: Option<u32>,
    /// If set, only these symbols may be traded.
    pub symbols: Option<Vec<String>>,
}

impl Limits {
    /// Real-money connections must have both value limits.
    pub fn complete_for_live(&self) -> std::result::Result<(), String> {
        if self.max_order_value.is_none() || self.max_position_value.is_none() {
            return Err("a live connection needs both `max_order_value` and `max_position_value`".into());
        }
        Ok(())
    }
}

pub struct Guarded<B> {
    inner: B,
    limits: Limits,
    kill: KillSwitch,
    placed: u32,
    notes: Vec<String>,
}

impl<B: Broker> Guarded<B> {
    pub fn new(inner: B, limits: Limits, kill: KillSwitch) -> std::result::Result<Self, String> {
        if inner.environment() == Environment::Live {
            limits.complete_for_live()?;
        }
        Ok(Self { inner, limits, kill, placed: 0, notes: Vec::new() })
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    pub fn set_limits(&mut self, limits: Limits) -> std::result::Result<(), String> {
        if self.inner.environment() == Environment::Live {
            limits.complete_for_live()?;
        }
        self.limits = limits;
        Ok(())
    }

    fn block<T>(&mut self, why: String) -> Result<T> {
        self.notes.push(format!("blocked: {why}"));
        Err(BrokerError::blocked(why))
    }

    /// What the account holds of `symbol` (negative when short).
    fn held(&mut self, symbol: &str) -> Result<f64> {
        match self.inner.positions() {
            Ok(p) => Ok(p.iter().filter(|p| p.symbol == symbol).map(|p| p.qty).sum()),
            Err(e) => self.block(format!("cannot read positions ({e})")),
        }
    }

    /// What working orders already commit for `symbol`, as (unfilled sells, unfilled buys).
    /// A spread's legs count too. Fills that have happened are already in the positions.
    fn pending(&mut self, symbol: &str) -> Result<(f64, f64)> {
        let orders = match self.inner.open_orders() {
            Ok(o) => o,
            Err(e) => return self.block(format!("cannot read working orders ({e})")),
        };
        let (mut sells, mut buys) = (0.0, 0.0);
        for o in orders.iter().filter(|o| !o.state.is_done()) {
            let left = (o.qty - o.filled_qty).max(0.0);
            let mut add = |side: Side, qty: f64| match side {
                Side::Sell => sells += qty,
                Side::Buy => buys += qty,
            };
            if o.legs.is_empty() {
                if o.symbol == symbol {
                    add(o.side, left);
                }
            } else {
                let frac = if o.qty > 0.0 { left / o.qty } else { 1.0 };
                for l in o.legs.iter().filter(|l| l.symbol == symbol) {
                    add(l.side, l.qty * frac);
                }
            }
        }
        Ok((sells, buys))
    }

    fn allowed_symbol(&self, symbol: &str) -> bool {
        match &self.limits.symbols {
            None => true,
            Some(allowed) => allowed.iter().any(|s| s == symbol || s == &crate::options::underlying(symbol)),
        }
    }

    fn count_check(&mut self) -> Result<()> {
        if let Some(max) = self.limits.max_orders {
            if self.placed >= max {
                return self.block(format!("order limit of {max} reached"));
            }
        }
        Ok(())
    }

    fn value_check(&mut self, value: f64, what: &str) -> Result<()> {
        if let Some(max) = self.limits.max_order_value {
            if value > max {
                return self.block(format!("{what} {value:.2} is above the limit {max:.2}"));
            }
        }
        Ok(())
    }

    /// True when a buy only closes a short the account already has (the short leg of
    /// an option spread), after what working buys already commit to closing.
    fn buy_closes_short(&mut self, req: &OrderRequest) -> Result<bool> {
        if req.side != Side::Buy || !crate::options::is_option(&req.symbol) {
            return Ok(false);
        }
        let held = self.held(&req.symbol)?;
        if held >= -1e-9 {
            return Ok(false);
        }
        let (_, pending_buys) = self.pending(&req.symbol)?;
        Ok(-held - pending_buys >= req.qty - 1e-9)
    }

    fn check(&mut self, req: &OrderRequest) -> Result<()> {
        if !self.allowed_symbol(&req.symbol) {
            return self.block(format!("`{}` is not in the allowed symbols", req.symbol));
        }
        // Only orders that add exposure are stopped: closing positions must stay possible.
        // Buying back a short option (the short leg of a spread) closes it.
        let closing_buy = self.buy_closes_short(req)?;
        if self.kill.is_tripped() && req.side == Side::Buy && !closing_buy {
            return self.block("the kill switch is on (buying is stopped; selling and cancelling still work)".into());
        }
        self.count_check()?;
        // A sell may only close what the account holds: never open a short position
        // (for an option that would be an uncovered, unlimited-risk short).
        // Sells already working count against the position, so two resting sells
        // can never add up to more than the account holds.
        if req.side == Side::Sell {
            let mut held = self.held(&req.symbol)?;
            let (mut pending_sells, _) = self.pending(&req.symbol)?;
            if req.qty > held - pending_sells + 1e-9 {
                // A shared read may be older than the buy being sold: look again.
                self.inner.forget_reads();
                held = self.held(&req.symbol)?;
                pending_sells = self.pending(&req.symbol)?.0;
            }
            let free = held - pending_sells;
            if req.qty > free + 1e-9 {
                let detail = if pending_sells > 1e-9 {
                    format!("the account holds {held} and {pending_sells} is already in working sell orders")
                } else {
                    format!("the account holds {held}")
                };
                return self.block(format!("selling {} `{}` would open a short position ({detail})", req.qty, req.symbol));
            }
        }
        // A market order needs a price; an option also needs its contract size, which
        // the brokerage reports with the quote (adjusted contracts are not 100 shares).
        let quote = if req.kind == Kind::Market || crate::options::is_option(&req.symbol) {
            match self.inner.quote(&req.symbol) {
                Ok(q) => Some(q),
                Err(e) => return self.block(format!("cannot price the order ({e})")),
            }
        } else {
            None
        };
        let mult = quote.as_ref().map_or_else(|| crate::options::multiplier(&req.symbol), |q| q.multiplier());
        let price = match req.kind {
            Kind::Limit { limit } => limit,
            Kind::Stop { stop } => stop,
            Kind::Market => quote.as_ref().map_or(0.0, |q| q.ask.max(q.last)),
        };
        let value = req.qty * price * mult;
        self.value_check(value, "order value")?;
        if let (Some(max), Side::Buy, false) = (self.limits.max_position_value, req.side, closing_buy) {
            // Buys still working count too: they are about to be held.
            let held = (self.held(&req.symbol)?.max(0.0) + self.pending(&req.symbol)?.1) * price * mult;
            if held + value > max {
                return self.block(format!("position would be {:.2}, above the limit {max:.2}", held + value));
            }
        }
        Ok(())
    }

    /// Spreads: the same limits, plus a shape check so no spread leaves an uncovered short option.
    fn check_multileg(&mut self, req: &MultiLegRequest) -> Result<()> {
        use crate::options::OptionSymbol;
        if let Err(e) = req.validate() {
            return self.block(e.message);
        }
        if !self.allowed_symbol(&req.underlying) {
            return self.block(format!("`{}` is not in the allowed symbols", req.underlying));
        }
        self.count_check()?;
        let positions = match self.inner.positions() {
            Ok(p) => p,
            Err(e) => return self.block(format!("cannot read positions ({e})")),
        };
        let mut pending = BTreeMap::new();
        for l in &req.legs {
            if !pending.contains_key(&l.symbol) {
                let p = self.pending(&l.symbol)?;
                pending.insert(l.symbol.clone(), p);
            }
        }
        let held = |sym: &str| positions.iter().filter(|p| p.symbol == sym).map(|p| p.qty).sum::<f64>();
        // A leg closes when it reduces a position the account already has, after
        // what working orders already commit to closing.
        let closes = |l: &Leg| {
            let (sells, buys) = pending.get(&l.symbol).copied().unwrap_or((0.0, 0.0));
            match l.side {
                Side::Sell => held(&l.symbol) - sells >= l.qty - 1e-9,
                Side::Buy => -held(&l.symbol) - buys >= l.qty - 1e-9,
            }
        };
        let all_close = req.legs.iter().all(|l| closes(l));
        if self.kill.is_tripped() && !all_close {
            return self.block("the kill switch is on (only spreads that close existing positions are allowed)".into());
        }
        // Each leg's price and contract size, as the brokerage reports them.
        let mut marks = BTreeMap::new();
        for leg in &req.legs {
            match self.inner.quote(&leg.symbol) {
                Ok(q) => marks.insert(leg.symbol.clone(), (q.ask.max(q.last), q.multiplier())),
                Err(e) => return self.block(format!("cannot price `{}` ({e})", leg.symbol)),
            };
        }
        let size = |sym: &str| marks.get(sym).map_or(crate::options::CONTRACT_SIZE, |m| m.1);
        // Every opening short contract must be covered by a long contract of the same right in this order.
        let mut gross = 0.0;
        let mut risk = 0.0;
        for right in [crate::options::Right::Call, crate::options::Right::Put] {
            let of = |side: Side| -> Vec<(f64, f64, f64)> {
                req.legs
                    .iter()
                    .filter(|l| l.side == side && !closes(l))
                    .filter_map(|l| OptionSymbol::parse(&l.symbol).filter(|o| o.right == right).map(|o| (o.strike, l.qty, size(&l.symbol))))
                    .collect()
            };
            let (shorts, longs) = (of(Side::Sell), of(Side::Buy));
            let short_qty: f64 = shorts.iter().map(|x| x.1).sum();
            let long_qty: f64 = longs.iter().map(|x| x.1).sum();
            if short_qty > long_qty + 1e-9 {
                return self.block(format!(
                    "the spread sells {short_qty} {right:?} contract(s) but buys only {long_qty}: an uncovered short option has unlimited risk"
                ));
            }
            // Worst case of a covered short: the widest strike distance, per short contract.
            let width = shorts.iter().flat_map(|s| longs.iter().map(move |l| (s.0 - l.0).abs())).fold(0.0, f64::max);
            let biggest = shorts.iter().chain(&longs).map(|x| x.2).fold(0.0, f64::max);
            risk += short_qty * width * biggest;
        }
        for leg in &req.legs {
            let (mark, mult) = marks[&leg.symbol];
            gross += leg.qty * mark * mult;
        }
        // The larger of the premium changing hands and the spread's worst-case loss.
        let value = gross.max(risk);
        self.value_check(value, "spread value (premium or worst-case loss, whichever is larger)")?;
        if let Some(max) = self.limits.max_position_value {
            if !all_close && value > max {
                return self.block(format!("spread value {value:.2} is above the position limit {max:.2}"));
            }
        }
        Ok(())
    }
}

impl<B: Broker> Broker for Guarded<B> {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn environment(&self) -> Environment {
        self.inner.environment()
    }
    fn account(&mut self) -> Result<Account> {
        self.inner.account()
    }
    fn positions(&mut self) -> Result<Vec<Position>> {
        self.inner.positions()
    }
    fn quote(&mut self, symbol: &str) -> Result<Quote> {
        self.inner.quote(symbol)
    }
    fn place_order(&mut self, req: &OrderRequest) -> Result<Order> {
        self.check(req)?;
        self.placed += 1;
        self.inner.place_order(req)
    }
    fn share_reads(&mut self) -> std::time::Duration {
        self.inner.share_reads()
    }
    fn forget_reads(&mut self) {
        self.inner.forget_reads()
    }
    fn listed_orders(&mut self) -> Result<Vec<Order>> {
        self.inner.listed_orders()
    }
    fn place_new_order(&mut self, req: &OrderRequest) -> Result<Order> {
        self.check(req)?;
        self.placed += 1;
        self.inner.place_new_order(req)
    }
    fn cancel_order(&mut self, id: &str) -> Result<Order> {
        self.inner.cancel_order(id)
    }
    fn order(&mut self, id: &str) -> Result<Order> {
        self.inner.order(id)
    }
    fn open_orders(&mut self) -> Result<Vec<Order>> {
        self.inner.open_orders()
    }
    fn find_by_client_id(&mut self, client_id: &str) -> Result<Option<Order>> {
        self.inner.find_by_client_id(client_id)
    }
    fn place_multileg(&mut self, req: &MultiLegRequest) -> Result<Order> {
        self.check_multileg(req)?;
        self.placed += 1;
        self.inner.place_multileg(req)
    }
    fn trading_hours(&mut self, now: i64, days_back: Option<u32>) -> Result<Filled> {
        self.inner.trading_hours(now, days_back)
    }
    fn option_expirations(&mut self, underlying: &str) -> Result<Vec<String>> {
        self.inner.option_expirations(underlying)
    }
    fn option_strikes(&mut self, underlying: &str, expiry: &str) -> Result<Vec<f64>> {
        self.inner.option_strikes(underlying, expiry)
    }
    fn option_chain(&mut self, underlying: &str, expiry: &str) -> Result<Vec<OptionQuote>> {
        self.inner.option_chain(underlying, expiry)
    }
    fn on_clock(&mut self, now: f64) {
        self.inner.on_clock(now)
    }
    fn on_bar(&mut self, c: &BTreeMap<String, Candle>) {
        self.inner.on_bar(c)
    }
    fn drain_notes(&mut self) -> Vec<String> {
        let mut n = std::mem::take(&mut self.notes);
        n.extend(self.inner.drain_notes());
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(side: Side, sym: &str, qty: f64, id: &str) -> OrderRequest {
        OrderRequest { symbol: sym.into(), side, qty, kind: Kind::Market, tif: Tif::Day, client_id: id.into() }
    }

    fn paper() -> PaperBroker {
        let mut p = PaperBroker::new(100_000.0, 0.0);
        p.set_price("A", 10.0);
        p.set_price("B", 10.0);
        p
    }

    #[test]
    fn order_value_position_symbol_and_count_limits() {
        let limits = Limits { max_order_value: Some(500.0), max_position_value: Some(800.0), max_orders: Some(4), symbols: Some(vec!["A".into()]) };
        let mut g = Guarded::new(paper(), limits, KillSwitch::default()).unwrap();
        assert!(g.place_order(&req(Side::Buy, "A", 60.0, "1")).is_err()); // 600 > 500
        assert!(g.place_order(&req(Side::Buy, "A", 50.0, "2")).is_ok());
        assert!(g.place_order(&req(Side::Buy, "A", 30.0, "3")).is_ok()); // position 800
        let e = g.place_order(&req(Side::Buy, "A", 1.0, "4")).unwrap_err(); // 810 > 800
        assert_eq!(e.kind, ErrorKind::Blocked);
        assert!(g.place_order(&req(Side::Buy, "B", 1.0, "5")).is_err());
        assert!(g.place_order(&req(Side::Sell, "A", 10.0, "6")).is_ok());
        assert!(g.place_order(&req(Side::Sell, "A", 10.0, "7")).is_ok());
        assert!(g.place_order(&req(Side::Sell, "A", 10.0, "8")).is_err()); // count
        assert!(g.drain_notes().iter().all(|n| n.starts_with("blocked: ")));
    }

    #[test]
    fn kill_switch_blocks_buying_but_not_selling_or_cancelling() {
        let kill = KillSwitch::default();
        let mut g = Guarded::new(paper(), Limits::default(), kill.clone()).unwrap();
        let o = g.place_order(&OrderRequest { kind: Kind::Limit { limit: 1.0 }, ..req(Side::Buy, "A", 1.0, "1") }).unwrap();
        g.place_order(&req(Side::Buy, "A", 5.0, "held")).unwrap();
        kill.trip();
        assert!(g.place_order(&req(Side::Buy, "A", 1.0, "2")).is_err());
        assert!(g.place_order(&req(Side::Sell, "A", 5.0, "sell")).is_ok());
        assert_eq!(g.cancel_order(&o.id).unwrap().state, OrderState::Canceled);
        kill.reset();
        assert!(g.place_order(&req(Side::Buy, "A", 1.0, "3")).is_ok());
    }

    #[test]
    fn sells_can_close_but_never_open_a_short_position() {
        let mut g = Guarded::new(paper(), Limits::default(), KillSwitch::default()).unwrap();
        let e = g.place_order(&req(Side::Sell, "A", 1.0, "1")).unwrap_err();
        assert!(e.message.contains("short"), "{e}");
        g.place_order(&req(Side::Buy, "A", 3.0, "2")).unwrap();
        assert!(g.place_order(&req(Side::Sell, "A", 4.0, "3")).is_err());
        assert!(g.place_order(&req(Side::Sell, "A", 3.0, "4")).is_ok());
    }

    #[test]
    fn working_sells_count_against_the_position() {
        let mut g = Guarded::new(paper(), Limits::default(), KillSwitch::default()).unwrap();
        g.place_order(&req(Side::Buy, "A", 10.0, "buy")).unwrap();
        // a resting stop and a resting take-profit, each for the whole position: the second would go short
        let stop = OrderRequest { kind: Kind::Stop { stop: 8.0 }, ..req(Side::Sell, "A", 10.0, "stop") };
        let o = g.place_order(&stop).unwrap();
        let take = OrderRequest { kind: Kind::Limit { limit: 12.0 }, ..req(Side::Sell, "A", 10.0, "take") };
        let e = g.place_order(&take).unwrap_err();
        assert!(e.message.contains("working sell orders"), "{e}");
        // partial sells up to what is left are fine
        let half = OrderRequest { kind: Kind::Limit { limit: 12.0 }, ..req(Side::Sell, "A", 0.0, "none") };
        assert!(g.place_order(&OrderRequest { qty: 1.0, ..half.clone() }).is_err());
        // once the stop is cancelled the take-profit fits
        g.cancel_order(&o.id).unwrap();
        assert!(g.place_order(&take).is_ok());
    }

    #[test]
    fn spreads_are_refused_when_they_cannot_be_valued() {
        let mut g = Guarded::new(paper(), Limits::default(), KillSwitch::default()).unwrap();
        let r = MultiLegRequest {
            underlying: "SPY".into(),
            legs: vec![
                Leg::new("SPY250117P00450000", Side::Buy, 1.0),
                Leg::new("SPY250117P00460000", Side::Sell, 1.0),
            ],
            price: NetPrice::Even,
            tif: Tif::Day,
            client_id: "s".into(),
        };
        // no price for SPY: the guard cannot value it and stops it
        assert_eq!(g.place_multileg(&r).unwrap_err().kind, ErrorKind::Blocked);
        let mut plain = paper();
        assert_eq!(plain.place_multileg(&r).unwrap_err().kind, ErrorKind::Rejected);
    }

    #[test]
    fn buying_back_a_short_option_closes_it_even_with_the_kill_switch_on() {
        let mut p = PaperBroker::new(100_000.0, 0.0);
        p.set_price("SPY", 455.0);
        p.on_clock(crate::options::days_from_civil(2024, 12, 2) as f64);
        let kill = KillSwitch::default();
        let limits = Limits { max_position_value: Some(5_000.0), ..Limits::default() };
        let mut g = Guarded::new(p, limits, kill.clone()).unwrap();
        let (long, short) = ("SPY241220P00450000", "SPY241220P00460000");
        let spread = MultiLegRequest {
            underlying: "SPY".into(),
            legs: vec![Leg::new(long, Side::Buy, 1.0), Leg::new(short, Side::Sell, 1.0)],
            price: NetPrice::Market,
            tif: Tif::Day,
            client_id: "open".into(),
        };
        assert_eq!(g.place_multileg(&spread).unwrap().state, OrderState::Filled);
        assert_eq!(g.held(short).unwrap(), -1.0);
        kill.trip();
        // more short exposure is refused, buying the short back is not
        let more = OrderRequest { symbol: long.into(), ..req(Side::Buy, "x", 1.0, "more") };
        assert!(g.place_order(&more).unwrap_err().message.contains("kill switch"));
        let too_many = OrderRequest { symbol: short.into(), ..req(Side::Buy, "x", 2.0, "two") };
        assert!(g.place_order(&too_many).is_err(), "buying 2 would go long on top of closing");
        let back = OrderRequest { symbol: short.into(), ..req(Side::Buy, "x", 1.0, "back") };
        assert_eq!(g.place_order(&back).unwrap().state, OrderState::Filled);
        // then the long leg can be sold
        let sell = OrderRequest { symbol: long.into(), ..req(Side::Sell, "x", 1.0, "sell") };
        assert_eq!(g.place_order(&sell).unwrap().state, OrderState::Filled);
        assert!(g.positions().unwrap().is_empty());
    }

    #[test]
    fn live_connections_require_both_value_limits() {
        let live = paper().named("real", Environment::Live);
        assert!(Guarded::new(live, Limits { max_order_value: Some(1.0), ..Limits::default() }, KillSwitch::default()).is_err());
        let live = paper().named("real", Environment::Live);
        let lim = Limits { max_order_value: Some(1.0), max_position_value: Some(2.0), ..Limits::default() };
        assert!(Guarded::new(live, lim, KillSwitch::default()).is_ok());
    }
}
