//! One long-lived connection per server, carrying every topic the user follows on it.
//!
//! The connection is a plain HTTP GET that never ends: the server writes one JSON line per event. If it drops, or goes
//! quiet for too long (ntfy sends a keep-alive every 45 seconds), we reconnect with a growing delay and ask for
//! everything since the last message we saw, so nothing is lost while the PC slept or the network was down.

use crate::config::{AuthKind, Server, Topic};
use crate::notify::Notifier;
use crate::protocol::{Backoff, LineSplitter, Note, ToastLimiter, parse_line, stream_url};
use crate::state::StateStore;
use futures_util::StreamExt;
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, PartialEq)]
pub enum ConnStatus {
    Connecting,
    Connected,
    Retrying {
        reason: String,
        in_secs: u64,
    },
    /// The server said no to our sign-in (401 or 403).
    AuthRefused {
        code: u16,
        in_secs: u64,
    },
    Stopped,
    /// The settings cannot be used as they are, and nothing will be tried until they change.
    Invalid {
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub enum CoreEvent {
    Status {
        server_id: String,
        status: ConnStatus,
    },
    Note(Box<Note>),
    /// The answer to "test connection" or "send test message".
    TestResult {
        server_id: String,
        ok: bool,
        text: String,
    },
}

/// The time knobs. `Default` is what the app uses; tests shrink them.
#[derive(Debug, Clone)]
pub struct Timing {
    pub backoff_unit: Duration,
    pub idle_timeout: Duration,
    pub auth_retry: Duration,
    pub healthy_after: Duration,
    pub connect_timeout: Duration,
    /// How long to wait for the server to start answering once connected.
    pub header_timeout: Duration,
    pub toast_burst: usize,
    pub toast_window: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            backoff_unit: Duration::from_secs(1),
            idle_timeout: Duration::from_secs(150),
            auth_retry: Duration::from_secs(60),
            healthy_after: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(15),
            header_timeout: Duration::from_secs(30),
            toast_burst: 4,
            toast_window: Duration::from_secs(10),
        }
    }
}

pub struct Shared {
    pub notifier: Arc<dyn Notifier>,
    pub events: Sender<CoreEvent>,
    /// Wakes the window so it notices a new event even while hidden.
    pub wake: Arc<dyn Fn() + Send + Sync>,
    pub paused: Arc<AtomicBool>,
    pub state: Arc<StateStore>,
    pub timing: Timing,
}

impl Shared {
    pub fn send(&self, ev: CoreEvent) {
        let _ = self.events.send(ev);
        (self.wake)();
    }

    fn status(&self, server_id: &str, status: ConnStatus) {
        log_status(server_id, &status);
        self.send(CoreEvent::Status { server_id: server_id.to_string(), status });
    }
}

/// One line per change of state, so a reconnect can be checked afterwards. Only the server's random id and a
/// plain-words reason are written: never an address, a topic name or any message text (`describe_error`
/// already leaves addresses out, and an invalid-settings reason can quote a topic, so it is not logged).
fn log_status(server_id: &str, status: &ConnStatus) {
    let id: String = server_id.chars().take(8).collect();
    match status {
        ConnStatus::Connecting => tracing::info!("server {id}: connecting"),
        ConnStatus::Connected => tracing::info!("server {id}: connected"),
        ConnStatus::Retrying { reason, in_secs } => tracing::info!("server {id}: connection lost ({reason}); trying again in {in_secs}s"),
        ConnStatus::AuthRefused { code, in_secs } => {
            tracing::warn!("server {id}: sign-in refused (HTTP {code}); trying again in {in_secs}s")
        }
        ConnStatus::Invalid { .. } => tracing::warn!("server {id}: settings cannot be used; not connecting"),
        ConnStatus::Stopped => tracing::info!("server {id}: stopped"),
    }
}

/// What one subscription needs. `base` is the normalised server address.
#[derive(Clone)]
pub struct SubscribeSpec {
    pub server: Server,
    pub base: String,
    pub secret: Option<String>,
}

// Written by hand so that the secret can never be printed by accident.
impl std::fmt::Debug for SubscribeSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubscribeSpec")
            .field("server", &self.server.id)
            .field("secret", &self.secret.as_ref().map(|_| "<hidden>"))
            .finish_non_exhaustive()
    }
}

