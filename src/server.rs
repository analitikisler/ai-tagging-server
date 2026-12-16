//! HTTP front end, the worker pool that owns the JavaScript runtimes, and the
//! transport that sends tags' outgoing requests.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderName, HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::future::join_all;
use tokio::sync::oneshot;

use crate::admin::{self, Admin};
use crate::container_file::ContainerFile;
use crate::eventlog::without_queries;
use crate::google::GoogleAuth;
use crate::integrations::Integrations;
use crate::metrics::METRICS;
use crate::request::{IncomingRequest, from_proxy, from_proxy_for, same};
use crate::sandbox::{Engine, Outgoing, RunResult, SendResult, Transport};
use crate::tenants::{Resolved, Tenants};
use crate::traces::{self, Outcome};

const MAX_BODY: usize = 1024 * 1024;
/// Most of a tracking hit's body: a batch of GA4 events. Google's own
/// Measurement Protocol stops at 130 kB; every tag reads the request, so a
/// larger body costs each of them its size.
const MAX_COLLECT_BODY: usize = 256 * 1024;

/// The largest body read for a path: hits (`/g/collect` and the like) get
/// less than webhooks, such as a Shopify order.
fn body_limit(path: &str) -> usize {
    if path.ends_with("/collect") {
        MAX_COLLECT_BODY
    } else {
        MAX_BODY
    }
}

/// The only address requests carrying the server's Google token may go to.
const BIGQUERY_API: &str = "https://bigquery.googleapis.com/";

/// A hit for a worker, with the place it holds in its site's share of the
/// workers: the place travels with the job and is given back when the job
/// is done, whether or not anyone still waits for the answer.
type Job = (
    IncomingRequest,
    Resolved,
    oneshot::Sender<RunResult>,
    Option<tokio::sync::OwnedSemaphorePermit>,
);

/// Runtimes a worker keeps compiled at once; the least recently used is
/// dropped past this.
const ENGINES_PER_WORKER: usize = 16;

/// Fixed set of threads, each with its own QuickJS runtime.
pub struct Pool {
    tx: SyncSender<Job>,
}

impl Pool {
    /// One worker whose sends go nowhere, for tests that need an admin.
    #[cfg(test)]
    pub fn for_tests() -> Arc<Self> {
        Arc::new(Pool::new(1, 8, |t: &Resolved| {
            Engine::new(
                t.container.clone(),
                t.storage.clone(),
                Arc::new(crate::replay::Dry),
                Duration::from_millis(500),
                32 * 1024 * 1024,
            )
            .expect("javascript runtime")
        }))
    }

    pub fn new<F>(workers: usize, queue: usize, make_engine: F) -> Self
    where
        F: Fn(&Resolved) -> Engine + Send + Sync + 'static,
    {
        let (tx, rx) = sync_channel::<Job>(queue);
        let rx: Arc<Mutex<Receiver<Job>>> = Arc::new(Mutex::new(rx));
        let make_engine = Arc::new(make_engine);
        for i in 0..workers {
            let rx = rx.clone();
            let make_engine = make_engine.clone();
            std::thread::Builder::new()
                .name(format!("js-{i}"))
                .spawn(move || {
                    // One runtime per tenant, rebuilt when the tenant's settings change.
                    let mut engines: Vec<((String, u64), Engine)> = Vec::new();
                    loop {
                        let job = rx.lock().expect("job queue poisoned").recv();
                        let Ok((req, tenant, reply, _place)) = job else { break };
                        let key = (tenant.id.clone(), tenant.generation);
                        let at = match engines.iter().position(|(k, _)| *k == key) {
                            // Used last, so dropped last.
                            Some(at) => {
                                let used = engines.remove(at);
                                engines.push(used);
                                engines.len() - 1
                            }
                            None => {
                                engines.retain(|((id, _), _)| *id != tenant.id);
                                if engines.len() >= ENGINES_PER_WORKER {
                                    engines.remove(0);
                                }
                                engines.push((key, make_engine(&tenant)));
                                engines.len() - 1
                            }
                        };
                        // A panic inside a run must not take the thread
                        // with it: the pool would shrink for good.
                        let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            engines[at].1.run(req)
                        }));
                        match run {
                            Ok(result) => {
                                let _ = reply.send(result);
                            }
                            Err(_) => {
                                tracing::error!(
                                    "worker js-{i}: a run panicked; the hit is refused and the runtime replaced"
                                );
                                // The runtime stopped half-way through a run:
                                // it is left alone rather than torn down, and
                                // the next hit builds a new one. Dropping
                                // `reply` answers this hit.
                                std::mem::forget(engines.remove(at));
                            }
                        }
                    }
                })
                .expect("spawn worker");
        }
        Pool { tx }
    }

    /// None when the queue is full or the workers are gone. `place` is the
    /// hit's place in its site's share, held until a worker has run it.
    pub async fn run(
        &self,
        req: IncomingRequest,
        tenant: Resolved,
        place: Option<tokio::sync::OwnedSemaphorePermit>,
    ) -> Option<RunResult> {
        let (reply, rx) = oneshot::channel();
        match self.tx.try_send((req, tenant, reply, place)) {
            Ok(()) => rx.await.ok(),
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => None,
        }
    }
}

/// Resolves names like the system resolver but fails when any address is
/// private or internal. Checking at connect time means a DNS answer that
/// changes after an earlier lookup can't reach internal hosts.
pub(crate) struct PublicOnlyResolver;

impl reqwest::dns::Resolve for PublicOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if addrs.is_empty() || addrs.iter().any(|a| is_private(a.ip())) {
                return Err("destination is private or internal".into());
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Sends over HTTPS, refusing private and internal destinations unless
/// `allow_private` is set. Redirects aren't followed, so a public URL can't
/// bounce a request to an internal one.
pub struct HttpTransport {
    client: reqwest::Client,
    handle: tokio::runtime::Handle,
    allow_private: bool,
    /// Extra attempts after a connection failure or a 502, 503 or 504.
    retries: u32,
    /// Adds a token to BigQuery inserts, when credentials are configured.
    google: Option<Arc<GoogleAuth>>,
}

impl HttpTransport {
    pub fn new(handle: tokio::runtime::Handle, allow_private: bool, retries: u32) -> Self {
        let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        if !allow_private {
            // A proxy from HTTP(S)_PROXY would resolve the destination itself,
            // out of the resolver's sight.
            builder = builder
                .dns_resolver(Arc::new(PublicOnlyResolver))
                .no_proxy();
        }
        let client = builder.build().expect("http client");
        HttpTransport {
            client,
            handle,
            allow_private,
            retries,
            google: None,
        }
    }

    pub fn with_google(mut self, google: Option<Arc<GoogleAuth>>) -> Self {
        self.google = google;
        self
    }

