//! HTTP server: `/api/interpreter`, `/api/status`, `/api/timestamp`.
//!
//! Queries run on blocking threads, each on its own LMDB read snapshot, and
//! stream their output through a spool (spool.rs), so a slow client does not
//! hold the query. A semaphore bounds concurrent queries; requests that
//! cannot get a slot in time get 504 like the C++ dispatcher.

use crate::exec::{RunOptions, run_script};
use crate::output::{COPYRIGHT, escape_xml};
use crate::ql::ast::OutFormat;
use crate::spool::{Budget, READ_CHUNK, Spool};
use crate::store::Db;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

pub struct ServerConfig {
    pub max_concurrent: usize,
    /// Upper bound for `[timeout:]`.
    pub max_timeout: Option<u32>,
    /// Upper bound for `[maxsize:]`.
    pub max_maxsize: Option<u64>,
    /// Upper bound for the sum of `[maxsize:]` over the running queries
    /// (the `--space` of the C++ dispatcher).
    pub max_space: Option<u64>,
    pub queue_timeout: Duration,
    pub max_query_len: usize,
    /// Bytes of answers that may wait on disk for slow clients, over all
    /// queries (spool.rs). 0: queries wait for their clients.
    pub spool_max: u64,
    /// Where those answers wait.
    pub spool_dir: std::path::PathBuf,
    /// A client that takes nothing for this long while data waits loses its answer.
    pub client_stall: Duration,
    /// Time a client has to read the rest of the answer after the query ended.
    pub client_max: Duration,
    /// Time past its `[timeout:]` that a query waits for its client when the
    /// spool budget is used up.
    pub client_grace: Duration,
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            max_concurrent: 2 * std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4),
            max_timeout: Some(1800),
            max_maxsize: Some(4 << 30),
            max_space: None,
            queue_timeout: Duration::from_secs(15),
            max_query_len: 1 << 20,
            spool_max: 4 << 30,
            spool_dir: std::env::temp_dir(),
            client_stall: Duration::from_secs(60),
            client_max: Duration::from_secs(1800),
            client_grace: Duration::from_secs(30),
        }
    }
}

/// Units of the space semaphore: MiB of `[maxsize:]`.
const SPACE_UNIT: u64 = 1 << 20;

struct AppState {
    db: Arc<Db>,
    slots: Arc<Semaphore>,
    /// Room for `[maxsize:]` of running queries, in `SPACE_UNIT`s.
    space: Option<(Arc<Semaphore>, u32)>,
    cfg: ServerConfig,
    started: Instant,
    served: AtomicU64,
    spooled: Arc<Budget>,
}

pub fn router(db: Arc<Db>, cfg: ServerConfig) -> Router {
    let space = cfg.max_space.map(|b| {
        let units = (b / SPACE_UNIT).clamp(1, u32::MAX as u64) as u32;
        (Arc::new(Semaphore::new(units as usize)), units)
    });
    let spooled = Budget::new(cfg.spool_max);
    let state = Arc::new(AppState {
        db,
        slots: Arc::new(Semaphore::new(cfg.max_concurrent)),
        space,
        cfg,
        started: Instant::now(),
        served: AtomicU64::new(0),
        spooled,
    });
    // Bodies are checked against max_query_len ourselves to return the C++ error page.
    let body_limit = 4 * state.cfg.max_query_len + 4096;
    Router::new()
        .route(
            "/api/interpreter",
            get(interpreter)
                .post(interpreter)
                .head(interpreter)
                .options(interpreter),
        )
        .layer(axum::extract::DefaultBodyLimit::max(body_limit))
        .route("/api/status", get(status))
        .route("/api/timestamp", get(timestamp))
        .with_state(state)
}

pub async fn serve(db: Arc<Db>, addr: &str, cfg: ServerConfig) -> anyhow::Result<()> {
    let app = router(db, cfg);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    eprintln!("listening on http://{}", listener.local_addr()?);
    // The response head and the next small write go out separately. With Nagle the second
    // waits for the ACK of the first, which a client on a reused connection delays by 40 ms.
    let listener = axum::serve::ListenerExt::tap_io(listener, |tcp: &mut tokio::net::TcpStream| {
        let _ = tcp.set_nodelay(true);
    });
    // On SIGTERM (docker stop) or Ctrl-C: stop accepting connections and let
    // running queries finish (within the stop grace period of the container).
    let shutdown = async {
        let term = async {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut s) => {
                    s.recv().await;
                }
                Err(_) => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term => {}
        }
        eprintln!("shutting down: waiting for running queries");
    };
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await?;
    Ok(())
}