pub fn build_client(timing: &Timing) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(timing.connect_timeout)
        .user_agent(concat!("ntfy-tray/", env!("CARGO_PKG_VERSION")))
        // A redirect could carry the sign-in to another place (or from https to http), so none is followed.
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

pub fn apply_auth(req: reqwest::RequestBuilder, server: &Server, secret: Option<&str>) -> reqwest::RequestBuilder {
    match (server.auth, secret) {
        (AuthKind::Token, Some(token)) => req.bearer_auth(token),
        (AuthKind::Basic, Some(password)) => req.basic_auth(&server.username, Some(password)),
        _ => req,
    }
}

/// An error in words, without the address (which contains the topic names).
pub fn describe_error(e: reqwest::Error) -> String {
    let e = e.without_url();
    if e.is_connect() {
        "cannot reach the server".into()
    } else if e.is_timeout() {
        "the server took too long to answer".into()
    } else {
        e.to_string()
    }
}

pub fn now_unix() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// A message stamped in the future must not push the resume point past the present, or later messages would be skipped.
pub fn clamp_time(t: i64, now: i64) -> i64 {
    t.min(now + 60)
}

struct Seen {
    order: VecDeque<String>,
    set: HashSet<String>,
    cap: usize,
}

impl Seen {
    fn new(cap: usize) -> Self {
        Self { order: VecDeque::new(), set: HashSet::new(), cap }
    }

    /// False if this id was already seen.
    fn insert(&mut self, id: &str) -> bool {
        if !self.set.insert(id.to_string()) {
            return false;
        }
        self.order.push_back(id.to_string());
        if self.order.len() > self.cap
            && let Some(old) = self.order.pop_front()
        {
            self.set.remove(&old);
        }
        true
    }
}

enum End {
    Cancelled,
    Http(u16),
    Network(String),
    Idle,
    Closed,
    TooLong,
}

struct SessionEnd {
    connected_for: Option<Duration>,
    why: End,
}

struct Ctx {
    since: i64,
    seen: Seen,
    limiter: ToastLimiter,
}

