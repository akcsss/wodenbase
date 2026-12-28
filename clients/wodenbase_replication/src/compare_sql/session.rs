use super::*;
use std::sync::{atomic::AtomicU8, mpsc, Arc};
use std::thread;

pub struct Watch {
    end: Instant,
    stopped: Arc<AtomicU8>,
    kill: Arc<AtomicU8>,
}
impl Watch {
    pub fn new(l: &Limits) -> Result<Self> {
        let stopped = Arc::new(AtomicU8::new(0));
        let s = stopped.clone();
        ctrlc::set_handler(move || s.store(1, Ordering::Release))?;
        Ok(Self {
            end: Instant::now() + Duration::from_secs(l.max_duration_s as u64),
            stopped,
            kill: Arc::default(),
        })
    }
    pub fn check(&self) -> Result<()> {
        match self.stopped.load(Ordering::Acquire) {
            0 => ensure!(Instant::now() < self.end, "task deadline exceeded"),
            1 => bail!("cancelled"),
            _ => bail!("request deadline exceeded"),
        }
        Ok(())
    }
    pub fn kill_status(&self) -> &'static str {
        match self.kill.load(Ordering::Acquire) {
            1 => "requested",
            2 => "unconfirmed",
            _ => "not_requested",
        }
    }
}

pub fn sanitized(err: mysql::Error) -> anyhow::Error {
    match err {
        mysql::Error::MySqlError(e) => anyhow::anyhow!("server error {} ({})", e.code, e.state),
        mysql::Error::IoError(e) => anyhow::anyhow!("transport error ({:?})", e.kind()),
        _ => anyhow::anyhow!("driver, TLS or protocol error"),
    }
}

pub struct Session {
    conn: Conn,
    tx: Option<mpsc::SyncSender<Option<Instant>>>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Session {
    pub fn open(opts: &mysql::Opts, timeout: Duration, watch: &Watch) -> Result<Self> {
        watch.check()?;
        let timeout = timeout
            .min(watch.end.saturating_duration_since(Instant::now()))
            .max(Duration::from_millis(1));
        let builder = mysql::OptsBuilder::from_opts(opts.clone())
            .restricted_queries(true)
            .max_allowed_packet(Some(16 * 1024 * 1024))
            .tcp_connect_timeout(Some(timeout.min(Duration::from_secs(3))));
        let connect = |t| {
            Conn::new(builder.clone().read_timeout(Some(t)).write_timeout(Some(t)))
                .map_err(sanitized)
        };
        let conn = connect(timeout + Duration::from_millis(500))?;
        ensure!(
            opts.get_ssl_opts().is_none() || conn.is_secure(),
            "TLS required"
        );
        if opts.get_ssl_opts().is_none_or(|s| s.accept_invalid_certs()) {
            eprintln!("compare-sql: server identity not verified; use a trusted CA");
        }
        let id = conn.connection_id();
        let interrupt = conn.tcp_interrupt_handle()?;
        let mut control = connect(Duration::from_millis(750)).ok();
        let (tx, rx) = mpsc::sync_channel::<Option<Instant>>(0);
        let stop = watch.stopped.clone();
        let kill = watch.kill.clone();
        // One monitor per socket, never reused for another connection. A timed-out
        // session is terminal and cannot dispatch anything to a new connection ID.
        let worker = thread::spawn(move || {
            let mut deadline: Option<Instant> = None;
            loop {
                let wait = deadline.map_or(Duration::from_secs(1), |d| {
                    d.saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(10))
                });
                match rx.recv_timeout(wait) {
                    Ok(d) => deadline = d,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if deadline.is_some_and(|d| {
                            Instant::now() >= d || stop.load(Ordering::Acquire) != 0
                        }) {
                            let _ =
                                stop.compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire);
                            let sent = control
                                .as_mut()
                                .is_some_and(|c| c.query_drop(format!("KILL QUERY {id}")).is_ok());
                            kill.store(if sent { 1 } else { 2 }, Ordering::Release);
                            interrupt();
                            break;
                        }
                    }
                }
            }
        });
        Ok(Self {
            conn,
            tx: Some(tx),
            worker: Some(worker),
        })
    }
    pub fn timed<T>(
        &mut self,
        watch: &Watch,
        timeout: Duration,
        f: impl FnOnce(&mut Conn) -> Result<T>,
    ) -> Result<T> {
        watch.check()?;
        let end = (Instant::now() + timeout).min(watch.end);
        let tx = self.tx.as_ref().context("monitor unavailable")?;
        tx.send(Some(end)).context("monitor unavailable")?;
        watch.check()?;
        let r = f(&mut self.conn);
        let _ = tx.send(None);
        watch.check()?;
        ensure!(Instant::now() <= end, "request deadline exceeded");
        r
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