fn cors(headers: &HeaderMap, resp: &mut Response) {
    let h = resp.headers_mut();
    if let Some(v) = headers.get("access-control-request-headers") {
        if !v.is_empty() {
            h.insert("access-control-allow-headers", v.clone());
        }
    }
    if headers.get(header::ORIGIN).is_some_and(|v| !v.is_empty()) {
        h.insert("access-control-allow-origin", HeaderValue::from_static("*"));
        h.insert("access-control-max-age", HeaderValue::from_static("600"));
    }
}

/// The C++ XHTML error page.
fn error_page(status: StatusCode, messages: &[String]) -> Response {
    let mut body = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Strict//EN\"\n    \"http://www.w3.org/TR/xhtml1/DTD/xhtml1-strict.dtd\">\n<html xmlns=\"http://www.w3.org/1999/xhtml\" xml:lang=\"en\" lang=\"en\">\n<head>\n  <meta http-equiv=\"content-type\" content=\"text/html; charset=utf-8\" lang=\"en\"/>\n  <title>OSM3S Response</title>\n</head>\n<body>\n\n",
    );
    body.push_str(&format!("<p>{COPYRIGHT}</p>\n"));
    for m in messages {
        let mut e = Vec::new();
        escape_xml(m, &mut e);
        body.push_str(&format!(
            "<p><strong style=\"color:#FF0000\">Error</strong>: {} </p>\n",
            String::from_utf8_lossy(&e)
        ));
    }
    body.push_str("\n</body>\n</html>\n");
    (
        status,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        body,
    )
        .into_response()
}

/// Writer that hands output chunks to the spool of the response. It waits for
/// the client only when the spool budget is used up, and not past its deadline.
struct ChannelWriter {
    spool: Arc<Spool>,
    buf: Vec<u8>,
    cancel: Arc<AtomicBool>,
    deadline: Instant,
    /// PBF: the head waits for the first output, so that a query that fails
    /// before gets an error page.
    ready: Option<(tokio::sync::oneshot::Sender<Ready>, &'static str)>,
}

impl Write for ChannelWriter {
    /// Small writes are gathered to pieces of 64 KiB. A large one is copied
    /// once, in chunks a slow client can take before it counts as stalled: a
    /// PBF block can have several MiB.
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        const PIECE: usize = 1 << 16;
        if data.len() >= PIECE / 2 {
            self.flush()?;
            data.chunks(READ_CHUNK)
                .try_for_each(|c| self.push(Bytes::copy_from_slice(c)))?;
            return Ok(data.len());
        }
        if self.buf.capacity() == 0 {
            self.buf.reserve_exact(PIECE + PIECE / 2);
        }
        self.buf.extend_from_slice(data);
        if self.buf.len() >= PIECE {
            self.flush()?;
        }
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = Bytes::from(std::mem::take(&mut self.buf));
        self.push(chunk)
    }
}

impl ChannelWriter {
    fn push(&mut self, chunk: Bytes) -> std::io::Result<()> {
        if let Some((ready, content_type)) = self.ready.take() {
            let _ = ready.send(Ready::Ok(content_type));
        }
        let Err(e) = self.spool.push(chunk, self.deadline) else {
            return Ok(());
        };
        // The rest of the answer is not written: the client must not take
        // what it has for all of it.
        self.spool.give_up(&e.to_string());
        self.cancel.store(true, Ordering::Relaxed);
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "client went away",
        ))
    }

    /// An error page if nothing was sent yet, else a transfer that breaks off.
    fn fail(&mut self, status: StatusCode, why: &str) {
        self.buf.clear();
        match self.ready.take() {
            Some((ready, _)) => {
                let _ = ready.send(Ready::Failed(status, why.to_string()));
            }
            None => self.spool.give_up(why),
        }
    }
}

impl Drop for ChannelWriter {
    fn drop(&mut self) {
        // Dropped by a panic of the query thread: the answer is cut.
        if std::thread::panicking() {
            self.fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "runtime error: the query failed",
            );
        }
        self.spool.finish();
    }
}

/// Replace `(bbox)` / `[bbox]` with the `bbox=w,s,e,n` request parameter.
fn substitute_bbox(q: &str, bbox: Option<&String>) -> String {
    let Some(b) = bbox else { return q.to_string() };
    let parts: Vec<&str> = b.split(',').collect();
    if parts.len() != 4 {
        return q.to_string();
    }
    let (w, s, e, n) = (parts[0], parts[1], parts[2], parts[3]);
    q.replace("(bbox)", &format!("({s},{w},{n},{e})"))
        .replace("[bbox]", &format!("[bbox:{s},{w},{n},{e}]"))
}

