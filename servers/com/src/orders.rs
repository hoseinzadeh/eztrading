//! How a job server talks to the order server (`ordersrv`): one JSON object per line over TCP,
//! each request carrying the shared token. The order server is the only program that holds
//! brokerage credentials; see docs/orders.md.

use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Mutex;
use std::time::Duration;

/// The longest line either side accepts.
pub const MAX_LINE: u64 = 1 << 20;

/// The order server's answer is waited for this long. It is longer than the server's own waits,
/// so a timeout means something is wrong.
const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum OrderReq {
    /// A job server takes charge of a bot. Every earlier holder of the bot is shut out from here
    /// on. `fresh`: a new bot (not one that is carrying on after a restart or an upgrade).
    Attach { run: u32, user: u32, connection: String, fresh: bool, holder: String },
    /// Place a market order. `seq` numbers the bot's orders: the same number is the same order,
    /// however often it is sent. Waits up to `wait_ms` for it to fill. `applied` is how much of
    /// the bot's earlier orders (shares, bought and sold added up) its account has: if more has
    /// filled than that, the bot decided on old holdings and the order is refused.
    Place { run: u32, epoch: u64, seq: u64, symbol: String, buy: bool, qty: f64, applied: f64, wait_ms: u64 },
    /// The bot's orders numbered `from_seq` and up, as they are now.
    Orders { run: u32, epoch: u64, from_seq: u64 },
    /// The bot is being stopped: cancel what is still working and shut its holder out.
    Detach { run: u32, epoch: u64 },
}

/// An order as the order server knows it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OrderView {
    pub seq: u64,
    pub symbol: String,
    pub buy: bool,
    pub qty: f64,
    pub filled: f64,
    /// The average price of what filled (0 while nothing has).
    pub price: f64,
    /// `sending`, `working`, `unknown` (the brokerage may or may not have it), `filled`,
    /// `canceled` or `rejected`.
    pub state: String,
    pub message: String,
}

impl OrderView {
    /// Nothing more will happen to it.
    pub fn done(&self) -> bool {
        matches!(self.state.as_str(), "filled" | "canceled" | "rejected")
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum OrderRep {
    Attached { epoch: u64, next_seq: u64, orders: Vec<OrderView> },
    Order { order: OrderView },
    Orders { orders: Vec<OrderView> },
    /// The order was not sent, and why. Nothing happened.
    Refused { why: String },
    /// Another job server has taken charge of this bot since: this one may not act for it.
    Stale,
    Error { why: String },
}

/// What is sent: the request and the token that proves the sender may send it.
#[derive(Serialize, Deserialize)]
pub struct Envelope {
    pub token: String,
    #[serde(flatten)]
    pub req: OrderReq,
}

/// A client with one connection, opened on demand and reopened after an error. Calls take turns.
pub struct OrderClient {
    addr: String,
    token: String,
    idle: Mutex<Vec<BufReader<TcpStream>>>,
}

impl OrderClient {
    pub fn new(addr: impl Into<String>, token: impl Into<String>) -> Self {
        Self { addr: addr.into(), token: token.into(), idle: Mutex::new(Vec::new()) }
    }

    pub fn addr(&self) -> &str {
        &self.addr
    }

    fn connect(&self) -> std::io::Result<BufReader<TcpStream>> {
        let addr = self.addr.to_socket_addrs()?.next().ok_or_else(|| std::io::Error::other("no such address"))?;
        let s = TcpStream::connect_timeout(&addr, TIMEOUT)?;
        s.set_read_timeout(Some(TIMEOUT))?;
        s.set_write_timeout(Some(TIMEOUT))?;
        s.set_nodelay(true)?;
        Ok(BufReader::new(s))
    }

    /// Sends one request. Never sends it twice: after an error the caller cannot tell whether
    /// the server got it, and asks with [`OrderReq::Orders`].
    pub fn call(&self, req: OrderReq) -> std::io::Result<OrderRep> {
        let mut line = serde_json::to_vec(&Envelope { token: self.token.clone(), req })?;
        line.push(b'\n');
        let idle = self.idle.lock().unwrap_or_else(|p| p.into_inner()).pop();
        // A kept connection the server has closed since (a restart) is noticed before sending.
        let mut conn = match idle.filter(still_open) {
            Some(c) => c,
            None => self.connect()?,
        };
        conn.get_mut().write_all(&line)?;
        let mut reply = String::new();
        if (&mut conn).take(MAX_LINE).read_line(&mut reply)? == 0 {
            return Err(std::io::Error::other("the order server closed the connection"));
        }
        let reply = serde_json::from_str(&reply)?;
        let mut idle = self.idle.lock().unwrap_or_else(|p| p.into_inner());
        if idle.len() < 8 {
            idle.push(conn);
        }
        Ok(reply)
    }
}

fn still_open(c: &BufReader<TcpStream>) -> bool {
    let s = c.get_ref();
    if s.set_nonblocking(true).is_err() {
        return false;
    }
    let open = matches!(s.peek(&mut [0u8]), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock);
    s.set_nonblocking(false).is_ok() && open
}