    /// Sends once, then again after a short pause while the failure looks
    /// transient: the connection never opened, or a gateway answered 502, 503
    /// or 504. Timeouts are not retried, since the vendor may already have the
    /// hit, and all attempts together stay within the request's timeout.
    async fn send_one(&self, o: Outgoing) -> Result<SendResult, String> {
        let started = Instant::now();
        let mut attempt = 0;
        loop {
            let mut this = o.clone();
            this.timeout = o.timeout.saturating_sub(started.elapsed());
            let (result, transient) = self.attempt(this).await;
            let pause = Duration::from_millis(50 << attempt);
            if !transient || attempt >= self.retries || started.elapsed() + pause >= o.timeout {
                return result;
            }
            attempt += 1;
            METRICS.send_retries.fetch_add(1, Relaxed);
            tokio::time::sleep(pause).await;
        }
    }

    /// One try; the flag says whether a retry could help.
    async fn attempt(&self, o: Outgoing) -> (Result<SendResult, String>, bool) {
        let mut transient = false;
        let r = self.try_once(o, &mut transient).await;
        (r, transient)
    }

    async fn try_once(&self, o: Outgoing, transient: &mut bool) -> Result<SendResult, String> {
        let url = reqwest::Url::parse(&o.url).map_err(|e| e.to_string())?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err("unsupported scheme".into());
        }
        // Names are checked by the resolver; IP literals never reach it.
        if !self.allow_private {
            let host = url.host_str().ok_or("missing host")?;
            let ip = host.trim_matches(['[', ']']).parse::<IpAddr>().ok();
            if ip.is_some_and(is_private) {
                return Err("destination is private or internal".into());
            }
        }
        let method = reqwest::Method::from_bytes(o.method.as_bytes()).map_err(|e| e.to_string())?;
        let mut rb = self
            .client
            .request(method, url)
            .timeout(o.timeout.max(Duration::from_millis(1)));
        for (k, v) in &o.headers {
            rb = rb.header(k.as_str(), v.as_str());
        }
        if o.google_auth {
            if !o.url.starts_with(BIGQUERY_API) {
                return Err("Google credentials only go to BigQuery".into());
            }
            let auth = self
                .google
                .as_ref()
                .ok_or("no Google credentials: see GOOGLE_AUTH")?;
            let token = tokio::time::timeout(o.timeout, auth.token())
                .await
                .map_err(|_| "timed_out".to_string())??;
            rb = rb.bearer_auth(token);
        }
        if !o.body.is_empty() {
            rb = rb.body(o.body);
        } else if !o.method.eq_ignore_ascii_case("GET") && !o.method.eq_ignore_ascii_case("HEAD") {
            // Without a body hyper sends no Content-Length, and some endpoints
            // (Google's /g/collect among them) answer 411 Length Required.
            rb = rb.header("content-length", "0");
        }
        let res = rb.send().await.map_err(|e| {
            if e.is_timeout() {
                return "timed_out".into();
            }
            // reqwest names the whole address, and its query carries the
            // visitor's IP and user data: keep that out of every record.
            // The resolver's refusal sits a few levels down the error chain.
            let mut msg = without_queries(&e.to_string());
            let mut source = std::error::Error::source(&e);
            while let Some(s) = source {
                msg = format!("{msg}: {s}");
                source = s.source();
            }
            *transient = e.is_connect() && !msg.contains("private or internal");
            msg
        })?;
        let status = res.status().as_u16();
        *transient = matches!(status, 502..=504);
        let headers = res
            .headers()
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or_default().to_string()))
            .collect();
        let body = res.text().await.unwrap_or_default();
        Ok(SendResult {
            status,
            headers,
            body,
        })
    }
}

impl Transport for HttpTransport {
    fn send_all(&self, requests: Vec<Outgoing>) -> Vec<Result<SendResult, String>> {
        self.handle
            .block_on(join_all(requests.into_iter().map(|o| self.send_one(o))))
    }
}

pub fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || o[0] == 0
                || o[0] >= 240 // reserved
                || (o[0] == 100 && (o[1] & 0xc0) == 64) // carrier-grade NAT
                || (o[0] == 192 && o[1] == 0 && o[2] == 0) // IETF protocol assignments
                || (o[0] == 198 && (o[1] & 0xfe) == 18) // benchmarking
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4() {
                return is_private(IpAddr::V4(v4));
            }
            let s = v6.segments();
            let embedded = |hi: u16, lo: u16| {
                let [a, b] = hi.to_be_bytes();
                let [c, d] = lo.to_be_bytes();
                is_private(IpAddr::V4(std::net::Ipv4Addr::new(a, b, c, d)))
            };
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00 // unique local
                || (s[0] & 0xffc0) == 0xfe80 // link local
                // NAT64 (64:ff9b::/96) and 6to4 (2002::/16) carry an IPv4 address.
                || (s[0] == 0x64 && s[1] == 0xff9b && s[2..6] == [0; 4] && embedded(s[6], s[7]))
                || (s[0] == 0x2002 && embedded(s[1], s[2]))
        }
    }
}

/// Who the server runs hits for.
#[derive(Clone)]
pub enum Target {
    /// One container for every host (the default), from `CONTAINER_FILE` or
    /// built in.
    Single(Arc<ContainerFile>),
    /// A tenant per hostname.
    Multi(Arc<Tenants>),
    /// One container for every host, with ad-platform tags the admin page
    /// turns on and off.
    Integrated(Arc<Integrations>),
}

#[derive(Clone)]
pub struct App {
    pub pool: Arc<Pool>,
    pub target: Target,
    /// The management page and API, when an admin token is configured.
    pub admin: Option<Admin>,
    /// Debug output is off unless a token is configured.
    pub debug_token: Option<String>,
    /// When set, only requests from the edge proxy (carrying this secret) are served.
    pub proxy_secret: Option<String>,
    /// The header a proxy in front of the server puts the visitor's IP in
    /// (`CLIENT_IP_HEADER`). Without it, and without the edge proxy's
    /// secret, the IP is the connection's.
    pub client_ip_header: Option<String>,
    /// Counts per quarter hour for the alerts, with the admin console on.
    pub counts: Option<Arc<crate::counts::Recorder>>,
    /// Names the server in a header on every tracking response, so
    /// debuggers can tell which server container a site runs.
    pub identify: bool,
}

/// The header that names the server on tracking responses (`SERVER_HEADER`).
pub const SERVER_HEADER: (&str, &str) = ("x-tagging-server", "ai-tagging-server");

/// The cookie that keeps a browser on the draft while it previews.
pub const PREVIEW_COOKIE: &str = "_sst_check";
/// How long a preview session lasts.
pub(crate) const PREVIEW_MS: u64 = 4 * 3_600_000;