/// Request parameters like the C++ CGI: the query string wins, except for
/// a POST with a body (C++ reads the query string of GET, HEAD and OPTIONS
/// only); otherwise a form-encoded body, or the raw body when it does not have a
/// `data` field.
fn request_params(
    method: &Method,
    query_string: Option<&str>,
    body: &[u8],
) -> HashMap<String, String> {
    if let Some(q) =
        query_string.filter(|q| !q.is_empty() && (*method != Method::POST || body.is_empty()))
    {
        return form_urlencoded::parse(q.as_bytes()).into_owned().collect();
    }
    let mut params: HashMap<String, String> = form_urlencoded::parse(body).into_owned().collect();
    if params.get("data").is_none_or(|d| d.is_empty()) && !body.is_empty() {
        params.insert("data".into(), String::from_utf8_lossy(body).into_owned());
    }
    params
}

async fn interpreter(
    State(st): State<Arc<AppState>>,
    method: Method,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Bytes,
) -> Response {
    let params = request_params(&method, uri.query(), &body);
    let mut query = params.get("data").cloned().unwrap_or_default();
    if method == Method::OPTIONS && query.is_empty() {
        query = "out;".into();
    }
    // The C++ CGI layer hands an absent query on as a line break.
    if query.is_empty() {
        query.push('\n');
    }
    query = substitute_bbox(&query, params.get("bbox"));
    let mut resp = run_request(st, method.clone(), query, params.get("jsonp").cloned()).await;
    cors(&headers, &mut resp);
    if method == Method::OPTIONS {
        resp.headers_mut().insert(
            "access-control-allow-methods",
            HeaderValue::from_static("GET, POST, OPTIONS"),
        );
    }
    resp
}

fn busy_page() -> Response {
    error_page(
        StatusCode::GATEWAY_TIMEOUT,
        &["runtime error: open64: 0 Success /osm3s_osm_base Dispatcher_Client::request_read_and_idx::timeout. The server is probably too busy to handle your request.".into()],
    )
}

async fn run_request(
    st: Arc<AppState>,
    method: Method,
    query: String,
    jsonp: Option<String>,
) -> Response {
    if let Some(error) = invalid_request(&st.cfg, &query, jsonp.as_deref()) {
        return error;
    }
    // Parsing and execution both run on blocking threads behind a slot, so
    // hostile queries cannot stall the async workers.
    let permit =
        match tokio::time::timeout(st.cfg.queue_timeout, st.slots.clone().acquire_owned()).await {
            Ok(Ok(p)) => p,
            _ => return busy_page(),
        };
    let head_only = method == Method::HEAD || method == Method::OPTIONS;
    let queue_deadline = tokio::time::Instant::now() + st.cfg.queue_timeout;
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Ready>();
    let spool = Spool::new(st.spooled.clone(), st.cfg.spool_dir.clone());
    let stream = RxStream {
        spool,
        cancel: Arc::new(AtomicBool::new(false)),
    };
    let job = QueryJob {
        st: st.clone(),
        head_only,
        queue_deadline,
        spool: stream.spool.clone(),
        cancel: stream.cancel.clone(),
    };
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        job.run(query, jsonp, ready_tx);
    });
    // Dropping the stream before the answer starts cancels the query.
    match ready_rx.await {
        Ok(Ready::Ok(content_type)) => {
            if head_only {
                return ([(header::CONTENT_TYPE, content_type)], Body::empty()).into_response();
            }
            tokio::spawn(Spool::watch(
                Arc::downgrade(&stream.spool),
                st.cfg.client_stall,
                st.cfg.client_max,
            ));
            (
                [(header::CONTENT_TYPE, content_type)],
                Body::from_stream(stream),
            )
                .into_response()
        }
        // C++ answers HEAD/OPTIONS with headers only, even for bad queries.
        Ok(Ready::Error(_)) if head_only => (
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            Body::empty(),
        )
            .into_response(),
        Ok(Ready::Error(msg)) => error_page(
            StatusCode::BAD_REQUEST,
            &msg.lines().map(String::from).collect::<Vec<_>>(),
        ),
        Ok(Ready::Failed(status, msg)) => error_page(status, &[msg]),
        Ok(Ready::Busy) | Err(_) => busy_page(),
    }
}