pub async fn run(spec: SubscribeSpec, sh: Arc<Shared>, cancel: CancellationToken) {
    let id = spec.server.id.clone();
    let topics: Vec<Topic> = spec.server.topics.iter().filter(|t| t.enabled).cloned().collect();
    if topics.is_empty() {
        sh.status(&id, ConnStatus::Stopped);
        return;
    }
    let client = match build_client(&sh.timing) {
        Ok(c) => c,
        Err(e) => {
            sh.status(&id, ConnStatus::Invalid { reason: format!("cannot start the network client: {e}") });
            return;
        }
    };
    let first = sh.state.since(&id).unwrap_or_else(now_unix);
    sh.state.advance(&id, first);
    let mut seen = Seen::new(500);
    for old in sh.state.recent_ids(&id) {
        seen.insert(&old);
    }
    let mut ctx = Ctx { since: first, seen, limiter: ToastLimiter::new(sh.timing.toast_burst, sh.timing.toast_window) };
    let mut backoff = Backoff::new(sh.timing.backoff_unit);

    loop {
        sh.status(&id, ConnStatus::Connecting);
        let end = session(&client, &spec, &topics, &mut ctx, &cancel, &sh).await;
        // A cancelled task says nothing: whoever cancelled it reports "stopped", so a late message from an
        // old task can never overwrite what its replacement has just reported.
        if matches!(end.why, End::Cancelled) {
            return;
        }
        if end.connected_for.is_some_and(|d| d >= sh.timing.healthy_after) {
            backoff.reset();
        }
        let mut wait = backoff.next();
        let status = match end.why {
            End::Http(code @ (401 | 403)) => {
                wait = wait.max(sh.timing.auth_retry);
                ConnStatus::AuthRefused { code, in_secs: wait.as_secs() }
            }
            End::Http(code @ 300..=399) => ConnStatus::Retrying {
                reason: format!("the server redirected the request (HTTP {code}); check the address"),
                in_secs: wait.as_secs(),
            },
            End::Http(code) => ConnStatus::Retrying { reason: format!("the server answered HTTP {code}"), in_secs: wait.as_secs() },
            End::Network(reason) => ConnStatus::Retrying { reason, in_secs: wait.as_secs() },
            End::Idle => ConnStatus::Retrying { reason: "the connection went quiet".into(), in_secs: wait.as_secs() },
            End::Closed => ConnStatus::Retrying { reason: "the server closed the connection".into(), in_secs: wait.as_secs() },
            End::TooLong => ConnStatus::Retrying { reason: "the server sent data that is too large".into(), in_secs: wait.as_secs() },
            End::Cancelled => unreachable!(),
        };
        sh.status(&id, status);
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

async fn session(
    client: &reqwest::Client,
    spec: &SubscribeSpec,
    topics: &[Topic],
    ctx: &mut Ctx,
    cancel: &CancellationToken,
    sh: &Shared,
) -> SessionEnd {
    let names: Vec<&str> = topics.iter().map(|t| t.name.as_str()).collect();
    let url = stream_url(&spec.base, &names, ctx.since);
    let req = apply_auth(client.get(url), &spec.server, spec.secret.as_deref());
    // A server that accepts the connection and then says nothing must not hold us here for ever.
    let sent = tokio::select! {
        _ = cancel.cancelled() => return SessionEnd { connected_for: None, why: End::Cancelled },
        r = tokio::time::timeout(sh.timing.header_timeout, req.send()) => r,
    };
    let resp = match sent {
        Err(_) => return SessionEnd { connected_for: None, why: End::Network("the server took too long to answer".into()) },
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return SessionEnd { connected_for: None, why: End::Network(describe_error(e)) },
    };
    if !resp.status().is_success() {
        return SessionEnd { connected_for: None, why: End::Http(resp.status().as_u16()) };
    }
    sh.status(&spec.server.id, ConnStatus::Connected);
    let connected_at = Instant::now();
    let end = |why| SessionEnd { connected_for: Some(connected_at.elapsed()), why };

    let mut stream = resp.bytes_stream();
    let mut splitter = LineSplitter::default();
    let mut last_data = Instant::now();
    let mut tick = tokio::time::interval((sh.timing.idle_timeout / 4).clamp(Duration::from_millis(20), Duration::from_secs(2)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_tick_clock = now_unix();

    loop {
        tokio::select! {
            _ = cancel.cancelled() => return end(End::Cancelled),
            _ = tick.tick() => {
                // The wall clock jumping ahead of the ticks means the PC was asleep (or frozen) for a while.
                let clock = now_unix();
                if clock - last_tick_clock > 30 {
                    tracing::info!("server {}: the PC was paused for about {}s (sleep?)", spec.server.id.chars().take(8).collect::<String>(), clock - last_tick_clock);
                }
                last_tick_clock = clock;
                if let Some(n) = ctx.limiter.take_summary(Instant::now())
                    && !sh.paused.load(Ordering::Relaxed) {
                        sh.notifier.summary(n);
                    }
                if last_data.elapsed() > sh.timing.idle_timeout {
                    return end(End::Idle);
                }
            }
            chunk = stream.next() => match chunk {
                None => return end(End::Closed),
                Some(Err(e)) => return end(End::Network(describe_error(e))),
                Some(Ok(bytes)) => {
                    last_data = Instant::now();
                    let lines = match splitter.push(&bytes) {
                        Ok(l) => l,
                        Err(_) => return end(End::TooLong),
                    };
                    for line in lines {
                        if let Some(ev) = parse_line(&line)
                            && let Some(note) = Note::from_wire(&ev, &spec.server.id, spec.server.display_name()) {
                                handle_note(note, topics, ctx, sh);
                            }
                    }
                }
            },
        }
    }
}

fn handle_note(mut note: Note, topics: &[Topic], ctx: &mut Ctx, sh: &Shared) {
    // Only topics we asked for. A server sending anything else is ignored.
    let Some(topic) = topics.iter().find(|t| t.name == note.topic) else { return };
    if !ctx.seen.insert(&note.id) {
        return;
    }
    let now = now_unix();
    note.time = clamp_time(note.time, now);
    ctx.since = ctx.since.max(note.time);
    sh.state.record(&note.server_id, note.time, Some(&note.id));

    let announce = !sh.paused.load(Ordering::Relaxed) && note.priority >= topic.min_priority && ctx.limiter.admit(Instant::now());
    if announce {
        sh.notifier.notify(&note);
    }
    sh.send(CoreEvent::Note(Box::new(note)));
}

/// "Test connection": is the server up, and does it let us read the first topic?
pub async fn check_server(spec: SubscribeSpec, timing: Timing) -> (bool, String) {
    let client = match build_client(&timing) {
        Ok(c) => c,
        Err(e) => return (false, format!("Cannot start the network client: {e}")),
    };
    let timeout = Duration::from_secs(10);
    let health = client.get(format!("{}/v1/health", spec.base)).timeout(timeout).send().await;
    match health {
        Err(e) => return (false, format!("Cannot reach the server: {}", describe_error(e))),
        Ok(r) if r.status().is_redirection() => {
            return (false, format!("The server redirected the request (HTTP {}). Check the address.", r.status().as_u16()));
        }
        Ok(r) if !r.status().is_success() => {
            return (false, format!("The server answered HTTP {}. Is this an ntfy server?", r.status().as_u16()));
        }
        Ok(_) => {}
    }
    let Some(topic) = spec.server.topics.iter().find(|t| t.enabled).or(spec.server.topics.first()) else {
        return (true, "The server is up. Add a topic to test access to it.".into());
    };
    let req =
        apply_auth(client.get(format!("{}/{}/json?poll=1&since=latest", spec.base, topic.name)), &spec.server, spec.secret.as_deref())
            .timeout(timeout);
    match req.send().await {
        Err(e) => (false, format!("Cannot read the topic: {}", describe_error(e))),
        Ok(r) if r.status().is_success() => (true, "Connected. The server is up and the topic can be read.".into()),
        Ok(r) if matches!(r.status().as_u16(), 401 | 403) => {
            (false, format!("The server is up, but refused the sign-in (HTTP {}). Check the token or password.", r.status().as_u16()))
        }
        Ok(r) => (false, format!("The server is up, but the topic answered HTTP {}.", r.status().as_u16())),
    }
}

/// "Send test message": publishes a short message to one topic. Everyone subscribed to it will see it.
pub async fn send_test(spec: SubscribeSpec, topic: String, timing: Timing) -> (bool, String) {
    let client = match build_client(&timing) {
        Ok(c) => c,
        Err(e) => return (false, format!("Cannot start the network client: {e}")),
    };
    let req = apply_auth(client.post(format!("{}/{}", spec.base, topic)), &spec.server, spec.secret.as_deref())
        .header("Title", "ntfy-tray test")
        .body("This is a test message from ntfy-tray.")
        .timeout(Duration::from_secs(10));
    match req.send().await {
        Err(e) => (false, format!("Could not send: {}", describe_error(e))),
        Ok(r) if r.status().is_success() => (true, "Test message sent.".into()),
        Ok(r) if matches!(r.status().as_u16(), 401 | 403) => {
            (false, format!("The server refused it (HTTP {}). This sign-in may not be allowed to publish.", r.status().as_u16()))
        }
        Ok(r) => (false, format!("The server answered HTTP {}.", r.status().as_u16())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Topic;
    use std::net::SocketAddr;
    use std::sync::Mutex;
    use std::sync::mpsc::{Receiver, channel};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // ---------- a fake ntfy server ----------

    #[derive(Clone)]
    struct Script {
        status: u16,
        /// (delay before sending, bytes)
        chunks: Vec<(u64, Vec<u8>)>,
        /// Keep the connection open (silent) after the chunks instead of ending it.
        hang: bool,
    }

    impl Script {
        fn lines(lines: &[String]) -> Self {
            Self { status: 200, chunks: lines.iter().map(|l| (0, format!("{l}\n").into_bytes())).collect(), hang: true }
        }
        fn status(code: u16) -> Self {
            Self { status: code, chunks: vec![], hang: false }
        }
    }

    struct Fake {
        addr: SocketAddr,
        requests: Arc<Mutex<Vec<String>>>,
    }

    impl Fake {
        fn base(&self) -> String {
            format!("http://{}", self.addr)
        }
        fn heads(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    async fn serve(scripts: Vec<Script>) -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs = requests.clone();
        tokio::spawn(async move {
            let mut n = 0;
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let script = scripts[n.min(scripts.len() - 1)].clone();
                n += 1;
                let reqs = reqs.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(k) => head.extend_from_slice(&buf[..k]),
                        }
                    }
                    reqs.lock().unwrap().push(String::from_utf8_lossy(&head).to_string());
                    if script.status != 200 {
                        let extra = if (300..400).contains(&script.status) { "Location: http://127.0.0.1:1/elsewhere\r\n" } else { "" };
                        let _ = sock
                            .write_all(
                                format!("HTTP/1.1 {} X\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n", script.status).as_bytes(),
                            )
                            .await;
                        return;
                    }
                    let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").await;
                    for (delay, bytes) in &script.chunks {
                        tokio::time::sleep(Duration::from_millis(*delay)).await;
                        let mut out = format!("{:x}\r\n", bytes.len()).into_bytes();
                        out.extend_from_slice(bytes);
                        out.extend_from_slice(b"\r\n");
                        if sock.write_all(&out).await.is_err() {
                            return;
                        }
                    }
                    if script.hang {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                    } else {
                        let _ = sock.write_all(b"0\r\n\r\n").await;
                    }
                });
            }
        });
        Fake { addr, requests }
    }

    fn msg(id: &str, topic: &str, text: &str, priority: i64, time: i64) -> String {
        format!(r#"{{"id":"{id}","time":{time},"event":"message","topic":"{topic}","message":"{text}","priority":{priority}}}"#)
    }

    // ---------- a notifier that records ----------

    #[derive(Default)]
    struct Recorder {
        shown: Mutex<Vec<String>>,
        summaries: Mutex<Vec<usize>>,
    }
    impl Notifier for Recorder {
        fn notify(&self, n: &Note) {
            self.shown.lock().unwrap().push(n.message.clone());
        }
        fn summary(&self, c: usize) {
            self.summaries.lock().unwrap().push(c);
        }
    }

    struct Rig {
        sh: Arc<Shared>,
        rec: Arc<Recorder>,
        rx: Receiver<CoreEvent>,
        cancel: CancellationToken,
    }

    fn fast() -> Timing {
        Timing {
            backoff_unit: Duration::from_millis(20),
            idle_timeout: Duration::from_millis(400),
            auth_retry: Duration::from_millis(100),
            healthy_after: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(2),
            header_timeout: Duration::from_secs(5),
            toast_burst: 4,
            toast_window: Duration::from_millis(300),
        }
    }

    fn rig(timing: Timing) -> Rig {
        let rec = Arc::new(Recorder::default());
        let (tx, rx) = channel();
        let sh = Arc::new(Shared {
            notifier: rec.clone(),
            events: tx,
            wake: Arc::new(|| {}),
            paused: Arc::new(AtomicBool::new(false)),
            state: Arc::new(StateStore::in_memory()),
            timing,
        });
        Rig { sh, rec, rx, cancel: CancellationToken::new() }
    }

    fn spec(base: String, topics: &[(&str, u8)], auth: AuthKind, secret: Option<&str>) -> SubscribeSpec {
        SubscribeSpec {
            server: Server {
                id: "srv".into(),
                name: "Home".into(),
                url: base.clone(),
                auth,
                username: "me".into(),
                enabled: true,
                topics: topics.iter().map(|(n, p)| Topic { name: n.to_string(), enabled: true, min_priority: *p }).collect(),
            },
            base,
            secret: secret.map(str::to_string),
        }
    }

    impl Rig {
        fn start(&self, spec: SubscribeSpec) -> tokio::task::JoinHandle<()> {
            tokio::spawn(run(spec, self.sh.clone(), self.cancel.clone()))
        }

        /// Collects events until `done` says so, or fails after 5 seconds.
        async fn collect_until(&self, mut done: impl FnMut(&[CoreEvent]) -> bool) -> Vec<CoreEvent> {
            let mut got = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                while let Ok(ev) = self.rx.try_recv() {
                    got.push(ev);
                }
                if done(&got) {
                    return got;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("timed out; events so far: {got:?}");
        }
    }

    fn notes(evs: &[CoreEvent]) -> Vec<String> {
        evs.iter().filter_map(|e| if let CoreEvent::Note(n) = e { Some(n.message.clone()) } else { None }).collect()
    }

    // ---------- tests ----------

    #[tokio::test]
    async fn messages_arrive_across_chunk_boundaries_and_everything_else_is_ignored() {
        let now = now_unix();
        let a = msg("m1", "alerts", "first", 3, now);
        let (a1, a2) = a.split_at(20);
        let script = Script {
            status: 200,
            hang: true,
            chunks: vec![
                (0, br#"{"id":"o1","event":"open","topic":"alerts,other","time":1}"#.iter().copied().chain(*b"\n").collect()),
                (0, a1.as_bytes().to_vec()),
                (30, format!("{a2}\n").into_bytes()),
                (0, b"{\"id\":\"k1\",\"event\":\"keepalive\"}\nnot json at all\n".to_vec()),
                (0, format!("{}\n", msg("m1", "alerts", "first", 3, now)).into_bytes()), // duplicate id
                (0, format!("{}\n", msg("m2", "unsubscribed", "elsewhere", 3, now)).into_bytes()),
                (0, format!("{}\n", msg("m3", "other", "second", 3, now)).into_bytes()),
            ],
        };
        let fake = serve(vec![script]).await;
        let rig = rig(fast());
        rig.start(spec(fake.base(), &[("alerts", 1), ("other", 1)], AuthKind::None, None));
        let evs = rig.collect_until(|e| notes(e).len() >= 2).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(notes(&evs), ["first", "second"]);
        assert_eq!(*rig.rec.shown.lock().unwrap(), ["first", "second"]);
        assert!(evs.iter().any(|e| matches!(e, CoreEvent::Status { status: ConnStatus::Connected, .. })));
        let head = fake.heads().remove(0);
        assert!(head.starts_with("GET /alerts,other/json?since="), "{head}");
        rig.cancel.cancel();
    }

    #[tokio::test]
    async fn after_a_drop_it_reconnects_asking_for_everything_since_the_last_message() {
        // Messages are stamped at or after the moment the stream started, so these are a few seconds ahead of now.
        let t = now_unix() + 10;
        let first = Script { status: 200, chunks: vec![(0, format!("{}\n", msg("m1", "alerts", "one", 3, t)).into_bytes())], hang: false };
        let second = Script::lines(&[msg("m2", "alerts", "two", 3, t + 5)]);
        let fake = serve(vec![first, second]).await;
        let rig = rig(fast());
        rig.start(spec(fake.base(), &[("alerts", 1)], AuthKind::None, None));
        let evs = rig.collect_until(|e| notes(e).len() >= 2).await;
        assert_eq!(notes(&evs), ["one", "two"]);
        let heads = fake.heads();
        assert!(heads[1].starts_with(&format!("GET /alerts/json?since={t} ")), "{}", heads[1]);
        assert!(evs.iter().any(|e| matches!(e, CoreEvent::Status { status: ConnStatus::Retrying { .. }, .. })));
        rig.cancel.cancel();
    }

    #[tokio::test]
    async fn a_silent_connection_is_dropped_and_retried() {
        let silent = Script { status: 200, chunks: vec![], hang: true };
        let live = Script::lines(&[msg("m1", "alerts", "back", 3, now_unix())]);
        let fake = serve(vec![silent, live]).await;
        let rig = rig(fast());
        rig.start(spec(fake.base(), &[("alerts", 1)], AuthKind::None, None));
        let evs = rig.collect_until(|e| !notes(e).is_empty()).await;
        assert_eq!(notes(&evs), ["back"]);
        assert!(
            evs.iter()
                .any(|e| matches!(e, CoreEvent::Status { status: ConnStatus::Retrying { reason, .. }, .. } if reason.contains("quiet")))
        );
        rig.cancel.cancel();
    }

    #[tokio::test]
    async fn a_refused_sign_in_is_reported_as_such_and_retried_slowly() {
        let fake = serve(vec![Script::status(401)]).await;
        let rig = rig(fast());
        rig.start(spec(fake.base(), &[("alerts", 1)], AuthKind::Token, Some("tk_x")));
        let evs = rig
            .collect_until(|e| e.iter().any(|x| matches!(x, CoreEvent::Status { status: ConnStatus::AuthRefused { code: 401, .. }, .. })))
            .await;
        assert!(notes(&evs).is_empty());
        rig.cancel.cancel();
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed_and_says_so() {
        let fake = serve(vec![Script::status(302)]).await;
        let rig = rig(fast());
        rig.start(spec(fake.base(), &[("alerts", 1)], AuthKind::Token, Some("tk_x")));
        let evs = rig
            .collect_until(|e| {
                e.iter().any(
                    |x| matches!(x, CoreEvent::Status { status: ConnStatus::Retrying { reason, .. }, .. } if reason.contains("redirect")),
                )
            })
            .await;
        assert!(notes(&evs).is_empty());
        assert_eq!(fake.heads().len().min(1), 1);
        rig.cancel.cancel();
    }

    #[tokio::test]
    async fn the_sign_in_is_sent_only_when_one_is_set_up() {
        for (auth, secret, expect) in [
            (AuthKind::Token, Some("tk_secret"), Some("authorization: bearer tk_secret")),
            (AuthKind::Basic, Some("pw"), Some("authorization: basic ")),
            (AuthKind::None, Some("tk_secret"), None),
            (AuthKind::Token, None, None),
        ] {
            let fake = serve(vec![Script::lines(&[])]).await;
            let rig = rig(fast());
            rig.start(spec(fake.base(), &[("alerts", 1)], auth, secret));
            rig.collect_until(|e| e.iter().any(|x| matches!(x, CoreEvent::Status { status: ConnStatus::Connected, .. }))).await;
            let head = fake.heads().remove(0).to_lowercase();
            match expect {
                Some(h) => assert!(head.contains(h), "{head}"),
                None => assert!(!head.contains("authorization"), "{head}"),
            }
            rig.cancel.cancel();
        }
    }

    #[tokio::test]
    async fn paused_and_low_priority_messages_are_recorded_but_do_not_notify() {
        let now = now_unix();
        let fake = serve(vec![Script::lines(&[msg("m1", "alerts", "quiet", 2, now), msg("m2", "alerts", "loud", 4, now)])]).await;
        let rig = rig(fast());
        rig.start(spec(fake.base(), &[("alerts", 3)], AuthKind::None, None));
        let evs = rig.collect_until(|e| notes(e).len() >= 2).await;
        assert_eq!(notes(&evs), ["quiet", "loud"]);
        assert_eq!(*rig.rec.shown.lock().unwrap(), ["loud"]);
        rig.cancel.cancel();

        let fake = serve(vec![Script::lines(&[msg("m3", "alerts", "while paused", 5, now)])]).await;
        let rig = self::rig(fast());
        rig.sh.paused.store(true, Ordering::Relaxed);
        rig.start(spec(fake.base(), &[("alerts", 1)], AuthKind::None, None));
        let evs = rig.collect_until(|e| !notes(e).is_empty()).await;
        assert_eq!(notes(&evs), ["while paused"]);
        assert!(rig.rec.shown.lock().unwrap().is_empty());
        rig.cancel.cancel();
    }

    #[tokio::test]
    async fn a_message_stamped_in_the_future_cannot_move_the_resume_point_past_now() {
        let far = now_unix() + 86_400 * 365;
        let fake = serve(vec![Script::lines(&[msg("m1", "alerts", "from the future", 3, far)])]).await;
        let rig = rig(fast());
        rig.start(spec(fake.base(), &[("alerts", 1)], AuthKind::None, None));
        let evs = rig.collect_until(|e| !notes(e).is_empty()).await;
        let since = rig.sh.state.since("srv").unwrap();
        assert!(since <= now_unix() + 61, "{since}");
        let CoreEvent::Note(n) = evs.iter().find(|e| matches!(e, CoreEvent::Note(_))).unwrap() else { unreachable!() };
        assert!(n.time <= now_unix() + 61);
        rig.cancel.cancel();
    }

    #[tokio::test]
    async fn a_message_resent_after_a_restart_is_not_announced_twice() {
        let t = now_unix() - 30;
        let fake = serve(vec![Script::lines(&[msg("m1", "alerts", "already shown", 3, t), msg("m2", "alerts", "fresh", 3, t)])]).await;
        let rig = rig(fast());
        // What the last run left behind: it had shown m1, stamped at second `t`.
        rig.sh.state.record("srv", t, Some("m1"));
        rig.start(spec(fake.base(), &[("alerts", 1)], AuthKind::None, None));
        let evs = rig.collect_until(|e| !notes(e).is_empty()).await;
        assert_eq!(notes(&evs), ["fresh"]);
        assert_eq!(*rig.rec.shown.lock().unwrap(), ["fresh"]);
        rig.cancel.cancel();
    }

    #[tokio::test]
    async fn a_burst_raises_a_few_notifications_and_then_one_summary() {
        let now = now_unix();
        let lines: Vec<String> = (0..10).map(|i| msg(&format!("b{i}"), "alerts", &format!("m{i}"), 3, now)).collect();
        let fake = serve(vec![Script::lines(&lines)]).await;
        let rig = rig(fast());
        rig.start(spec(fake.base(), &[("alerts", 1)], AuthKind::None, None));
        let evs = rig.collect_until(|e| notes(e).len() >= 10).await;
        assert_eq!(notes(&evs).len(), 10);
        let deadline = Instant::now() + Duration::from_secs(3);
        while rig.rec.summaries.lock().unwrap().is_empty() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(rig.rec.shown.lock().unwrap().len(), 4);
        assert_eq!(*rig.rec.summaries.lock().unwrap(), [6]);
        rig.cancel.cancel();
    }

    #[tokio::test]
    async fn stopping_ends_the_task_promptly() {
        let fake = serve(vec![Script::lines(&[])]).await;
        let rig = rig(fast());
        let handle = rig.start(spec(fake.base(), &[("alerts", 1)], AuthKind::None, None));
        rig.collect_until(|e| e.iter().any(|x| matches!(x, CoreEvent::Status { status: ConnStatus::Connected, .. }))).await;
        rig.cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), handle).await.expect("task did not stop").unwrap();
    }

    #[tokio::test]
    async fn a_server_that_never_answers_is_given_up_on_and_retried() {
        // Accepts the connection, then says nothing at all.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let _keep = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });
        let timing = Timing { header_timeout: Duration::from_millis(300), ..fast() };
        let rig = rig(timing);
        rig.start(spec(format!("http://127.0.0.1:{port}"), &[("alerts", 1)], AuthKind::None, None));
        let evs = rig
            .collect_until(|e| {
                e.iter().any(
                    |x| matches!(x, CoreEvent::Status { status: ConnStatus::Retrying { reason, .. }, .. } if reason.contains("too long")),
                )
            })
            .await;
        assert!(!evs.iter().any(|e| matches!(e, CoreEvent::Status { status: ConnStatus::Connected, .. })));
        rig.cancel.cancel();
    }

    #[tokio::test]
    async fn an_unreachable_server_is_described_without_its_address() {
        let rig = rig(fast());
        rig.start(spec("http://127.0.0.1:1".into(), &[("secret-topic-name", 1)], AuthKind::None, None));
        let evs = rig.collect_until(|e| e.iter().any(|x| matches!(x, CoreEvent::Status { status: ConnStatus::Retrying { .. }, .. }))).await;
        let text = format!("{evs:?}");
        assert!(!text.contains("secret-topic-name"), "{text}");
        assert!(text.contains("cannot reach"), "{text}");
        rig.cancel.cancel();
    }

    #[tokio::test]
    async fn test_connection_and_test_message_report_in_plain_words() {
        // The fake answers every request with 200 and an empty body, which is enough for these two.
        let fake = serve(vec![Script { status: 200, chunks: vec![], hang: false }]).await;
        let (ok, text) = check_server(spec(fake.base(), &[("alerts", 1)], AuthKind::None, None), fast()).await;
        assert!(ok, "{text}");
        let (ok, text) = send_test(spec(fake.base(), &[("alerts", 1)], AuthKind::None, None), "alerts".into(), fast()).await;
        assert!(ok, "{text}");
        assert!(fake.heads().iter().any(|h| h.starts_with("POST /alerts ")));

        let denied = serve(vec![Script::status(403)]).await;
        let (ok, text) = send_test(spec(denied.base(), &[("alerts", 1)], AuthKind::None, None), "alerts".into(), fast()).await;
        assert!(!ok && text.contains("403"), "{text}");
        let (ok, text) = check_server(spec("http://127.0.0.1:1".into(), &[], AuthKind::None, None), fast()).await;
        assert!(!ok && text.contains("Cannot reach"), "{text}");
    }

    #[test]
    fn a_spec_never_prints_its_secret() {
        let s = spec("http://x".into(), &[("t", 1)], AuthKind::Token, Some("tk_supersecret"));
        let shown = format!("{s:?}");
        assert!(!shown.contains("tk_supersecret") && !shown.contains("\"t\""), "{shown}");
        assert!(shown.contains("<hidden>"));
    }

    #[test]
    fn clamping_and_the_seen_set() {
        assert_eq!(clamp_time(100, 1000), 100);
        assert_eq!(clamp_time(10_000, 1000), 1060);
        let mut s = Seen::new(2);
        assert!(s.insert("a") && s.insert("b") && !s.insert("a"));
        assert!(s.insert("c"));
        assert!(s.insert("a"), "the oldest id was forgotten once the set was full");
    }
}