/// The preview session a request belongs to, by the code on the page's
/// address (`sst_check=<code>` in the hit's `dl`) or the preview cookie,
/// and whether its sends are dry. Only a live check started as a preview,
/// and not older than 4 hours, counts. The address comes first, so a new
/// code isn't hidden by the cookie an earlier preview left; a code whose
/// session is gone or too old gives way to the next one.
fn preview_of(a: &Admin, req: &IncomingRequest) -> Option<(String, bool)> {
    // Only a draft can be previewed. Anyone can put a code on a hit, so
    // looking one up reads nothing: the sessions are kept in memory.
    let drafts = a.drafts.as_ref()?;
    let code_after = |text: &str, marker: &str| -> Option<String> {
        let at = text.find(marker)? + marker.len();
        let code: String = text[at..].chars().take(8).collect();
        (code.len() == 8 && code.chars().all(|c| c.is_ascii_hexdigit())).then_some(code)
    };
    let codes = [
        code_after(&req.query, "sst_check%3D"),
        code_after(&req.body, "sst_check%3D"),
        req.header("cookie")
            .and_then(|c| code_after(c, &format!("{PREVIEW_COOKIE}="))),
    ];
    for code in codes.into_iter().flatten() {
        let Some(s) = drafts.session(&code) else {
            continue;
        };
        if s.since + PREVIEW_MS <= crate::state::now_ms() {
            continue;
        }
        // A live check that isn't a preview runs the live container.
        return s.preview.then_some((code, !s.send));
    }
    None
}

/// Counts a hit as in flight until it is dropped, also when the client
/// goes away and the handler is dropped mid-run.
struct InFlight;

impl InFlight {
    fn start() -> Self {
        METRICS.in_flight.fetch_add(1, Relaxed);
        InFlight
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        METRICS.in_flight.fetch_sub(1, Relaxed);
    }
}

pub fn router(app: App) -> Router {
    let admin = app.admin.clone();
    let mut router = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/system", get(system))
        .fallback(handle)
        .with_state(app);
    // The admin routes answer on any host and skip the proxy secret: they have
    // their own token, and the edge proxy only forwards the tracking path.
    if let Some(admin) = admin {
        router = router.merge(admin::router(admin));
    }
    router
}