fn invalid_request(cfg: &ServerConfig, query: &str, jsonp: Option<&str>) -> Option<Response> {
    if query.len() > cfg.max_query_len {
        return Some(error_page(
            StatusCode::BAD_REQUEST,
            &[format!(
                "encoding error: Input Input too long (length: {}). The maximum query length is {} MB.",
                query.len(),
                cfg.max_query_len >> 20
            )],
        ));
    }
    if let Some(j) = &jsonp {
        if !j
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        {
            return Some(error_page(StatusCode::BAD_REQUEST, &["encoding error: Parameter \"jsonp\" must contain only letters, digits, or the underscore.".into()]));
        }
    }
    None
}

struct QueryJob {
    st: Arc<AppState>,
    head_only: bool,
    queue_deadline: tokio::time::Instant,
    spool: Arc<Spool>,
    cancel: Arc<AtomicBool>,
}

impl QueryJob {
    fn run(
        self,
        query: String,
        jsonp: Option<String>,
        ready_tx: tokio::sync::oneshot::Sender<Ready>,
    ) {
        let script = match crate::ql::parse(&query) {
            Ok(s) => s,
            Err(e) => {
                let _ = ready_tx.send(Ready::Error(e.to_string()));
                return;
            }
        };
        let _space = match self.reserve_space(script.settings.maxsize) {
            Ok(permit) => permit,
            Err(e) => {
                let _ = ready_tx.send(e);
                return;
            }
        };
        let content_type = content_type(&script.settings.out);
        let pbf = script.settings.out == OutFormat::Pbf;
        let ready = if pbf && !self.head_only {
            Some((ready_tx, content_type))
        } else {
            if ready_tx.send(Ready::Ok(content_type)).is_err() || self.head_only {
                return;
            }
            None
        };
        self.st.served.fetch_add(1, Ordering::Relaxed);
        let timeout = self
            .st
            .cfg
            .max_timeout
            .unwrap_or(u32::MAX)
            .min(script.settings.timeout);
        let w = ChannelWriter {
            spool: self.spool,
            buf: Vec::new(),
            cancel: self.cancel.clone(),
            deadline: Instant::now()
                + Duration::from_secs(timeout as u64)
                + self.st.cfg.client_grace,
            ready,
        };
        let opts = RunOptions {
            max_timeout: self.st.cfg.max_timeout,
            max_maxsize: self.st.cfg.max_maxsize,
            cancel: Some(self.cancel),
            cli: false,
        };
        write_answer(&self.st.db, script, w, &opts, jsonp);
    }

    fn reserve_space(
        &self,
        maxsize: Option<u64>,
    ) -> Result<Option<tokio::sync::OwnedSemaphorePermit>, Ready> {
        let (Some((sem, total)), false) = (&self.st.space, self.head_only) else {
            return Ok(None);
        };
        let requested = maxsize.unwrap_or(512 << 20);
        let maxsize = self
            .st
            .cfg
            .max_maxsize
            .map_or(requested, |m| requested.min(m));
        let units = maxsize.div_ceil(SPACE_UNIT).clamp(1, *total as u64) as u32;
        match tokio::runtime::Handle::current().block_on(tokio::time::timeout_at(
            self.queue_deadline,
            sem.clone().acquire_many_owned(units),
        )) {
            Ok(Ok(permit)) => Ok(Some(permit)),
            _ => Err(Ready::Busy),
        }
    }
}

fn content_type(format: &OutFormat) -> &'static str {
    match format {
        OutFormat::Xml => "application/osm3s+xml",
        OutFormat::Json => "application/json",
        OutFormat::Csv(_) => "text/csv",
        OutFormat::Pbf => crate::output::pbf::CONTENT_TYPE,
    }
}

fn write_answer(
    db: &Db,
    script: crate::ql::ast::Script,
    mut w: ChannelWriter,
    opts: &RunOptions,
    jsonp: Option<String>,
) {
    let pbf = script.settings.out == OutFormat::Pbf;
    let jsonp = jsonp.filter(|j| !j.is_empty() && matches!(script.settings.out, OutFormat::Json));
    if let Some(j) = &jsonp {
        let _ = w.write_all(format!("{j}(").as_bytes());
    }
    let snap = match db.snapshot() {
        Ok(s) => s,
        Err(e) if pbf => {
            return w.fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("runtime error: {e}"),
            );
        }
        Err(e) => {
            let _ = w.write_all(format!("runtime error: {e}").as_bytes());
            let _ = w.flush();
            return;
        }
    };
    let result = run_script(&snap, script, w, opts, jsonp.is_some());
    let mut w = match result {
        Ok(p) => p.w,
        // not 504: clients repeat the query after a 504
        Err((Some(mut p), e)) if pbf => {
            return p.w.fail(StatusCode::BAD_REQUEST, &e.to_string());
        }
        Err((Some(p), _)) => p.w,
        Err((None, _)) => return,
    };
    let _ = w.flush();
}

