//! The network side: one JSON object per line (see `com::orders`), a thread per connection.

use crate::Service;
use com::orders::{Envelope, OrderRep, MAX_LINE};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

/// How often the reconciler wakes; each account decides how often it is really asked.
const RECONCILE_EVERY: Duration = Duration::from_millis(200);

/// The shortest token accepted.
pub const MIN_TOKEN: usize = 16;

/// Takes requests on `listener` until the program ends.
pub fn serve(service: Arc<Service>, listener: TcpListener, token: String) {
    let background = service.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(RECONCILE_EVERY);
        background.reconcile();
    });
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let (service, token) = (service.clone(), token.clone());
                std::thread::spawn(move || {
                    if let Err(e) = talk(&service, stream, &token) {
                        eprintln!("a connection ended: {e}");
                    }
                });
            }
            Err(e) => eprintln!("could not accept a connection: {e}"),
        }
    }
}

/// Compares without stopping at the first difference, so timing tells nothing about the token.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn talk(service: &Service, stream: TcpStream, token: &str) -> std::io::Result<()> {
    stream.set_nodelay(true)?;
    let mut out = stream.try_clone()?;
    let mut input = BufReader::new(stream);
    loop {
        let mut line = String::new();
        if (&mut input).take(MAX_LINE).read_line(&mut line)? == 0 {
            return Ok(());
        }
        let (reply, close) = match serde_json::from_str::<Envelope>(&line) {
            Ok(e) if same(&e.token, token) => (service.handle(e.req), false),
            Ok(_) => (OrderRep::Error { why: "the token is not the order server's".into() }, true),
            Err(_) => (OrderRep::Error { why: "not a request".into() }, true),
        };
        let mut text = serde_json::to_vec(&reply)?;
        text.push(b'\n');
        out.write_all(&text)?;
        if close {
            return Ok(());
        }
    }
}
