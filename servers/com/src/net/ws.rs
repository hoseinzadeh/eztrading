use crate::status::Status;
use crossbeam_channel::{unbounded, Receiver, RecvTimeoutError, Sender};
use serde::Deserialize;
use std::net::SocketAddr;
use std::sync::atomic::AtomicI32;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        Arc,
    },
    time::Duration,
};
use warp::Filter;

/// A web socket server interface
///
/// This is going to be used by clients to connect to the server
/// (particularly [`DataSrv`]), and receive real-time data.
pub trait WebSocketServer<RecvFn, InitFn, ClosedFn> {
    type Packet: Send + Clone + 'static;
    type Params: Send + Sync + for<'de> Deserialize<'de> + 'static;

    fn is_open(&self) -> &Arc<AtomicBool>;

    fn run(
        &mut self,
        _cert: &str,
        _key: &str,
        addr: impl Into<SocketAddr>,
        recv: Arc<RecvFn>,
        init: Arc<InitFn>,
        closed: Arc<ClosedFn>,
        id: Arc<AtomicI32>,
    ) -> Result<(), Status>
    where
        Self: Sized,
        InitFn:
            Fn(&Self::Params, Sender<Self::Packet>) -> Result<(), Status> + Sync + Send + 'static,
        RecvFn: Fn(Self::Packet) -> String + Sync + Send + 'static,
        ClosedFn: Fn(i32) + Sync + Send + 'static,
    {
        use futures::{SinkExt, StreamExt};
        use warp::ws::WebSocket;

        async fn handle_client<Data, Recv, Closed>(
            id: Arc<AtomicI32>,
            ws: WebSocket,
            rx: Receiver<Data>,
            is_working: Arc<AtomicBool>,
            recv: Arc<Recv>,
            closed: Arc<Closed>,
        ) where
            Recv: Fn(Data) -> String,
            Closed: Fn(i32),
        {
            let (mut sink, _stream) = ws.split();
            let my_id = id.fetch_add(1, Relaxed);
            while is_working.load(Relaxed) {
                match rx.recv_timeout(Duration::from_secs(5)) {
                    Ok(val) => {
                        let msg = warp::ws::Message::text(recv(val));
                        match sink.send(msg).await {
                            Ok(_) => (),
                            Err(e) => {
                                eprintln!("websocket send error: {e}");
                                break;
                            }
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => (),
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            if let Err(e) = sink.close().await {
                eprintln!("{e}")
            }
            closed(my_id);
            eprintln!("websocket: ConnectionClosed");
        }

        let is_working = self.is_open().clone();
        is_working.store(true, Relaxed);
        let _addr: SocketAddr = addr.into();

        let _routes = warp::path("price")
            .and(warp::query::<Self::Params>())
            .and(warp::ws())
            .map(move |params: Self::Params, ws: warp::ws::Ws| {
                let is_working = is_working.clone();
                let init = init.clone();
                let recv = recv.clone();
                let closed = closed.clone();
                let id = id.clone();
                let (tx, rx) = unbounded();
                ws.on_upgrade(move |ws| match init(&params, tx) {
                    Ok(_) => handle_client(id, ws, rx, is_working, recv, closed),
                    Err(e) => {
                        panic!("{e}");
                    }
                })
            });

        // let (num_tokio_worker_threads, max_tokio_blocking_threads) = (3000, 512); // 512 is tokio's current default
        // let rt = convert!(tokio::runtime::Builder::new_multi_thread()
        //     .enable_all()
        //     .thread_stack_size(1024 * 1024)
        //     .worker_threads(num_tokio_worker_threads)
        //     .max_blocking_threads(max_tokio_blocking_threads)
        //     .build())?;

        // let cert = cert.to_owned();
        // let key = key.to_owned();
        // thread::spawn(move || {
        //     rt.block_on({
        //         warp::serve(warp::get().and(routes))
        //             // .tls()
        //             // .cert_path(cert)
        //             // .key_path(key)
        //             .run(addr)
        //     });
        //     std::mem::forget(rt);
        // });
        Ok(())
    }
}
