use crate::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// One call to a brokerage and what came back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Call {
    pub op: String,
    /// What was asked (symbol, order id, client id...). Replay checks it.
    pub key: String,
    pub result: std::result::Result<Value, BrokerError>,
}

/// Where recorded calls go. The deployment appends them to its event log.
pub type Sink = Arc<Mutex<dyn FnMut(&Call) + Send>>;

pub struct Recording<B> {
    inner: B,
    sink: Sink,
}

impl<B: Broker> Recording<B> {
    pub fn new(inner: B, sink: Sink) -> Self {
        Self { inner, sink }
    }

    fn rec<T: Serialize>(&self, op: &str, key: &str, r: &Result<T>) {
        let result = match r {
            Ok(v) => Ok(serde_json::to_value(v).unwrap_or(Value::Null)),
            Err(e) => Err(e.clone()),
        };
        if let Ok(mut f) = self.sink.lock() {
            f(&Call { op: op.into(), key: key.into(), result });
        }
    }
}

macro_rules! recorded {
    ($self:ident, $op:literal, $key:expr, $call:expr) => {{
        let r = $call;
        $self.rec($op, $key, &r);
        r
    }};
}

impl<B: Broker> Broker for Recording<B> {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn environment(&self) -> Environment {
        self.inner.environment()
    }
    fn account(&mut self) -> Result<Account> {
        recorded!(self, "account", "", self.inner.account())
    }
    fn positions(&mut self) -> Result<Vec<Position>> {
        recorded!(self, "positions", "", self.inner.positions())
    }
    fn quote(&mut self, symbol: &str) -> Result<Quote> {
        recorded!(self, "quote", symbol, self.inner.quote(symbol))
    }
    fn place_order(&mut self, req: &OrderRequest) -> Result<Order> {
        recorded!(self, "place_order", &req.client_id, self.inner.place_order(req))
    }
    fn cancel_order(&mut self, id: &str) -> Result<Order> {
        recorded!(self, "cancel_order", id, self.inner.cancel_order(id))
    }
    fn order(&mut self, id: &str) -> Result<Order> {
        recorded!(self, "order", id, self.inner.order(id))
    }
    fn open_orders(&mut self) -> Result<Vec<Order>> {
        recorded!(self, "open_orders", "", self.inner.open_orders())
    }
    fn place_multileg(&mut self, req: &MultiLegRequest) -> Result<Order> {
        recorded!(self, "place_multileg", &req.client_id, self.inner.place_multileg(req))
    }
    fn find_by_client_id(&mut self, client_id: &str) -> Result<Option<Order>> {
        recorded!(self, "find_by_client_id", client_id, self.inner.find_by_client_id(client_id))
    }
    // Only used to fill a calendar, never by a strategy, so it is not part of the record.
    fn trading_hours(&mut self, now: i64, days_back: Option<u32>) -> Result<Filled> {
        self.inner.trading_hours(now, days_back)
    }
    fn option_expirations(&mut self, underlying: &str) -> Result<Vec<String>> {
        recorded!(self, "option_expirations", underlying, self.inner.option_expirations(underlying))
    }
    fn option_strikes(&mut self, underlying: &str, expiry: &str) -> Result<Vec<f64>> {
        recorded!(self, "option_strikes", &format!("{underlying} {expiry}"), self.inner.option_strikes(underlying, expiry))
    }
    // A chain is only shown to people, never used by a strategy, so it is not part of the record.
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
        self.inner.drain_notes()
    }
}

/// Decides when a [`Replay`] may start talking to the real broker. It stays
/// closed while a restart re-runs the strategy from its log, and is opened only
/// once that re-run has finished cleanly.
#[derive(Clone, Debug)]
pub struct ReplayGate(Arc<AtomicBool>);