/// What the query thread reports before it streams output.
enum Ready {
    /// The query runs; its output has this content type.
    Ok(&'static str),
    /// The query failed before its first output (PBF).
    Failed(StatusCode, String),
    /// The query could not be parsed.
    Error(String),
    /// No room for the query's maxsize in time.
    Busy,
}

/// Stream of body chunks produced by the query thread. Dropping it (the
/// client went away) cancels the query and frees its spool.
struct RxStream {
    spool: Arc<Spool>,
    cancel: Arc<AtomicBool>,
}

impl futures_core::Stream for RxStream {
    type Item = Result<Bytes, std::io::Error>;
    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.spool.poll_take(cx)
    }
}

impl Drop for RxStream {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.spool.close();
    }
}

async fn status(State(st): State<Arc<AppState>>) -> Response {
    let free = st.slots.available_permits();
    let snap_ts = st
        .db
        .snapshot()
        .ok()
        .and_then(|s| s.info("osm_base").ok().flatten())
        .unwrap_or_default();
    let body = format!(
        "Connected as: 0\nCurrent time: {}\nData timestamp: {}\nRate limit: 0\n{} slots available now.\nQueries served: {}\nUptime: {} seconds\n",
        crate::model::format_timestamp(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0)
        ),
        snap_ts,
        free,
        st.served.load(Ordering::Relaxed),
        st.started.elapsed().as_secs()
    );
    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], body).into_response()
}

async fn timestamp(State(st): State<Arc<AppState>>) -> Response {
    let ts = st
        .db
        .snapshot()
        .ok()
        .and_then(|s| s.info("osm_base").ok().flatten())
        .unwrap_or_default();
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        format!("{ts}\n"),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::{Context, Poll, Waker};

    #[test]
    fn large_write_reaches_the_client_in_small_chunks() {
        let spool = Spool::new(Budget::new(1 << 30), std::env::temp_dir());
        let mut w = ChannelWriter {
            spool: spool.clone(),
            buf: Vec::new(),
            cancel: Arc::new(AtomicBool::new(false)),
            deadline: Instant::now() + Duration::from_secs(5),
            ready: None,
        };
        let data: Vec<u8> = (0..3_000_001u32)
            .map(|i| (i.wrapping_mul(i) >> 7) as u8)
            .collect();
        w.write_all(&data).unwrap();
        drop(w);
        let (mut got, mut largest) = (Vec::new(), 0);
        let mut cx = Context::from_waker(Waker::noop());
        while let Poll::Ready(Some(chunk)) = spool.poll_take(&mut cx) {
            let chunk = chunk.unwrap();
            largest = largest.max(chunk.len());
            got.extend_from_slice(&chunk);
        }
        assert!(got == data);
        assert!(largest <= READ_CHUNK, "a chunk of {largest} bytes");
    }

    /// A query thread that panics while it writes must not leave an answer
    /// that ends as a complete one.
    #[test]
    fn panic_of_the_query_thread_fails_the_answer() {
        let spool = Spool::new(Budget::new(1 << 20), std::env::temp_dir());
        let s2 = spool.clone();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let mut w = ChannelWriter {
                spool: s2,
                buf: Vec::new(),
                cancel: Arc::new(AtomicBool::new(false)),
                deadline: Instant::now() + Duration::from_secs(5),
                ready: None,
            };
            w.write_all(b"<osm>").unwrap();
            w.flush().unwrap();
            panic!("a panic of the query thread, for the test");
        }));
        assert!(r.is_err());
        let mut cx = Context::from_waker(Waker::noop());
        let mut regular_end = false;
        loop {
            match spool.poll_take(&mut cx) {
                Poll::Ready(Some(Ok(_))) => {}
                Poll::Ready(Some(Err(_))) => break,
                Poll::Ready(None) => {
                    regular_end = true;
                    break;
                }
                Poll::Pending => panic!("the answer neither ends nor fails"),
            }
        }
        assert!(!regular_end, "the cut answer ends like a complete one");
    }
}