/// Counters as JSON. Needs the debug token (and the proxy secret, when one is
/// set); without a configured token the route doesn't exist.
async fn system(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: Request<Body>,
) -> Response {
    let headers: Vec<(String, String)> = req
        .headers()
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_string(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();
    let Some(token) = app.debug_token.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some((headers, _)) = from_proxy(
        headers,
        app.proxy_secret.as_deref(),
        app.client_ip_header.as_deref(),
        &peer.ip().to_string(),
    ) else {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    };
    if !headers
        .iter()
        .any(|(k, v)| k == "x-debug-token" && same(v.trim(), token))
    {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    }
    let mut snapshot = METRICS.snapshot();
    if let (Target::Multi(tenants), Some(obj)) = (&app.target, snapshot.as_object_mut()) {
        obj.insert("tenants".into(), tenants.stats());
    }
    (
        [("content-type", "application/json")],
        serde_json::to_string_pretty(&snapshot).unwrap_or_default(),
    )
        .into_response()
}

async fn handle(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: Request<Body>,
) -> Response {
    let (parts, body) = req.into_parts();

    let headers: Vec<(String, String)> = parts
        .headers
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_string(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();

    // Before the body is read: a request that isn't the proxy's costs the
    // server none of it. With several sites, a site that has its own proxy
    // secret answers to that one only; the others to the server's.
    let secret_for = |host: &str| {
        let own = match &app.target {
            Target::Multi(tenants) => tenants.proxy_secret_for(host),
            _ => None,
        };
        own.or_else(|| app.proxy_secret.clone())
    };
    let Some((headers, remote)) = from_proxy_for(
        headers,
        secret_for,
        app.client_ip_header.as_deref(),
        &peer.ip().to_string(),
    ) else {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    };
    let Ok(body) = to_bytes(body, body_limit(parts.uri.path())).await else {
        return (StatusCode::PAYLOAD_TOO_LARGE, "body too large").into_response();
    };

    let raw_query = parts.uri.query().unwrap_or("");
    // `__debug` asks for the report; the token itself only counts in the
    // x-debug-token header, so it never lands in URL logs.
    let (query, debug) = take_debug_param(raw_query);
    let debug = debug.is_some()
        && app.debug_token.as_deref().is_some_and(|t| {
            headers
                .iter()
                .any(|(k, v)| k == "x-debug-token" && same(v.trim(), t))
        });
    // Like the proxy's secret, the token is not for templates to read.
    let headers: Vec<(String, String)> = headers
        .into_iter()
        .filter(|(k, _)| k != "x-debug-token")
        .collect();

    let method = parts.method.as_str().to_string();
    let path = parts.uri.path().to_string();
    let incoming = IncomingRequest {
        method: method.clone(),
        path: path.clone(),
        query,
        remote_address: remote,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    };
    // Kept for the admin console only while its trace buffer is on.
    let traces = app
        .admin
        .as_ref()
        .map(|a| a.traces.clone())
        .filter(|t| t.is_on());
    let captured = traces.as_ref().map(|_| traces::capture(&incoming));
    let received = Instant::now();

    // A browser previewing the draft runs it instead of the live container.
    let preview = app.admin.as_ref().and_then(|a| preview_of(a, &incoming));
    let draft = preview.as_ref().and_then(|(_, dry)| {
        let d = app.admin.as_ref()?.drafts.as_ref()?;
        let c = d.container()?;
        let c = match &app.target {
            Target::Integrated(i) => Arc::new(i.with_base(&c)),
            _ => c,
        };
        Some(d.resolved(c, *dry))
    });
    // Without a draft to run (published or discarded since the preview
    // started), this is a live hit like any other: counted, and not kept on
    // the preview cookie.
    let preview = preview.filter(|_| draft.is_some());
    let tenant = match &app.target {
        _ if draft.is_some() => draft.expect("draft"),
        Target::Single(f) => f.resolved(),
        Target::Integrated(i) => i.resolved(),
        Target::Multi(tenants) => {
            let host = incoming.header("host").unwrap_or("");
            match tenants.resolve(host) {
                Some(t) => t,
                None => {
                    METRICS.unknown_host.fetch_add(1, Relaxed);
                    tracing::info!("{method} {path} -> 404 unknown host {host:?}");
                    if let (Some(t), Some(req)) = (&traces, captured) {
                        let error = format!("unknown host {host:?}");
                        let outcome = Outcome::Refused {
                            status: 404,
                            error: &error,
                        };
                        t.record(None, req, received.elapsed(), outcome);
                    }
                    return (StatusCode::NOT_FOUND, "unknown host").into_response();
                }
            }
        }
    };
    let tenant_id = if preview.is_some() {
        Some("preview".to_string())
    } else {
        matches!(app.target, Target::Multi(_)).then(|| tenant.id.clone())
    };

    // With several sites, a hit first takes one of its site's places. When
    // they are all taken it waits in the site's own line; when that is full
    // too, this site is busy, and the others are not.
    let place = match &tenant.share {
        None => None,
        Some(share) => match share.admit().await {
            Some(place) => Some(place),
            None => {
                METRICS.rejected_busy.fetch_add(1, Relaxed);
                tenant.stats.refused_busy.fetch_add(1, Relaxed);
                tracing::warn!("{method} {path} -> 503 busy (site {})", tenant.id);
                if let (Some(t), Some(req)) = (&traces, captured) {
                    let outcome = Outcome::Refused {
                        status: 503,
                        error: "busy: this site's share of the workers and its line were full",
                    };
                    t.record(tenant_id.as_deref(), req, received.elapsed(), outcome);
                }
                return (StatusCode::SERVICE_UNAVAILABLE, "busy").into_response();
            }
        },
    };
    let started = Instant::now();
    let result = {
        let _in_flight = InFlight::start();
        app.pool.run(incoming, tenant.clone(), place).await
    };
    let Some(mut result) = result else {
        METRICS.rejected_busy.fetch_add(1, Relaxed);
        tracing::warn!("{method} {path} -> 503 busy");
        if let (Some(t), Some(req)) = (&traces, captured) {
            let outcome = Outcome::Refused {
                status: 503,
                error: "busy: every worker was busy and the queue full",
            };
            t.record(tenant_id.as_deref(), req, received.elapsed(), outcome);
        }
        return (StatusCode::SERVICE_UNAVAILABLE, "busy").into_response();
    };
    let elapsed = started.elapsed();
    METRICS.record(&result, elapsed);
    tenant.stats.record(&result);
    // Preview hits stay out of the counts that alerts and checks read.
    if let Some(c) = app.counts.as_ref().filter(|_| preview.is_none()) {
        c.record(tenant_id.as_deref().unwrap_or(""), &result);
    }
    let mode = if preview.is_some() { "preview " } else { "" };
    tracing::info!("{mode}{method} {path} -> {}", summarize(&result));

    if debug || captured.is_some() {
        result.triggers = tenant.container.triggers(&result.events);
    }
    if let (Some(t), Some(req)) = (&traces, captured) {
        t.record(
            tenant_id.as_deref(),
            req,
            received.elapsed(),
            Outcome::Ran(&result),
        );
    }

    if debug {
        // Plain user data is masked here as in traces.
        let mut report = result.clone();
        traces::mask_run(&mut report);
        return (
            [("content-type", "application/json")],
            serde_json::to_string_pretty(&report).unwrap_or_default(),
        )
            .into_response();
    }

    let mut r = result.response;
    // Keeps the preview on for the browser's next pages, for 4 hours.
    if let Some((code, _)) = &preview {
        // What a preview answers is the draft's, for this browser only: no
        // cache between it and the server may keep it for other visitors.
        r.headers
            .retain(|(k, _)| !k.eq_ignore_ascii_case("cache-control"));
        r.headers
            .push(("cache-control".into(), "private, no-store".into()));
        // Only the server reads it, and only over HTTPS.
        r.headers.push((
            "set-cookie".into(),
            format!(
                "{PREVIEW_COOKIE}={code}; Path=/; Max-Age=14400; SameSite=Lax; Secure; HttpOnly"
            ),
        ));
    }
    let mut res = Response::new(Body::from(r.body));
    *res.status_mut() = StatusCode::from_u16(r.status).unwrap_or(StatusCode::OK);
    for (k, v) in r.headers {
        if let (Ok(k), Ok(v)) = (HeaderName::try_from(k), HeaderValue::try_from(v)) {
            res.headers_mut().append(k, v);
        }
    }
    // A script is run as a script and a pixel shown as a pixel, whatever
    // their bytes look like to a browser that guesses.
    res.headers_mut()
        .entry(axum::http::header::X_CONTENT_TYPE_OPTIONS)
        .or_insert(HeaderValue::from_static("nosniff"));
    if app.identify {
        res.headers_mut().insert(
            HeaderName::from_static(SERVER_HEADER.0),
            HeaderValue::from_static(SERVER_HEADER.1),
        );
    }
    res
}

/// One log line per request: who claimed it, how each tag ended, what each
/// outgoing request got back and the templates' own log lines. URLs are logged
/// without their query, which can carry personal data, so templates shouldn't
/// log it either.
pub fn summarize(r: &RunResult) -> String {
    let mut out = format!(
        "{} client={}",
        r.response.status,
        r.claimed_by.as_deref().unwrap_or("none")
    );
    if let Some(e) = &r.client_error {
        out.push_str(&format!(" client_error={e:?}"));
    }
    if !r.events.is_empty() {
        out.push_str(&format!(" events={}", r.events.len()));
    }
    for t in &r.tags {
        out.push_str(&format!(" tag[{}]={}", t.tag, t.outcome));
        if let Some(why) = &t.skip {
            out.push_str(&format!("({why})"));
        }
        if let Some(e) = &t.error {
            out.push_str(&format!("({e:?})"));
        }
    }
    for s in &r.sends {
        let target = s.url.split(['?', '#']).next().unwrap_or_default();
        match &s.result {
            Ok(status) => out.push_str(&format!(" send[{target}]={status}")),
            Err(e) => out.push_str(&format!(" send[{target}]=error({:?})", without_queries(e))),
        }
    }
    for l in &r.logs {
        out.push_str(&format!(" log={l:?}"));
    }
    out
}

/// Removes `__debug` (with or without a value) from the query string.
fn take_debug_param(query: &str) -> (String, Option<String>) {
    let mut found = None;
    let kept: Vec<&str> = query
        .split('&')
        .filter(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            if k == "__debug" {
                found = Some(v.to_string());
                false
            } else {
                !p.is_empty()
            }
        })
        .collect();
    (kept.join("&"), found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_addresses() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "192.168.0.1",
            "169.254.169.254",
            "0.0.0.0",
            "100.64.0.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
            "224.0.0.1",
            "240.0.0.1",
            "192.0.0.8",
            "198.18.0.1",
            "ff02::1",
            "64:ff9b::a9fe:a9fe",
            "2002:7f00:1::",
        ] {
            assert!(is_private(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "142.250.0.1",
            "2a00:1450::1",
            "100.128.0.1",
            "64:ff9b::8efa:1",
            "2002:8efa:1::",
        ] {
            assert!(!is_private(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn refuses_internal_destinations() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let transport = HttpTransport::new(tokio::runtime::Handle::current(), false, 0);
            for url in [
                "http://127.0.0.1:9/x",
                "http://[::1]:9/x",
                "http://169.254.169.254/computeMetadata/v1/",
                // A name is checked by the resolver at connect time.
                "http://localhost:9/x",
            ] {
                let err = transport
                    .send_one(Outgoing {
                        method: "GET".into(),
                        url: url.into(),
                        headers: vec![],
                        body: String::new(),
                        timeout: Duration::from_secs(5),
                        google_auth: false,
                    })
                    .await
                    .unwrap_err();
                assert!(err.contains("private or internal"), "{url}: {err}");
            }
        });
    }

    #[test]
    fn redirects_are_not_followed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/a", listener.local_addr().unwrap());
            tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0; 4096];
                let _ = sock.read(&mut buf).await.unwrap();
                sock.write_all(
                    b"HTTP/1.1 302 Found\r\nlocation: http://169.254.169.254/\r\ncontent-length: 0\r\n\r\n",
                )
                .await
                .unwrap();
            });
            let transport = HttpTransport::new(tokio::runtime::Handle::current(), true, 0);
            let res = transport
                .send_one(Outgoing {
                    method: "GET".into(),
                    url,
                    headers: vec![],
                    body: String::new(),
                    timeout: Duration::from_secs(5),
                    google_auth: false,
                })
                .await
                .unwrap();
            assert_eq!(res.status, 302);
        });
    }

    #[test]
    fn empty_post_carries_content_length() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let rt = tokio::runtime::Runtime::new().unwrap();
        let head = rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/g/collect?v=2", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                sock.write_all(b"HTTP/1.1 204 No Content\r\ncontent-length: 0\r\n\r\n")
                    .await
                    .unwrap();
                String::from_utf8_lossy(&buf[..n]).to_lowercase()
            });
            let transport = HttpTransport::new(tokio::runtime::Handle::current(), true, 0);
            let res = transport
                .send_one(Outgoing {
                    method: "POST".into(),
                    url,
                    headers: vec![],
                    body: String::new(),
                    timeout: Duration::from_secs(5),
                    google_auth: false,
                })
                .await
                .unwrap();
            assert_eq!(res.status, 204);
            server.await.unwrap()
        });
        assert!(head.contains("content-length: 0"), "{head}");
    }

    #[test]
    fn retries_a_gateway_error_once_and_no_more() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (status, served) = rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/g/collect", listener.local_addr().unwrap());
            // Answers 503 twice, then 204: with one retry the second answer is final.
            let server = tokio::spawn(async move {
                let mut served = 0;
                while let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = vec![0; 4096];
                    let _ = sock.read(&mut buf).await.unwrap();
                    served += 1;
                    let line = if served < 3 {
                        "503 Service Unavailable"
                    } else {
                        "204 No Content"
                    };
                    let _ = sock
                        .write_all(
                            format!(
                                "HTTP/1.1 {line}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                            )
                            .as_bytes(),
                        )
                        .await;
                    if served == 2 {
                        break;
                    }
                }
                served
            });
            let transport = HttpTransport::new(tokio::runtime::Handle::current(), true, 1);
            let res = transport
                .send_one(Outgoing {
                    method: "GET".into(),
                    url,
                    headers: vec![],
                    body: String::new(),
                    timeout: Duration::from_secs(5),
                    google_auth: false,
                })
                .await
                .unwrap();
            (res.status, server.await.unwrap())
        });
        assert_eq!((status, served), (503, 2));
    }

    #[test]
    fn google_token_only_goes_to_bigquery_and_needs_credentials() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let transport = HttpTransport::new(tokio::runtime::Handle::current(), true, 0);
            let send = |url: &str| Outgoing {
                method: "POST".into(),
                url: url.into(),
                headers: vec![],
                body: "{}".into(),
                timeout: Duration::from_secs(5),
                google_auth: true,
            };
            let err = transport
                .send_one(send("https://evil.test/insertAll"))
                .await
                .unwrap_err();
            assert!(err.contains("only go to BigQuery"), "{err}");
            let err = transport
                .send_one(send(
                    "https://bigquery.googleapis.com/bigquery/v2/projects/p/datasets/d/tables/t/insertAll",
                ))
                .await
                .unwrap_err();
            assert!(err.contains("no Google credentials"), "{err}");
        });
    }

    #[test]
    fn hits_get_a_smaller_body_than_webhooks() {
        for path in ["/g/collect", "/mp/collect", "/j/collect", "/collect"] {
            assert_eq!(body_limit(path), MAX_COLLECT_BODY, "{path}");
        }
        for path in ["/shopify/orders", "/gtm.js", "/collector", "/"] {
            assert_eq!(body_limit(path), MAX_BODY, "{path}");
        }
    }

    /// A server on a free port that runs the built-in container and records
    /// what its tags send instead of sending it.
    async fn serving(
        proxy_secret: Option<&str>,
        client_ip_header: Option<&str>,
    ) -> (String, Arc<Sent>) {
        let sent = Arc::new(Sent(Default::default()));
        let transport: Arc<dyn crate::sandbox::Transport> = sent.clone();
        let pool = Pool::new(1, 8, move |t: &Resolved| {
            crate::sandbox::Engine::new(
                t.container.clone(),
                t.storage.clone(),
                transport.clone(),
                Duration::from_secs(2),
                32 << 20,
            )
            .unwrap()
        });
        let app = App {
            pool: Arc::new(pool),
            target: Target::Single(ContainerFile::fixed(
                crate::container::Container::builtin(),
                Default::default(),
                Default::default(),
            )),
            admin: None,
            debug_token: None,
            proxy_secret: proxy_secret.map(String::from),
            client_ip_header: client_ip_header.map(String::from),
            counts: None,
            identify: false,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(
                listener,
                router(app).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
        });
        (base, sent)
    }

    const PAGE_VIEW: &str = "/g/collect?v=2&tid=G-1&cid=1.2&en=page_view";

    #[tokio::test]
    async fn an_oversized_hit_is_refused_before_any_template_runs() {
        let (base, sent) = serving(None, None).await;
        let http = reqwest::Client::new();
        let post = |path: &str, bytes: usize| {
            http.post(format!("{base}{path}"))
                .header("user-agent", "Mozilla/5.0 Chrome/141.0")
                .header("origin", base.as_str())
                .body("a".repeat(bytes))
                .send()
        };
        // A batch within the limit is run; one past it is not read.
        let ok = post(PAGE_VIEW, 0).await.unwrap();
        assert_eq!(ok.status(), 204);
        assert_eq!(ok.headers()["x-content-type-options"], "nosniff");
        let big = post(PAGE_VIEW, MAX_COLLECT_BODY + 1).await;
        assert_eq!(big.unwrap().status(), 413);
        // A webhook of that size is still read (and here, claimed by nobody).
        let hook = post("/shopify/orders", MAX_COLLECT_BODY + 1).await;
        assert_eq!(hook.unwrap().status(), 400);
        let huge = post("/shopify/orders", MAX_BODY + 1).await;
        assert_eq!(huge.unwrap().status(), 413);
        assert_eq!(sent.0.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_visitors_address_is_the_connections_unless_a_header_is_trusted() {
        let http = reqwest::Client::new();
        // A hit that claims three other addresses for itself.
        let hit = |base: &str| {
            http.get(format!("{base}{PAGE_VIEW}"))
                .header("user-agent", "Mozilla/5.0 Chrome/141.0")
                .header("origin", base)
                .header("x-forwarded-for", "8.8.8.8, 8.8.4.4")
                .header("cf-connecting-ip", "1.1.1.1")
                .header("x-real-ip", "9.9.9.9")
                .header("x-sst-client-ip", "4.4.4.4")
                .send()
        };
        let forwarded = |sent: &Sent| sent.0.lock().unwrap().last().unwrap().clone();

        // Nothing configured: the address the connection came from.
        let (base, sent) = serving(None, None).await;
        assert_eq!(hit(&base).await.unwrap().status(), 204);
        let url = forwarded(&sent);
        assert!(url.contains("_uip=127.0.0.1"), "{url}");

        // The operator's proxy sets x-real-ip: that header, and no other.
        let (base, sent) = serving(None, Some("x-real-ip")).await;
        hit(&base).await.unwrap();
        let url = forwarded(&sent);
        assert!(url.contains("_uip=9.9.9.9"), "{url}");

        // A list: the entry the proxy appended, not what the client put first.
        let (base, sent) = serving(None, Some("x-forwarded-for")).await;
        hit(&base).await.unwrap();
        let url = forwarded(&sent);
        assert!(url.contains("_uip=8.8.4.4"), "{url}");
    }

    #[tokio::test]
    async fn without_the_proxy_secret_a_request_is_refused_before_its_body_is_read() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        const SECRET: &str = "0123456789abcdef-proxy";
        let (base, sent) = serving(Some(SECRET), None).await;
        let addr = base.trim_start_matches("http://").to_string();
        // Announces 100 bytes and sends 10: an answer that comes anyway was
        // given without waiting for the rest.
        let open = |secret: &'static str| {
            let addr = addr.clone();
            async move {
                let mut sock = tokio::net::TcpStream::connect(&addr).await.unwrap();
                let head = format!(
                    "POST {PAGE_VIEW} HTTP/1.1\r\nhost: {addr}\r\nuser-agent: Mozilla/5.0 Chrome/141.0\r\n\
                     x-proxy-secret: {secret}\r\nx-forwarded-host: shop.example\r\norigin: https://shop.example\r\n\
                     x-sst-client-ip: 198.51.100.4\r\ncontent-length: 100\r\n\r\n0123456789"
                );
                sock.write_all(head.as_bytes()).await.unwrap();
                sock
            }
        };
        let answer = |mut sock: tokio::net::TcpStream, wait_ms: u64| async move {
            let mut buf = vec![0; 256];
            let read =
                tokio::time::timeout(Duration::from_millis(wait_ms), sock.read(&mut buf)).await;
            let line = match read {
                Ok(Ok(n)) => Some(
                    String::from_utf8_lossy(&buf[..n])
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_string(),
                ),
                _ => None,
            };
            (sock, line)
        };

        let (_, refused) = answer(open("not-the-secret").await, 10_000).await;
        assert_eq!(refused.as_deref(), Some("HTTP/1.1 403 Forbidden"));

        // The proxy's own request is read to its end before it is answered,
        // and runs with the visitor the proxy names.
        let (mut sock, early) = answer(open(SECRET).await, 300).await;
        assert_eq!(early, None, "answered before the body arrived");
        sock.write_all("&ep.pad=".repeat(12).as_bytes())
            .await
            .unwrap();
        sock.write_all(b"xxxxxx").await.unwrap();
        let (_, done) = answer(sock, 10_000).await;
        assert_eq!(done.as_deref(), Some("HTTP/1.1 204 No Content"));
        let urls = sent.0.lock().unwrap().clone();
        assert_eq!(urls.len(), 1);
        assert!(urls[0].contains("_uip=198.51.100.4"), "{}", urls[0]);
    }

    /// Sends for visitor `cid=slow` wait here until the test lets them go.
    struct Held {
        open: std::sync::Mutex<bool>,
        opened: std::sync::Condvar,
        started: std::sync::Mutex<Vec<String>>,
    }

    impl Held {
        fn new() -> Arc<Self> {
            Arc::new(Held {
                open: std::sync::Mutex::new(false),
                opened: std::sync::Condvar::new(),
                started: Default::default(),
            })
        }
        fn release(&self) {
            *self.open.lock().unwrap() = true;
            self.opened.notify_all();
        }
        fn started(&self, what: &str) -> usize {
            let s = self.started.lock().unwrap();
            s.iter().filter(|u| u.contains(what)).count()
        }
    }

    impl crate::sandbox::Transport for Held {
        fn send_all(
            &self,
            requests: Vec<crate::sandbox::Outgoing>,
        ) -> Vec<Result<crate::sandbox::SendResult, String>> {
            requests
                .into_iter()
                .map(|r| {
                    let slow = r.url.contains("cid=slow");
                    self.started.lock().unwrap().push(r.url);
                    if slow {
                        let open = self.open.lock().unwrap();
                        let _open = self
                            .opened
                            .wait_timeout_while(open, Duration::from_secs(20), |open| !*open)
                            .unwrap();
                    }
                    Ok(crate::sandbox::SendResult {
                        status: 204,
                        headers: vec![],
                        body: String::new(),
                    })
                })
                .collect()
        }
    }

    const SECRET_A: &str = "proxy-secret-of-site-a-0001";

    /// A server for two sites, `a.example` (with its own proxy secret) and
    /// `b.example`, on two workers of which a site may hold one.
    async fn serving_sites(
        proxy_secret: Option<&str>,
        transport: Arc<dyn crate::sandbox::Transport>,
    ) -> (String, Arc<Tenants>) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "sites-{}-{}.json",
            std::process::id(),
            N.fetch_add(1, Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let tenants = Tenants::open_with(&path, Some(1)).unwrap();
        for (id, secret) in [("a", Some(SECRET_A)), ("b", None)] {
            let t = serde_json::from_value(serde_json::json!({
                "id": id, "hosts": [format!("{id}.example")],
                "measurement_ids": [format!("G-{}", id.to_uppercase().repeat(6))],
                "proxy_secret": secret,
            }))
            .unwrap();
            tenants.put(t, true).unwrap();
        }
        std::fs::remove_file(&path).ok();
        let pool = Pool::new(2, 64, move |t: &Resolved| {
            crate::sandbox::Engine::new(
                t.container.clone(),
                t.storage.clone(),
                transport.clone(),
                Duration::from_secs(30),
                32 << 20,
            )
            .unwrap()
        });
        let app = App {
            pool: Arc::new(pool),
            target: Target::Multi(tenants.clone()),
            admin: None,
            debug_token: None,
            proxy_secret: proxy_secret.map(String::from),
            client_ip_header: None,
            counts: None,
            identify: false,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(
                listener,
                router(app).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
        });
        (base, tenants)
    }

    /// A page view on `site`, as its own page would send it. `via` is the
    /// proxy secret the request carries; without one the request comes
    /// straight to the server under the site's name.
    fn site_hit(
        http: &reqwest::Client,
        base: &str,
        site: &str,
        cid: &str,
        via: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let tid = format!("G-{}", site.to_uppercase().repeat(6));
        let r = http
            .get(format!(
                "{base}/g/collect?v=2&tid={tid}&cid={cid}&en=page_view"
            ))
            .header("user-agent", "Mozilla/5.0 Chrome/141.0")
            .header("origin", format!("https://{site}.example"));
        match via {
            Some(secret) => r
                .header("x-proxy-secret", secret)
                .header("x-forwarded-host", format!("{site}.example")),
            None => r.header("host", format!("{site}.example")),
        }
    }

    #[tokio::test]
    async fn a_sites_proxy_secret_opens_that_site_and_no_other() {
        const SERVER: &str = "proxy-secret-of-the-server-01";
        let http = reqwest::Client::new();
        let status =
            |r: reqwest::RequestBuilder| async { r.send().await.unwrap().status().as_u16() };

        let held = Held::new();
        let (base, _) = serving_sites(Some(SERVER), held.clone()).await;
        // Each site through its own proxy.
        assert_eq!(
            status(site_hit(&http, &base, "a", "1.1", Some(SECRET_A))).await,
            204
        );
        assert_eq!(
            status(site_hit(&http, &base, "b", "1.2", Some(SERVER))).await,
            204
        );
        // Site A's secret does not speak for site B, nor the server's for a
        // site that has its own.
        assert_eq!(
            status(site_hit(&http, &base, "b", "1.3", Some(SECRET_A))).await,
            403
        );
        assert_eq!(
            status(site_hit(&http, &base, "a", "1.4", Some(SERVER))).await,
            403
        );
        assert_eq!(
            status(site_hit(
                &http,
                &base,
                "a",
                "1.5",
                Some("neither-of-the-two")
            ))
            .await,
            403
        );
        // Nor does it help to name one site to the secret check and another
        // to the server.
        let two_names =
            site_hit(&http, &base, "b", "1.6", Some(SECRET_A)).header("host", "a.example");
        assert_eq!(status(two_names).await, 403);
        // Past the proxies, neither site answers.
        assert_eq!(status(site_hit(&http, &base, "a", "1.7", None)).await, 403);
        assert_eq!(status(site_hit(&http, &base, "b", "1.8", None)).await, 403);
        assert_eq!(held.started("G-AAAAAA"), 1);
        assert_eq!(held.started("G-BBBBBB"), 1);

        // A server with no secret of its own: the site that has one is still
        // closed to everything but its proxy; the other is as open as before.
        let held = Held::new();
        let (base, _) = serving_sites(None, held.clone()).await;
        assert_eq!(status(site_hit(&http, &base, "a", "2.1", None)).await, 403);
        assert_eq!(
            status(site_hit(&http, &base, "a", "2.2", Some(SECRET_A))).await,
            204
        );
        assert_eq!(status(site_hit(&http, &base, "b", "2.3", None)).await, 204);
        // Site A's secret is nobody's word about site B: the request is the
        // direct one it would be without it, to a host this server doesn't have.
        assert_eq!(
            status(site_hit(&http, &base, "b", "2.4", Some(SECRET_A))).await,
            404
        );
        assert_eq!(held.started("G-AAAAAA"), 1);
        assert_eq!(held.started("G-BBBBBB"), 1);
    }

    #[tokio::test]
    async fn a_busy_site_fills_its_own_share_and_leaves_the_others_theirs() {
        let held = Held::new();
        let (base, tenants) = serving_sites(None, held.clone()).await;
        let http = reqwest::Client::new();
        let a = tenants.resolve("a.example").unwrap();
        let share = a.share.clone().expect("a site has a share of the workers");
        async fn until(what: &str, done: impl Fn() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !done() {
                assert!(Instant::now() < deadline, "never happened: {what}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        let slow = || {
            let r = site_hit(&http, &base, "a", "slow", Some(SECRET_A));
            tokio::spawn(async move { r.send().await.unwrap().status().as_u16() })
        };

        // Two hits for site A whose sends hang: the first holds the site's one
        // place, and a worker with it; the second waits in the site's own
        // line, not in a worker.
        let first = slow();
        until("a send started", || held.started("cid=slow") == 1).await;
        let second = slow();
        until("a hit waiting", || share.waiting() == 1).await;
        assert_eq!(
            held.started("cid=slow"),
            1,
            "the second hit took a worker too"
        );

        // Site B is served meanwhile, more than once, by the other worker.
        for n in 0..3 {
            let hit = site_hit(&http, &base, "b", &format!("3.{n}"), None).send();
            let answered = tokio::time::timeout(Duration::from_secs(10), hit).await;
            let status = answered
                .expect("site B waited behind site A")
                .unwrap()
                .status();
            assert_eq!(status, 204);
        }

        // Site A's line takes sixteen; the hit after that is told the site is
        // busy at once, and the count is the site's own.
        let waiting: Vec<_> = (0..15).map(|_| slow()).collect();
        until("a full line", || share.waiting() == 16).await;
        let over = site_hit(&http, &base, "a", "slow", Some(SECRET_A)).send();
        let over = tokio::time::timeout(Duration::from_secs(10), over).await;
        assert_eq!(over.expect("no answer").unwrap().status(), 503);
        assert_eq!(a.stats.refused_busy.load(Relaxed), 1);
        let b = tenants.resolve("b.example").unwrap();
        assert_eq!(b.stats.refused_busy.load(Relaxed), 0);
        assert_eq!(held.started("cid=slow"), 1);
        let hit = site_hit(&http, &base, "b", "3.9", None).send().await;
        assert_eq!(hit.unwrap().status(), 204);

        // Let go, every waiting hit is run in its turn.
        held.release();
        for hit in [first, second].into_iter().chain(waiting) {
            assert_eq!(hit.await.unwrap(), 204);
        }
        assert_eq!(held.started("cid=slow"), 17);
        until("an empty line", || share.waiting() == 0).await;
    }

    #[test]
    fn strips_debug_param() {
        assert_eq!(
            take_debug_param("v=2&__debug=abc&en=x"),
            ("v=2&en=x".into(), Some("abc".into()))
        );
        assert_eq!(take_debug_param("v=2"), ("v=2".into(), None));
    }

    /// Records what live hits send.
    struct Sent(std::sync::Mutex<Vec<String>>);

    impl crate::sandbox::Transport for Sent {
        fn send_all(
            &self,
            requests: Vec<crate::sandbox::Outgoing>,
        ) -> Vec<Result<crate::sandbox::SendResult, String>> {
            let mut s = self.0.lock().unwrap();
            requests
                .into_iter()
                .map(|r| {
                    s.push(r.url);
                    Ok(crate::sandbox::SendResult {
                        status: 204,
                        headers: vec![],
                        body: String::new(),
                    })
                })
                .collect()
        }
    }

    #[tokio::test]
    async fn a_preview_browser_runs_the_draft_and_sends_nothing() {
        use crate::container::Tag;
        use crate::container_file::{Change, ContainerFile};
        let dir = std::env::temp_dir().join(format!("preview-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("container.json");
        std::fs::write(
            &path,
            r#"{ "clients": [ { "name": "GA4", "template": "ga4_client" } ],
  "tags": [ { "name": "GA4", "template": "ga4_tag" } ] }"#,
        )
        .unwrap();
        let file = ContainerFile::open(&path, Default::default(), Default::default()).unwrap();
        let state = Arc::new(crate::state::State::memory());
        let drafts = Arc::new(crate::drafts::Drafts::new(state.clone(), file.clone()));
        // The draft adds a second GA4 tag.
        let extra: Tag = serde_json::from_value(
            serde_json::json!({ "name": "GA4 copy", "template": "ga4_tag" }),
        )
        .unwrap();
        drafts
            .edit(&file.revision().unwrap(), Change::Add(extra), false)
            .unwrap();
        state.write("checkup/live-ab12cd34.json", &serde_json::json!({ "code": "ab12cd34", "since": crate::state::now_ms(), "preview": true })).unwrap();

        let sent = Arc::new(Sent(Default::default()));
        let live_transport = sent.clone();
        let pool = Pool::new(1, 8, move |t: &Resolved| {
            let tr: Arc<dyn crate::sandbox::Transport> = if t.id == "preview-dry" {
                Arc::new(crate::replay::Dry)
            } else {
                live_transport.clone()
            };
            crate::sandbox::Engine::new(
                t.container.clone(),
                t.storage.clone(),
                tr,
                Duration::from_secs(2),
                32 << 20,
            )
            .unwrap()
        });
        let history = Arc::new(crate::history::History::new(state.clone()));
        let counts = Arc::new(crate::counts::Recorder::new(state.clone()));
        let pool = Arc::new(pool);
        let admin = Admin {
            pool: pool.clone(),
            tenants: None,
            integrations: None,
            token: "t".repeat(32),
            traces: Arc::new(crate::traces::Traces::new(10)),
            target: Target::Single(file.clone()),
            workers: 1,
            ai: None,
            state: state.clone(),
            history: history.clone(),
            alerts: Arc::new(crate::alerts::Alerts::new(
                state.clone(),
                history,
                None,
                None,
                None,
            )),
            check_token: None,
            check_identity: None,
            drafts: Some(drafts),
        };
        let app = App {
            pool,
            target: Target::Single(file),
            admin: Some(admin.clone()),
            debug_token: None,
            proxy_secret: None,
            client_ip_header: None,
            counts: Some(counts.clone()),
            identify: true,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(
                listener,
                router(app).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
        });
        let http = reqwest::Client::new();
        let hit = |dl: &str, cookie: Option<&str>| {
            let mut r = http
                .get(format!(
                    "{base}/g/collect?v=2&tid=G-1&cid=1.2&en=page_view&dl={dl}"
                ))
                .header("user-agent", "Mozilla/5.0 Chrome/141.0")
                // A page of the site itself, as the origin check wants.
                .header("origin", base.as_str());
            if let Some(c) = cookie {
                r = r.header("cookie", c);
            }
            r.send()
        };

        // An ordinary visitor: live, one GA4 send, and the response names the server.
        let r = hit("https%3A%2F%2Fshop%2F", None).await.unwrap();
        assert_eq!(sent.0.lock().unwrap().len(), 1);
        assert_eq!(r.headers()["x-tagging-server"], "ai-tagging-server");

        // The preview link: the draft runs (two tags), nothing is sent, and a cookie keeps it on.
        let r = hit("https%3A%2F%2Fshop%2F%3Fsst_check%3Dab12cd34", None)
            .await
            .unwrap();
        let cookie = r
            .headers()
            .get("set-cookie")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(cookie.starts_with("_sst_check=ab12cd34;"), "{cookie}");
        // Sent back over HTTPS only, and out of reach of the page's scripts.
        for attribute in ["Secure", "HttpOnly", "SameSite=Lax", "Path=/"] {
            assert!(
                cookie.split("; ").any(|a| a == attribute),
                "{attribute} missing from {cookie}"
            );
        }
        assert_eq!(
            sent.0.lock().unwrap().len(),
            1,
            "a dry preview sends nothing"
        );
        let t = admin.traces.details(None);
        assert_eq!(t[0].1.tenant.as_deref(), Some("preview"));
        assert_eq!(
            t[0].1.result.as_ref().unwrap().tags.len(),
            2,
            "the draft ran"
        );
        // The next page carries only the cookie.
        hit("https%3A%2F%2Fshop%2Fp2", Some("_sst_check=ab12cd34"))
            .await
            .unwrap();
        assert_eq!(
            admin.traces.details(None)[0].1.tenant.as_deref(),
            Some("preview")
        );
        assert_eq!(sent.0.lock().unwrap().len(), 1);
        // A new link wins over the cookie an expired preview left behind.
        state
            .write(
                "checkup/live-11111111.json",
                &serde_json::json!({ "code": "11111111", "since": 1, "preview": true }),
            )
            .unwrap();
        hit(
            "https%3A%2F%2Fshop%2F%3Fsst_check%3Dab12cd34",
            Some("_sst_check=11111111"),
        )
        .await
        .unwrap();
        assert_eq!(
            admin.traces.details(None)[0].1.tenant.as_deref(),
            Some("preview")
        );
        assert_eq!(sent.0.lock().unwrap().len(), 1);
        // An unknown code is an ordinary visitor.
        hit("https%3A%2F%2Fshop%2F", Some("_sst_check=00000000"))
            .await
            .unwrap();
        assert_eq!(sent.0.lock().unwrap().len(), 2);

        // Only the two live hits are counted.
        counts.flush();
        let q = crate::counts::quarter_now();
        assert_eq!(crate::counts::Reader::new(&state).quarter(q)[""].hits, 2);

        // Once the draft is gone, the cookie's browser is a live visitor again.
        admin.drafts.as_ref().unwrap().discard();
        let r = hit("https%3A%2F%2Fshop%2Fp3", Some("_sst_check=ab12cd34"))
            .await
            .unwrap();
        assert!(
            r.headers()
                .get("set-cookie")
                .is_none_or(|c| { !c.to_str().unwrap().starts_with("_sst_check=") })
        );
        assert_eq!(sent.0.lock().unwrap().len(), 3);
        assert!(admin.traces.details(None)[0].1.tenant.is_none());
        std::fs::remove_dir_all(dir).ok();
    }
}