impl ReplayGate {
    /// A closed gate: calls past the end of the recording fail.
    pub fn closed() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }
    /// An open gate, for a broker with nothing to replay.
    pub fn opened() -> Self {
        Self(Arc::new(AtomicBool::new(true)))
    }
    pub fn open(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
    pub fn is_open(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Serves recorded calls back, in order, while a strategy is re-run from its
/// bar history after a restart. If the strategy now asks for something different
/// from what was recorded the run has diverged and the call fails instead of guessing.
///
/// Once the recorded calls run out, calls go to the real broker only if the gate
/// is open. While it is closed (the restart is still re-running old bars) a call
/// past the end of the recording means the log lost some calls, for example in a
/// crash, and it fails: the re-run must never send an order the first run may
/// already have sent.
pub struct Replay<B> {
    inner: B,
    queue: VecDeque<Call>,
    gate: ReplayGate,
}

impl<B: Broker> Replay<B> {
    /// Replays `calls`, then hands over to the real broker straight away.
    pub fn new(inner: B, calls: Vec<Call>) -> Self {
        Self::gated(inner, calls, ReplayGate::opened())
    }

    /// Replays `calls`; after them, the real broker is reached only once `gate` is open.
    pub fn gated(inner: B, calls: Vec<Call>, gate: ReplayGate) -> Self {
        Self { inner, queue: calls.into(), gate }
    }

    pub fn remaining(&self) -> usize {
        self.queue.len()
    }

    fn diverged(&mut self, op: &str, key: &str) -> BrokerError {
        let msg = match self.queue.front() {
            Some(head) => format!("restart recovery diverged: expected `{op} {key}` but the log has `{} {}`", head.op, head.key),
            None => format!("restart recovery diverged at `{op} {key}`"),
        };
        self.queue.clear();
        BrokerError::new(ErrorKind::Diverged, msg)
    }

    fn take<T: for<'de> Deserialize<'de>>(&mut self) -> Option<Result<T>> {
        let call = self.queue.pop_front()?;
        Some(match call.result {
            Ok(v) => serde_json::from_value(v).map_err(|e| BrokerError::new(ErrorKind::Diverged, format!("unreadable log entry: {e}"))),
            Err(e) => Err(e),
        })
    }

    /// The next recorded answer to `op key`. Past the end of the recording: `None`
    /// (ask the real broker) for every call once the gate is open, and while it is
    /// closed only for calls that change nothing or only take risk away (reads and
    /// cancels). Placements have their own path, [`Self::next_placement`].
    fn next<T: for<'de> Deserialize<'de>>(&mut self, op: &str, key: &str) -> Option<Result<T>> {
        let head = self.queue.front()?;
        if head.op != op || head.key != key {
            return Some(Err(self.diverged(op, key)));
        }
        self.take()
    }

    /// Like [`Self::next`], for placing an order. Past the end of the recording with
    /// the gate closed, the log lost the call (for example in a crash between sending
    /// the order and writing it down). The order is then looked up by its client id:
    /// if the brokerage has it, that is the answer; otherwise, or if it cannot tell,
    /// nothing is sent and recovery stops. Re-running old bars never places an order.
    fn next_placement(&mut self, op: &str, client_id: &str) -> Option<Result<Order>> {
        let Some(head) = self.queue.front() else {
            if self.gate.is_open() {
                return None;
            }
            // Answered from the log on a later restart, through the branch below.
            return Some(match self.inner.find_by_client_id(client_id) {
                Ok(Some(o)) => Ok(o),
                Ok(None) => Err(self.lost(op, client_id, "the brokerage has no such order")),
                Err(e) => Err(self.lost(op, client_id, &format!("the brokerage could not say whether it has it: {}", e.message))),
            });
        };
        // An earlier recovery looked this order up instead of placing it.
        if head.op == "find_by_client_id" && head.key == client_id {
            return Some(match self.take::<Option<Order>>()? {
                Ok(Some(o)) => Ok(o),
                Ok(None) => Err(self.lost(op, client_id, "the brokerage had no such order")),
                Err(e) => Err(e),
            });
        }
        if head.op != op || head.key != client_id {
            return Some(Err(self.diverged(op, client_id)));
        }
        self.take()
    }

    fn lost(&self, op: &str, client_id: &str, why: &str) -> BrokerError {
        BrokerError::new(
            ErrorKind::Diverged,
            format!(
                "restart recovery ran out of recorded brokerage calls at `{op} {client_id}` and {why}, so nothing was sent; \
                 check the account's orders and positions before trading again"
            ),
        )
    }
}

macro_rules! replayed {
    ($self:ident, $op:literal, $key:expr, $call:expr) => {
        match $self.next($op, $key) {
            Some(r) => r,
            None => $call,
        }
    };
}

impl<B: Broker> Broker for Replay<B> {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn environment(&self) -> Environment {
        self.inner.environment()
    }
    fn account(&mut self) -> Result<Account> {
        replayed!(self, "account", "", self.inner.account())
    }
    fn positions(&mut self) -> Result<Vec<Position>> {
        replayed!(self, "positions", "", self.inner.positions())
    }
    fn quote(&mut self, symbol: &str) -> Result<Quote> {
        replayed!(self, "quote", symbol, self.inner.quote(symbol))
    }
    fn place_order(&mut self, req: &OrderRequest) -> Result<Order> {
        match self.next_placement("place_order", &req.client_id) {
            Some(r) => r,
            None => self.inner.place_order(req),
        }
    }
    fn cancel_order(&mut self, id: &str) -> Result<Order> {
        replayed!(self, "cancel_order", id, self.inner.cancel_order(id))
    }
    fn order(&mut self, id: &str) -> Result<Order> {
        replayed!(self, "order", id, self.inner.order(id))
    }
    fn open_orders(&mut self) -> Result<Vec<Order>> {
        replayed!(self, "open_orders", "", self.inner.open_orders())
    }
    fn place_multileg(&mut self, req: &MultiLegRequest) -> Result<Order> {
        match self.next_placement("place_multileg", &req.client_id) {
            Some(r) => r,
            None => self.inner.place_multileg(req),
        }
    }
    fn find_by_client_id(&mut self, client_id: &str) -> Result<Option<Order>> {
        replayed!(self, "find_by_client_id", client_id, self.inner.find_by_client_id(client_id))
    }
    // Only used to fill a calendar, never by a strategy, so it is not part of the record.
    fn trading_hours(&mut self, now: i64, days_back: Option<u32>) -> Result<Filled> {
        self.inner.trading_hours(now, days_back)
    }
    fn option_expirations(&mut self, underlying: &str) -> Result<Vec<String>> {
        replayed!(self, "option_expirations", underlying, self.inner.option_expirations(underlying))
    }
    fn option_strikes(&mut self, underlying: &str, expiry: &str) -> Result<Vec<f64>> {
        replayed!(self, "option_strikes", &format!("{underlying} {expiry}"), self.inner.option_strikes(underlying, expiry))
    }
    // A chain is only shown to people, never used by a strategy, so it is not part of the record.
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
        self.inner.drain_notes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(id: &str) -> OrderRequest {
        OrderRequest { symbol: "X".into(), side: Side::Buy, qty: 1.0, kind: Kind::Market, tif: Tif::Day, client_id: id.into() }
    }

    fn paper() -> PaperBroker {
        let mut p = PaperBroker::new(1000.0, 0.0);
        p.set_price("X", 10.0);
        p
    }

    #[test]
    fn recorded_calls_replay_without_touching_the_broker_then_hand_over() {
        let log: Arc<Mutex<Vec<Call>>> = Arc::default();
        let l2 = log.clone();
        let sink: Sink = Arc::new(Mutex::new(move |c: &Call| l2.lock().unwrap().push(c.clone())));
        let mut rec = Recording::new(paper(), sink);
        rec.quote("X").unwrap();
        let first = rec.place_order(&req("a")).unwrap();
        assert!(rec.place_order(&OrderRequest { qty: -1.0, ..req("bad") }).is_err());
        let calls = log.lock().unwrap().clone();
        assert_eq!(calls.len(), 3);

        // a fresh broker that has never seen the order: replay must not ask it
        let mut rep = Replay::new(paper(), calls);
        assert_eq!(rep.quote("X").unwrap().last, 10.0);
        assert_eq!(rep.place_order(&req("a")).unwrap(), first);
        assert!(rep.place_order(&OrderRequest { qty: -1.0, ..req("bad") }).is_err());
        assert_eq!(rep.remaining(), 0);
        assert!(rep.positions().unwrap().is_empty(), "the inner broker never saw the replayed order");
        assert_eq!(rep.place_order(&req("b")).unwrap().id, "P1");
    }

    #[test]
    fn a_closed_gate_never_sends_past_the_end_of_the_recording() {
        let log: Arc<Mutex<Vec<Call>>> = Arc::default();
        let l2 = log.clone();
        let sink: Sink = Arc::new(Mutex::new(move |c: &Call| l2.lock().unwrap().push(c.clone())));
        let mut rec = Recording::new(paper(), sink);
        rec.place_order(&req("a")).unwrap();
        // the crash lost the second order's call: the log only has the first
        let calls = log.lock().unwrap().clone();
        let gate = ReplayGate::closed();
        let mut rep = Replay::gated(paper(), calls, gate.clone());
        rep.place_order(&req("a")).unwrap();
        let e = rep.place_order(&req("b")).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Diverged);
        assert!(e.message.contains("nothing was sent"), "{e}");
        // reads still work: they change nothing
        assert!(rep.positions().unwrap().is_empty(), "the inner broker saw nothing");
        gate.open();
        assert_eq!(rep.place_order(&req("b")).unwrap().id, "P1");
    }

    #[test]
    fn a_closed_gate_finds_an_order_the_log_lost_instead_of_sending_it_again() {
        let log: Arc<Mutex<Vec<Call>>> = Arc::default();
        let l2 = log.clone();
        let sink: Sink = Arc::new(Mutex::new(move |c: &Call| l2.lock().unwrap().push(c.clone())));
        let mut broker = paper();
        let sent = broker.place_order(&req("a")).unwrap(); // reached the brokerage, never logged
        let gate = ReplayGate::closed();
        let mut rep = Replay::gated(Recording::new(broker, sink), vec![], gate.clone());
        assert_eq!(rep.place_order(&req("a")).unwrap(), sent);
        assert_eq!(rep.positions().unwrap()[0].qty, 1.0, "still one order's worth");
        // a later restart answers it from the log, without asking the brokerage
        let calls = log.lock().unwrap().clone();
        assert_eq!(calls[0].op, "find_by_client_id");
        let mut again = Replay::gated(paper(), calls, ReplayGate::closed());
        assert_eq!(again.place_order(&req("a")).unwrap(), sent);
    }

    #[test]
    fn a_different_request_than_recorded_is_a_divergence() {
        let log: Arc<Mutex<Vec<Call>>> = Arc::default();
        let l2 = log.clone();
        let sink: Sink = Arc::new(Mutex::new(move |c: &Call| l2.lock().unwrap().push(c.clone())));
        let mut rec = Recording::new(paper(), sink);
        rec.place_order(&req("a")).unwrap();
        let mut rep = Replay::new(paper(), log.lock().unwrap().clone());
        let e = rep.place_order(&req("different")).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Diverged);
    }
}
