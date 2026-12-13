//! One planner thread per target: it resolves the host, starts a round every interval and
//! reports the rounds in the order they started.
//!
//! Each round runs on a worker thread with its own probe backend (its own ICMP handle or
//! socket), so rounds overlap: a short interval holds even when silent hops keep every round
//! waiting for the timeout. Workers are opened only when all others are busy, up to what the
//! longest possible round needs at the current interval.

use crate::budget::{BudgetShare, ProbeBudget};
use crate::probe::{new_prober, HopSample, Prober, ReplyKind, RoundSpec, MAX_TTL};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How often a hostname is resolved again, so targets behind dynamic DNS are followed.
const RESOLVE_EVERY: Duration = Duration::from_secs(300);
/// Wait before a failed re-resolve is tried again; the old address is probed meanwhile.
const RESOLVE_RETRY: Duration = Duration::from_secs(30);
/// Shortest pause between round starts, so a zero interval cannot flood the network.
pub const MIN_INTERVAL: Duration = Duration::from_millis(50);
/// Most rounds of one target in flight at once, whatever the interval.
const MAX_IN_FLIGHT: usize = 16;
/// A spare worker idle for this long is closed.
const IDLE_WORKER: Duration = Duration::from_secs(30);
/// What a round may take on top of its sends and its timeout before the backend gives up.
const ROUND_SLACK: Duration = Duration::from_millis(500);
/// A round that took this much longer than it can: the computer slept or the clock jumped while
/// it was out. It measured nothing and is not reported.
const SLEPT_MARGIN: Duration = Duration::from_secs(5);
/// While the destination has never answered, rounds go this many TTLs past the deepest router
/// that answered, not to `max_ttl`: a target that keeps silent would send 30 probes every round.
const SILENT_PAST: u8 = 2;

#[derive(Debug, Clone)]
pub struct MonitorConfig {
    pub host: String,
    /// Pause between round starts; `MonitorHandle::set_interval` changes it on the go.
    pub interval: Duration,
    /// How long a round waits for its slowest probe. Rounds overlap, so it may exceed `interval`.
    pub timeout: Duration,
    pub max_ttl: u8,
    pub payload: u16,
    pub send_gap: Duration,
    /// While the destination keeps not answering, how often a round goes to `max_ttl` instead of
    /// stopping at the known length: the route may have grown past a router that keeps silent.
    pub full_round_every: Duration,
}

impl MonitorConfig {
    pub fn new(host: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            interval: Duration::from_millis(2500),
            timeout: Duration::from_millis(2000),
            max_ttl: 30,
            payload: 32,
            send_gap: Duration::from_millis(25),
            full_round_every: Duration::from_secs(60),
        }
    }
}

/// Opens a probe backend. A monitor opens one per round in flight.
pub type ProberFactory = Box<dyn Fn() -> io::Result<Box<dyn Prober>> + Send>;

/// Looks a host up. Shared, so one resolver can serve every monitor of an app.
pub type Resolver = Arc<dyn Fn(&str) -> io::Result<Ipv4Addr> + Send + Sync>;

/// How a monitor starts; `spawn_monitor` takes the defaults. Write it as
/// `MonitorOptions { paused: true, ..Default::default() }`, so new fields do not break callers.
#[derive(Default)]
pub struct MonitorOptions {
    /// Start paused: no probe goes out until `set_paused(false)`.
    pub paused: bool,
    /// Probe backend; `None` is the platform one (`probe::new_prober`). Tests pass a fake.
    pub prober: Option<ProberFactory>,
    /// Host lookups; `None` is `resolve_v4`, the system resolver. The simulated network
    /// (`crate::sim`) passes its own, so no DNS query leaves the computer either.
    pub resolve: Option<Resolver>,
    /// Probes a second shared with the other monitors of the app; `None` sends without a limit.
    /// A round that finds too few is not sent (a gap, not loss).
    pub budget: Option<Arc<ProbeBudget>>,
    /// The first round starts this long after the monitor, so targets started together do not
    /// send their rounds at the same moment. At most one interval.
    pub phase: Duration,
}

/// What a round was sent with. Only ICMP echo exists for now; TCP and UDP come later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProbeKind {
    #[default]
    Icmp,
}

impl ProbeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ProbeKind::Icmp => "icmp",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "icmp" => Some(ProbeKind::Icmp),
            _ => None,
        }
    }
}

/// Everything one round found on the way to the target.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoundRecord {
    /// When the round started, ms since the Unix epoch.
    pub ts_ms: i64,
    #[serde(default)]
    pub probe: ProbeKind,
    pub dst: IpAddr,
    /// TTL of the destination: where it answered, or where it is expected when it did not.
    pub path_len: u8,
    /// The destination answered in this round.
    pub reached: bool,
    /// One sample per TTL, `hops[i].ttl == i + 1`.
    pub hops: Vec<HopSample>,
}

impl RoundRecord {
    pub fn hop(&self, ttl: u8) -> Option<&HopSample> {
        let i = (ttl as usize).checked_sub(1)?;
        match self.hops.get(i) {
            Some(h) if h.ttl == ttl => Some(h),
            _ => self.hops.iter().find(|h| h.ttl == ttl),
        }
    }

    /// The destination's answer, or `None` when it was lost this round.
    pub fn destination(&self) -> Option<&HopSample> {
        if self.reached {
            self.hop(self.path_len)
        } else {
            None
        }
    }
}

#[derive(Debug)]
pub enum MonitorEvent {
    Round(RoundRecord),
    Error(String),
}

pub struct MonitorHandle {
    ctl: Sender<Msg>,
    thread: Option<JoinHandle<()>>,
}

impl MonitorHandle {
    /// Asks the monitor to finish: no new round starts, rounds in flight are still reported,
    /// then the thread ends. Does not wait for it.
    pub fn stop(&self) {
        let _ = self.ctl.send(Msg::Stop);
    }

    /// Stops sending probes until resumed; the thread stays. Rounds already in flight are
    /// still reported. After a resume the next round starts one interval after the last one,
    /// or at once if that time has passed.
    pub fn set_paused(&self, paused: bool) {
        let _ = self.ctl.send(Msg::Pause(paused));
    }

    /// Changes the pause between round starts from the next round on: the next round starts
    /// one new interval after the last one, or at once if that time has passed.
    /// Values below `MIN_INTERVAL` are raised to it.
    pub fn set_interval(&self, interval: Duration) {
        let _ = self.ctl.send(Msg::Interval(interval));
    }

    /// Stops the monitor and waits until the rounds in flight are reported.
    pub fn stop_and_join(mut self) {
        self.stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for MonitorHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn spawn_monitor<F>(cfg: MonitorConfig, on_event: F) -> io::Result<MonitorHandle>
where
    F: FnMut(MonitorEvent) + Send + 'static,
{
    spawn_monitor_with(cfg, MonitorOptions::default(), on_event)
}

/// `spawn_monitor` with start options: start paused, or use another probe backend.
pub fn spawn_monitor_with<F>(
    cfg: MonitorConfig,
    opts: MonitorOptions,
    on_event: F,
) -> io::Result<MonitorHandle>
where
    F: FnMut(MonitorEvent) + Send + 'static,
{
    let (ctl, rx) = channel();
    let tx = ctl.clone();
    let thread = std::thread::Builder::new()
        .name(format!("probe {}", cfg.host))
        .spawn(move || Planner::new(cfg, opts, tx, rx, on_event).run())?;
    Ok(MonitorHandle {
        ctl,
        thread: Some(thread),
    })
}

enum Msg {
    Stop,
    Pause(bool),
    Interval(Duration),
    Resolved(Result<Ipv4Addr, String>),
    Done(Done),
}

/// A round handed to a worker.
struct Job {
    seq: u64,
    ts_ms: i64,
    spec: RoundSpec,
}

/// A round back from a worker.
struct Done {
    seq: u64,
    worker: u64,
    ts_ms: i64,
    dst: Ipv4Addr,
    max_ttl: u8,
    /// From the start of the round to its result, by the steady clock or the wall clock,
    /// whichever says longer (the steady clock may stand still while the computer sleeps).
    took: Duration,
    result: io::Result<Vec<HopSample>>,
}

struct Worker {
    id: u64,
    jobs: Sender<Job>,
    thread: JoinHandle<()>,
    busy: bool,
    idle_since: Instant,
}

struct Planner<F> {
    cfg: MonitorConfig,
    make_prober: ProberFactory,
    resolve: Resolver,
    on_event: F,
    /// Handed to workers and lookups, which answer through `rx`.
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    interval: Duration,
    paused: bool,
    stopping: bool,
    /// Planned start of the next round.
    next_at: Instant,
    /// Planned start of the last round.
    last_at: Option<Instant>,
    dst: Option<Ipv4Addr>,
    /// The host is an IPv4 address: nothing to look up.
    literal: bool,
    /// When to look the host up again; `None` while a lookup runs.
    resolve_at: Option<Instant>,
    /// Where rounds can stop, learned from the rounds reported so far.
    path_len: Option<u8>,
    /// While `path_len` is unknown: the deepest TTL that answered (0: none did), from the last
    /// full round and any deeper answer since. Rounds then stop `SILENT_PAST` TTLs past it.
    deepest: Option<u8>,
    /// This monitor's part of the probes a second of all monitors.
    budget: Option<BudgetShare>,
    /// Rounds in a row that did not reach the destination.
    lost_streak: u32,
    /// With `LOST_BEFORE_FULL_ROUND` lost rounds in a row, a round goes the full depth from this
    /// time on: `full_round_every` after the last round that reached it or went that deep.
    full_round_at: Instant,
    workers: Vec<Worker>,
    worker_ids: u64,
    next_seq: u64,
    /// Next round to report; finished rounds wait in `finished` until their turn.
    next_out: u64,
    finished: BTreeMap<u64, Done>,
}

impl<F: FnMut(MonitorEvent)> Planner<F> {
    fn new(
        cfg: MonitorConfig,
        opts: MonitorOptions,
        tx: Sender<Msg>,
        rx: Receiver<Msg>,
        on_event: F,
    ) -> Self {
        let now = Instant::now();
        let literal = cfg.host.parse::<Ipv4Addr>().ok();
        let full_round_every = cfg.full_round_every;
        let first_at = now + opts.phase.min(cfg.interval.max(MIN_INTERVAL));
        Self {
            interval: cfg.interval.max(MIN_INTERVAL),
            cfg,
            make_prober: opts.prober.unwrap_or_else(|| Box::new(new_prober)),
            resolve: opts.resolve.unwrap_or_else(|| Arc::new(resolve_v4)),
            on_event,
            tx,
            rx,
            paused: opts.paused,
            stopping: false,
            next_at: first_at,
            last_at: None,
            dst: literal,
            literal: literal.is_some(),
            resolve_at: if literal.is_some() { None } else { Some(now) },
            path_len: None,
            deepest: None,
            budget: opts.budget.as_ref().map(|b| b.share()),
            lost_streak: 0,
            full_round_at: now + full_round_every,
            workers: Vec::new(),
            worker_ids: 0,
            next_seq: 0,
            next_out: 0,
            finished: BTreeMap::new(),
        }
    }

    fn run(mut self) {
        // Open the first backend at once, so a missing permission shows up right away.
        if let Err(e) = self.add_worker() {
            (self.on_event)(MonitorEvent::Error(format!("cannot open ICMP: {e}")));
            return;
        }
        loop {
            let now = Instant::now();
            if !self.paused && !self.stopping {
                self.start_lookup(now);
                if self.dst.is_some() && now >= self.next_at {
                    self.tick(now);
                }
            }
            if self.stopping && self.in_flight() == 0 {
                break;
            }
            let msg = match self.wake_at() {
                Some(at) => {
                    match self
                        .rx
                        .recv_timeout(at.saturating_duration_since(Instant::now()))
                    {
                        Ok(msg) => msg,
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
                None => match self.rx.recv() {
                    Ok(msg) => msg,
                    Err(_) => break,
                },
            };
            self.handle(msg);
        }
        for w in self.workers.drain(..) {
            drop(w.jobs);
            let _ = w.thread.join();
        }
    }

    /// Next time the planner has something to do on its own; `None` waits for a message.
    fn wake_at(&self) -> Option<Instant> {
        if self.paused || self.stopping {
            return None;
        }
        let round = self.dst.map(|_| self.next_at);
        let lookup = self.resolve_at.filter(|_| !self.literal);
        round.into_iter().chain(lookup).min()
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Stop => self.stopping = true,
            Msg::Pause(paused) => {
                if paused == self.paused {
                    return;
                }
                self.paused = paused;
                let now = Instant::now();
                if paused {
                    self.retire_idle(now, Duration::ZERO);
                } else {
                    self.next_at = self.next_at.max(now);
                }
            }
            Msg::Interval(interval) => {
                self.interval = interval.max(MIN_INTERVAL);
                if let Some(last) = self.last_at {
                    self.next_at = (last + self.interval).max(Instant::now());
                }
            }
            Msg::Resolved(result) => self.resolved(result),
            Msg::Done(done) => self.finish(done),
        }
    }

    /// Plans the next round and starts this one on a free worker. A round that finds every
    /// worker busy at the limit is skipped, not delayed.
    fn tick(&mut self, now: Instant) {
        let planned = self.next_at;
        if planned + self.interval > now {
            self.last_at = Some(planned);
            self.next_at = planned + self.interval;
        } else {
            // Far behind (the computer slept or the thread stalled): go on from now, no burst.
            self.last_at = Some(now);
            self.next_at = now + self.interval;
        }
        self.retire_idle(now, IDLE_WORKER);
        let Some(dst) = self.dst else { return };
        let full = self.cfg.max_ttl;
        let due = now >= self.full_round_at;
        let max_ttl = match (self.path_len, self.deepest) {
            // The destination keeps not answering: look past the known length, the route may have
            // grown behind a router that keeps silent. Not after a single lost round: a full round
            // reaches the destination by any of its deeper probes, and the loss would read lower.
            (Some(len), _) if self.lost_streak < LOST_BEFORE_FULL_ROUND || !due => len,
            (Some(_), _) => full,
            // The destination has not answered yet: a little past the deepest router that did,
            // with a full round now and then for a destination that starts answering further on.
            (None, Some(d)) if !due => d.saturating_add(SILENT_PAST).clamp(1, full.max(1)),
            // Nothing known while the first round is out: wait for it, not one more full round.
            (None, None) if self.in_flight() > 0 => return,
            _ => full,
        };
        let Some(w) = self.free_worker() else { return };
        if self
            .budget
            .as_ref()
            .is_some_and(|b| !b.take(u32::from(max_ttl)))
        {
            // Over the probes a second of all targets: this round is a gap, not loss.
            return;
        }
        if max_ttl >= full {
            self.full_round_at = now + self.cfg.full_round_every;
        }
        let job = Job {
            seq: self.next_seq,
            ts_ms: now_ms(),
            spec: RoundSpec {
                dst,
                max_ttl,
                timeout: self.cfg.timeout,
                payload: self.cfg.payload,
                send_gap: self.cfg.send_gap,
            },
        };
        if self.workers[w].jobs.send(job).is_ok() {
            self.workers[w].busy = true;
            self.next_seq += 1;
        } else {
            // The worker thread is gone; forget it.
            let gone = self.workers.swap_remove(w);
            let _ = gone.thread.join();
        }
    }

    fn finish(&mut self, done: Done) {
        let now = Instant::now();
        if let Some(w) = self.workers.iter_mut().find(|w| w.id == done.worker) {
            w.busy = false;
            w.idle_since = now;
        }
        self.finished.insert(done.seq, done);
        while let Some(done) = self.finished.remove(&self.next_out) {
            self.next_out += 1;
            self.report(done);
        }
        if self.paused {
            self.retire_idle(now, Duration::ZERO);
        }
    }

    fn report(&mut self, done: Done) {
        if slept(done.took, &self.cfg, done.max_ttl) {
            // The computer slept or the clock jumped while the round was out: its timeouts are not
            // loss on the path. The gap stays a gap.
            return;
        }
        match done.result {
            Ok(samples) => {
                let record = assemble(done.dst, done.ts_ms, samples);
                // Rounds to an address the host no longer resolves to tell nothing about the path.
                let short = stopped_short(&record, self.cfg.max_ttl.clamp(1, MAX_TTL));
                if self.dst == Some(done.dst) {
                    let answered = record
                        .hops
                        .iter()
                        .rev()
                        .find(|h| h.kind.answered())
                        .map_or(0, |h| h.ttl);
                    self.deepest = Some(if done.max_ttl >= self.cfg.max_ttl {
                        answered
                    } else {
                        self.deepest.unwrap_or(0).max(answered)
                    });
                    self.path_len = next_path_len(self.path_len, &record);
                    if record.reached {
                        self.lost_streak = 0;
                        self.full_round_at = Instant::now() + self.cfg.full_round_every;
                    } else if !short {
                        self.lost_streak += 1;
                    }
                }
                if !short {
                    (self.on_event)(MonitorEvent::Round(record));
                }
            }
            Err(e) => (self.on_event)(MonitorEvent::Error(format!(
                "probe to {} failed: {e}",
                done.dst
            ))),
        }
    }

    /// Looks the host up in the background when it is time, so a slow DNS server does not
    /// hold rounds back.
    fn start_lookup(&mut self, now: Instant) {
        if self.literal || self.resolve_at.is_none_or(|at| now < at) {
            return;
        }
        self.resolve_at = None;
        let (host, tx, resolve) = (self.cfg.host.clone(), self.tx.clone(), self.resolve.clone());
        let spawned = std::thread::Builder::new()
            .name(format!("resolve {host}"))
            .spawn(move || {
                let _ = tx.send(Msg::Resolved(resolve(&host).map_err(|e| e.to_string())));
            });
        if let Err(e) = spawned {
            self.resolved(Err(e.to_string()));
        }
    }

    fn resolved(&mut self, result: Result<Ipv4Addr, String>) {
        let now = Instant::now();
        match result {
            Ok(ip) => {
                if self.dst != Some(ip) {
                    self.path_len = None;
                    self.deepest = None;
                    self.lost_streak = 0;
                }
                self.dst = Some(ip);
                self.resolve_at = Some(now + RESOLVE_EVERY);
            }
            Err(e) if self.dst.is_none() => {
                (self.on_event)(MonitorEvent::Error(format!(
                    "cannot resolve {}: {e}",
                    self.cfg.host
                )));
                let retry = self
                    .interval
                    .clamp(Duration::from_secs(1), Duration::from_secs(10));
                self.resolve_at = Some(now + retry);
            }
            // Keep probing the old address.
            Err(_) => self.resolve_at = Some(now + RESOLVE_RETRY),
        }
    }

    fn in_flight(&self) -> usize {
        self.workers.iter().filter(|w| w.busy).count()
    }

    /// Rounds that may be in flight at once: as many as the longest possible round needs at
    /// this interval, plus one.
    fn max_in_flight(&self) -> usize {
        let ttl = u32::from(self.cfg.max_ttl.clamp(1, MAX_TTL));
        let longest = self.cfg.send_gap * ttl + self.cfg.timeout + ROUND_SLACK;
        let rounds = longest.as_nanos().div_ceil(self.interval.as_nanos().max(1));
        (rounds as usize).saturating_add(1).min(MAX_IN_FLIGHT)
    }

    /// The idle worker used last, or a new one while under the limit.
    fn free_worker(&mut self) -> Option<usize> {
        let idle = (0..self.workers.len())
            .filter(|&i| !self.workers[i].busy)
            .max_by_key(|&i| self.workers[i].idle_since);
        if idle.is_some() {
            return idle;
        }
        if self.workers.len() >= self.max_in_flight() {
            return None;
        }
        match self.add_worker() {
            Ok(i) => Some(i),
            Err(e) => {
                (self.on_event)(MonitorEvent::Error(format!("cannot open ICMP: {e}")));
                None
            }
        }
    }

    fn add_worker(&mut self) -> io::Result<usize> {
        let prober = (self.make_prober)()?;
        let id = self.worker_ids;
        self.worker_ids += 1;
        let (jobs, rx) = channel();
        let done = self.tx.clone();
        let thread = std::thread::Builder::new()
            .name(format!("probe {} #{id}", self.cfg.host))
            .spawn(move || work(id, prober, rx, done))?;
        self.workers.push(Worker {
            id,
            jobs,
            thread,
            busy: false,
            idle_since: Instant::now(),
        });
        Ok(self.workers.len() - 1)
    }

    /// Closes workers idle for at least `min_idle`, longest idle first, keeping one.
    fn retire_idle(&mut self, now: Instant, min_idle: Duration) {
        while self.workers.len() > 1 {
            let Some(i) = (0..self.workers.len())
                .filter(|&i| {
                    let w = &self.workers[i];
                    !w.busy && now.saturating_duration_since(w.idle_since) >= min_idle
                })
                .min_by_key(|&i| self.workers[i].idle_since)
            else {
                break;
            };
            let w = self.workers.swap_remove(i);
            drop(w.jobs);
            let _ = w.thread.join();
        }
    }
}

/// Runs rounds for the planner until it closes the job queue.
fn work(id: u64, mut prober: Box<dyn Prober>, jobs: Receiver<Job>, done: Sender<Msg>) {
    for job in jobs {
        let started = Instant::now();
        // A panicking backend must not leave the planner waiting for this round forever.
        let result = catch_unwind(AssertUnwindSafe(|| prober.round(&job.spec)))
            .unwrap_or_else(|_| Err(io::Error::other("probe backend panicked")));
        let wall = Duration::from_millis(u64::try_from(now_ms() - job.ts_ms).unwrap_or(0));
        let msg = Msg::Done(Done {
            seq: job.seq,
            worker: id,
            ts_ms: job.ts_ms,
            dst: job.spec.dst,
            max_ttl: job.spec.max_ttl,
            took: started.elapsed().max(wall),
            result,
        });
        if done.send(msg).is_err() {
            break;
        }
    }
}

/// Rounds in a row without the destination before a round looks past the known length.
const LOST_BEFORE_FULL_ROUND: u32 = 5;

/// The round took much longer than its sends and its timeout allow: the computer slept or the
/// clock jumped while it was out.
fn slept(took: Duration, cfg: &MonitorConfig, max_ttl: u8) -> bool {
    took > cfg.send_gap * u32::from(max_ttl) + cfg.timeout + ROUND_SLACK + SLEPT_MARGIN
}

/// Where the next round can stop: at the destination, once it answered.
pub(crate) fn next_path_len(known: Option<u8>, record: &RoundRecord) -> Option<u8> {
    if record.reached {
        Some(record.path_len)
    } else if record
        .hops
        .last()
        .is_some_and(|h| h.kind == ReplyKind::TimeExceeded)
    {
        // The deepest probe still expired on the way: the route got longer.
        None
    } else {
        known
    }
}

/// The deepest probe expired on the way in a round that stopped at the known length: the route
/// is longer now, and the round could not have reached the destination. It says nothing about
/// loss, so it is not reported; the next round goes the full depth.
fn stopped_short(record: &RoundRecord, max_ttl: u8) -> bool {
    !record.reached
        && record.path_len < max_ttl
        && record
            .hops
            .last()
            .is_some_and(|h| h.kind == ReplyKind::TimeExceeded)
}

/// Cuts a round at the destination. Probes with a larger TTL reach the destination too
/// and add nothing. A round that did not reach it ends one silent slot after the last hop
/// that answered, or at a router that says the destination is unreachable; the statistics
/// count its probes to the hops from that end to the destination as lost
/// (`stats::lost_past_end`).
pub(crate) fn assemble(dst: Ipv4Addr, ts_ms: i64, mut samples: Vec<HopSample>) -> RoundRecord {
    samples.sort_by_key(|s| s.ttl);
    let end = samples
        .iter()
        .position(|s| matches!(s.kind, ReplyKind::Echo | ReplyKind::Unreachable));
    let (path_len, reached) = match end {
        Some(i) => (samples[i].ttl, samples[i].kind == ReplyKind::Echo),
        None => {
            // Nothing reached the end: keep one silent slot after the last hop that answered.
            let probed = samples.last().map_or(1, |s| s.ttl);
            let last_answered = samples
                .iter()
                .rev()
                .find(|s| s.kind.answered())
                .map_or(0, |s| s.ttl);
            ((last_answered + 1).min(probed), false)
        }
    };
    samples.truncate(path_len as usize);
    RoundRecord {
        ts_ms,
        probe: ProbeKind::Icmp,
        dst: IpAddr::V4(dst),
        path_len,
        reached,
        hops: samples,
    }
}

pub fn resolve_v4(host: &str) -> io::Result<Ipv4Addr> {
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        return Ok(ip);
    }
    (host, 0)
        .to_socket_addrs()?
        .find_map(|a| match a.ip() {
            IpAddr::V4(v4) => Some(v4),
            IpAddr::V6(_) => None,
        })
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no IPv4 address"))
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::sleep;

    // The tests run on real time. A CI machine can wake a sleeping thread tens of milliseconds
    // late, close to 100 ms at times (the macOS runner of GitHub Actions in December 2026), so the
    // checks leave room for that: wider bounds, a little more time, or counts compared with each
    // other rather than with the clock.

    const HOST: &str = "10.0.0.9";
    const PATH: u8 = 4;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// What the fake backend saw, shared with the test.
    #[derive(Default)]
    struct Seen {
        starts: Vec<Instant>,
        max_ttls: Vec<u8>,
        opened: usize,
        live: usize,
        peak: usize,
    }

    type Delay = Arc<dyn Fn(usize) -> Duration + Send + Sync>;

    /// A path of `PATH` hops that all answer; round `k` (from 0) takes `delay(k)` and carries
    /// `k + 1` in every RTT, in ms, so the test can tell rounds apart.
    struct Fake {
        seen: Arc<Mutex<Seen>>,
        delay: Delay,
    }

    impl Prober for Fake {
        fn round(&mut self, spec: &RoundSpec) -> io::Result<Vec<HopSample>> {
            let k = {
                let mut s = self.seen.lock().unwrap();
                s.starts.push(Instant::now());
                s.max_ttls.push(spec.max_ttl);
                s.live += 1;
                s.peak = s.peak.max(s.live);
                s.starts.len() - 1
            };
            sleep((self.delay)(k));
            self.seen.lock().unwrap().live -= 1;
            Ok((1..=spec.max_ttl)
                .map(|ttl| {
                    let (kind, addr) = if ttl < PATH {
                        (ReplyKind::TimeExceeded, Ipv4Addr::new(10, 0, 0, ttl))
                    } else {
                        (ReplyKind::Echo, spec.dst)
                    };
                    HopSample {
                        ttl,
                        kind,
                        addr: Some(IpAddr::V4(addr)),
                        rtt_us: Some((k as u32 + 1) * 1000),
                    }
                })
                .collect())
        }
    }

    struct Run {
        handle: MonitorHandle,
        seen: Arc<Mutex<Seen>>,
        rounds: Arc<Mutex<Vec<RoundRecord>>>,
        errors: Arc<Mutex<Vec<String>>>,
    }

    impl Run {
        fn starts(&self) -> Vec<Instant> {
            self.seen.lock().unwrap().starts.clone()
        }
    }

    /// At most `(8 * 0 + 400 + 500) / interval + 1` rounds in flight: 10 at 100 ms.
    fn start(
        interval_ms: u64,
        paused: bool,
        delay: impl Fn(usize) -> Duration + Send + Sync + 'static,
    ) -> Run {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let delay: Delay = Arc::new(delay);
        let s = seen.clone();
        let prober: ProberFactory = Box::new(move || {
            s.lock().unwrap().opened += 1;
            let fake = Fake {
                seen: s.clone(),
                delay: delay.clone(),
            };
            Ok(Box::new(fake) as Box<dyn Prober>)
        });
        let mut cfg = MonitorConfig::new(HOST);
        cfg.interval = ms(interval_ms);
        cfg.timeout = ms(400);
        cfg.send_gap = Duration::ZERO;
        cfg.max_ttl = 8;
        let rounds = Arc::new(Mutex::new(Vec::new()));
        let errors = Arc::new(Mutex::new(Vec::new()));
        let (r, e) = (rounds.clone(), errors.clone());
        let opts = MonitorOptions {
            paused,
            prober: Some(prober),
            ..Default::default()
        };
        let handle = spawn_monitor_with(cfg, opts, move |ev| match ev {
            MonitorEvent::Round(x) => r.lock().unwrap().push(x),
            MonitorEvent::Error(m) => e.lock().unwrap().push(m),
        })
        .unwrap();
        Run {
            handle,
            seen,
            rounds,
            errors,
        }
    }

    /// Round starts keep the cadence of a 100 ms interval: in order, no long stall, about 100 ms apart on
    /// average. A late start is followed by an early one (the schedule catches up), so on a busy machine a
    /// single gap can be well under the interval; a start an interval late or more moves the schedule on
    /// and makes one gap longer. Rounds that waited for each other would be 200 ms apart or more on average.
    fn assert_cadence(gaps_ms: &[f64]) {
        assert!(!gaps_ms.is_empty());
        for g in gaps_ms {
            assert!(*g > 0.0 && *g <= 400.0, "gap {g} ms");
        }
        let mean = gaps_ms.iter().sum::<f64>() / gaps_ms.len() as f64;
        assert!((80.0..=160.0).contains(&mean), "mean gap {mean} ms");
    }

    #[test]
    fn rounds_overlap_to_keep_a_short_interval() {
        // Every round lasts 3.5 intervals, as when silent hops wait for the timeout. The first one
        // comes back at once: until it does, the monitor knows no route and sends nothing more.
        let run = start(100, false, |k| ms(if k == 0 { 5 } else { 350 }));
        sleep(ms(1250));
        let Run {
            handle,
            seen,
            rounds,
            errors,
        } = run;
        handle.stop_and_join();
        let seen = seen.lock().unwrap();
        let n = seen.starts.len();
        // 13 rounds, a few fewer when the planner wakes an interval late and the schedule moves on.
        assert!((8..=14).contains(&n), "{n} rounds in 1.25 s at 100 ms");
        let gaps: Vec<f64> = seen
            .starts
            .windows(2)
            .map(|w| (w[1] - w[0]).as_secs_f64() * 1000.0)
            .collect();
        assert_cadence(&gaps);
        // About four rounds in flight, one more while a round that woke late is still out.
        assert!(
            (3..=6).contains(&seen.peak),
            "{} rounds in flight",
            seen.peak
        );
        // A backend for each round in flight, and at most one more for a round whose end the
        // planner has not heard yet.
        assert!(
            (seen.peak..=seen.peak + 1).contains(&seen.opened),
            "{} backends for {} rounds in flight",
            seen.opened,
            seen.peak
        );
        // Stopping still reports the rounds that were in flight.
        assert_eq!(rounds.lock().unwrap().len(), n);
        assert!(errors.lock().unwrap().is_empty());
    }

    #[test]
    fn rounds_come_out_in_start_order() {
        // Even rounds outlast the next two, so they finish out of order. The first one comes back
        // at once (the monitor waits for it).
        let run = start(100, false, |k| {
            ms(if k == 0 {
                5
            } else if k % 2 == 0 {
                250
            } else {
                20
            })
        });
        sleep(ms(1000));
        run.handle.stop_and_join();
        let rounds = run.rounds.lock().unwrap();
        assert!(rounds.len() >= 6, "{} rounds", rounds.len());
        let order: Vec<u32> = rounds
            .iter()
            .map(|r| r.hops[0].rtt_us.unwrap() / 1000)
            .collect();
        let expected: Vec<u32> = (1..=rounds.len() as u32).collect();
        assert_eq!(order, expected);
        // Stamped with their start, not with the end: the stamps keep the cadence and never go back.
        let gaps: Vec<f64> = rounds
            .windows(2)
            .map(|w| (w[1].ts_ms - w[0].ts_ms) as f64)
            .collect();
        assert_cadence(&gaps);
    }

    #[test]
    fn pause_stops_probes_and_keeps_the_thread() {
        // A long interval keeps "at once" apart from "after one interval" on a busy machine.
        let run = start(300, false, |_| ms(10));
        sleep(ms(700));
        run.handle.set_paused(true);
        sleep(ms(50));
        let before = run.starts().len();
        assert!(
            (2..=4).contains(&before),
            "{before} rounds before the pause"
        );
        sleep(ms(700));
        assert_eq!(run.starts().len(), before, "probes went out while paused");

        let resumed = Instant::now();
        run.handle.set_paused(false);
        sleep(ms(600));
        let starts = run.starts();
        assert!(
            starts.len() >= before + 2,
            "{} rounds after resume",
            starts.len() - before
        );
        // The last round was long ago, so the next one starts at once, not an interval later.
        assert!(
            starts[before] - resumed < ms(150),
            "{:?}",
            starts[before] - resumed
        );

        // Counted after the stop: a round can start between the look above and the stop.
        run.handle.stop_and_join();
        let started = run.seen.lock().unwrap().starts.len();
        assert_eq!(run.rounds.lock().unwrap().len(), started);
    }

    #[test]
    fn a_monitor_can_start_paused() {
        let run = start(100, true, |_| ms(5));
        sleep(ms(300));
        assert!(run.starts().is_empty(), "probes went out while paused");
        // The backend is open, so a missing permission would have been reported already.
        assert_eq!(run.seen.lock().unwrap().opened, 1);
        run.handle.set_paused(false);
        sleep(ms(400));
        assert!(run.starts().len() >= 2);
        run.handle.stop_and_join();
    }

    #[test]
    fn interval_changes_from_the_next_round() {
        let run = start(400, false, |_| ms(5));
        sleep(ms(50));
        assert_eq!(run.starts().len(), 1);
        run.handle.set_interval(ms(100));
        sleep(ms(500));
        let starts = run.starts();
        // One new interval after the first round, not the old 400 ms, and the rounds after it 100 ms
        // apart: 6 rounds, 2 at the old interval. Margins allow for a busy machine, where a thread can
        // wake 100 ms late or more.
        assert!(
            starts[1] - starts[0] < ms(350),
            "{:?}",
            starts[1] - starts[0]
        );
        assert!(starts.len() >= 4, "{} rounds", starts.len());

        let changed = Instant::now();
        let n = starts.len();
        run.handle.set_interval(ms(600));
        // The old interval would start about eight rounds in this time, the new one a single round,
        // 600 ms after the one before.
        sleep(ms(850));
        let starts = run.starts();
        assert_eq!(
            starts.len(),
            n + 1,
            "{} rounds after the change",
            starts.len() - n
        );
        let gap = starts[n] - starts[n - 1];
        assert!(gap >= ms(450) && gap <= ms(800), "gap {gap:?}");
        assert!(starts[n] > changed);
        run.handle.stop_and_join();
    }

    #[test]
    fn short_rounds_need_one_backend_and_stop_at_the_destination() {
        // Rounds of 10 ms every 250 ms: a round that wakes 100 ms late is still back long before
        // the next one.
        let run = start(250, false, |_| ms(10));
        sleep(ms(800));
        run.handle.stop_and_join();
        let seen = run.seen.lock().unwrap();
        assert_eq!((seen.opened, seen.peak), (1, 1));
        // The first round probes up to max_ttl, later ones stop where the destination answered.
        assert_eq!(seen.max_ttls[0], 8);
        assert!(
            seen.max_ttls[1..].iter().all(|&t| t == PATH),
            "{:?}",
            seen.max_ttls
        );
        let rounds = run.rounds.lock().unwrap();
        assert!(rounds
            .iter()
            .all(|r| r.reached && r.path_len == PATH && r.hops.len() == PATH as usize));
    }

    #[test]
    fn rounds_in_flight_are_capped() {
        // Rounds hang far past their timeout: ticks are skipped instead of opening more backends.
        // The first round comes back at once and gives the route; the ten after it hang, long
        // enough that none is back before the test is done looking, even on a machine that runs late.
        let run = start(100, false, |k| ms(if k == 0 { 5 } else { 3000 }));
        let t0 = Instant::now();
        while run.starts().len() < 11 {
            assert!(t0.elapsed() < ms(2500), "{} rounds", run.starts().len());
            sleep(ms(20));
        }
        // The ticks after the eleventh round find every backend busy.
        sleep(ms(300));
        {
            let seen = run.seen.lock().unwrap();
            assert_eq!(seen.opened, 10);
            assert_eq!(seen.peak, 10);
            assert_eq!(seen.starts.len(), 11);
        }
        run.handle.stop_and_join();
        assert_eq!(run.rounds.lock().unwrap().len(), 11);
    }

    #[test]
    fn interval_is_never_below_the_floor() {
        let run = start(100, false, |_| ms(5));
        let t0 = Instant::now();
        run.handle.set_interval(Duration::ZERO);
        sleep(ms(500));
        run.handle.stop_and_join();
        let took = t0.elapsed();
        let n = run.seen.lock().unwrap().starts.len();
        // A round every 50 ms at most, after the one that went before the change. A machine that
        // wakes the planner late sends fewer, never more.
        let most = took.as_millis() as usize / 50 + 2;
        assert!((3..=most).contains(&n), "{n} rounds in {took:?}");
    }

    #[test]
    fn a_backend_that_cannot_open_is_reported() {
        let prober: ProberFactory = Box::new(|| {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "no ICMP here",
            ))
        });
        let opts = MonitorOptions {
            prober: Some(prober),
            ..Default::default()
        };
        let (tx, rx) = channel();
        let handle = spawn_monitor_with(MonitorConfig::new(HOST), opts, move |ev| {
            let _ = tx.send(ev);
        })
        .unwrap();
        match rx.recv_timeout(ms(2000)) {
            Ok(MonitorEvent::Error(m)) => assert!(m.contains("no ICMP here"), "{m}"),
            other => panic!("{other:?}"),
        }
        handle.stop_and_join();
    }

    #[test]
    fn handle_can_be_shared_between_threads() {
        fn shared<T: Send + Sync>() {}
        shared::<MonitorHandle>();
    }

    #[test]
    fn route_that_got_longer_is_probed_in_full_again() {
        let mut hops: Vec<HopSample> = (1..=4)
            .map(|ttl| HopSample {
                ttl,
                kind: ReplyKind::TimeExceeded,
                addr: Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, ttl))),
                rtt_us: Some(1000),
            })
            .collect();
        let longer = assemble(Ipv4Addr::new(10, 0, 0, 9), 0, hops.clone());
        assert_eq!(next_path_len(Some(4), &longer), None);
        hops[3] = HopSample::lost(4, ReplyKind::Timeout);
        let lost = assemble(Ipv4Addr::new(10, 0, 0, 9), 0, hops);
        assert!(!lost.reached);
        assert_eq!(next_path_len(Some(4), &lost), Some(4));
    }

    /// What round `k` finds: the TTL of the destination (`None`: it does not answer at all) and a
    /// router that keeps silent.
    type Route = Arc<dyn Fn(usize) -> (Option<u8>, Option<u8>) + Send + Sync>;

    struct Changing {
        rounds: Arc<AtomicUsize>,
        route: Route,
        max_ttls: Arc<Mutex<Vec<u8>>>,
    }

    impl Prober for Changing {
        fn round(&mut self, spec: &RoundSpec) -> io::Result<Vec<HopSample>> {
            let k = self.rounds.fetch_add(1, Ordering::SeqCst);
            self.max_ttls.lock().unwrap().push(spec.max_ttl);
            let (dest, silent) = (self.route)(k);
            Ok((1..=spec.max_ttl)
                .map(|ttl| {
                    if silent == Some(ttl) || dest.is_none() {
                        return HopSample::lost(ttl, ReplyKind::Timeout);
                    }
                    let echo = dest.is_some_and(|d| ttl >= d);
                    HopSample {
                        ttl,
                        kind: if echo {
                            ReplyKind::Echo
                        } else {
                            ReplyKind::TimeExceeded
                        },
                        addr: Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, ttl))),
                        rtt_us: Some(1000),
                    }
                })
                .collect())
        }
    }

    struct RouteRun {
        handle: MonitorHandle,
        rounds: Arc<Mutex<Vec<RoundRecord>>>,
        max_ttls: Arc<Mutex<Vec<u8>>>,
    }

    /// Rounds every 100 ms up to TTL 12, on a route that changes with the round number.
    fn on_route(
        full_round_every: Duration,
        route: impl Fn(usize) -> (Option<u8>, Option<u8>) + Send + Sync + 'static,
    ) -> RouteRun {
        let route: Route = Arc::new(route);
        let max_ttls = Arc::new(Mutex::new(Vec::new()));
        let (count, seen) = (Arc::new(AtomicUsize::new(0)), max_ttls.clone());
        let prober: ProberFactory = Box::new(move || {
            Ok(Box::new(Changing {
                rounds: count.clone(),
                route: route.clone(),
                max_ttls: seen.clone(),
            }) as Box<dyn Prober>)
        });
        let mut cfg = MonitorConfig::new(HOST);
        cfg.interval = ms(100);
        cfg.timeout = ms(400);
        cfg.send_gap = Duration::ZERO;
        cfg.max_ttl = 12;
        cfg.full_round_every = full_round_every;
        let rounds = Arc::new(Mutex::new(Vec::new()));
        let r = rounds.clone();
        let opts = MonitorOptions {
            prober: Some(prober),
            ..Default::default()
        };
        let handle = spawn_monitor_with(cfg, opts, move |ev| {
            if let MonitorEvent::Round(x) = ev {
                r.lock().unwrap().push(x);
            }
        })
        .unwrap();
        RouteRun {
            handle,
            rounds,
            max_ttls,
        }
    }

    /// Waits for the rounds to satisfy `done`, up to 15 s for a busy machine.
    fn wait_rounds(run: &RouteRun, done: impl Fn(&[RoundRecord]) -> bool) {
        let start = Instant::now();
        while !done(&run.rounds.lock().unwrap()) {
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "{:?}",
                run.rounds
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|r| (r.path_len, r.reached))
                    .collect::<Vec<_>>()
            );
            sleep(ms(20));
        }
    }

    #[test]
    fn only_a_round_short_of_the_full_depth_can_have_stopped_short() {
        let dst = Ipv4Addr::new(10, 0, 0, 9);
        let expired = |ttl| HopSample {
            ttl,
            kind: ReplyKind::TimeExceeded,
            addr: Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, ttl))),
            rtt_us: Some(1000),
        };
        let loop_to = |len: u8| assemble(dst, 0, (1..=len).map(expired).collect());
        assert!(stopped_short(&loop_to(4), 12), "known length 4");
        assert!(!stopped_short(&loop_to(12), 12), "a loop on a full round");
        // A silent slot at the end: the deepest probe did not expire.
        let mut quiet: Vec<HopSample> = (1..4).map(expired).collect();
        quiet.push(HopSample::lost(4, ReplyKind::Timeout));
        assert!(!stopped_short(&assemble(dst, 0, quiet), 12));
    }

    #[test]
    fn a_lost_round_now_and_then_does_not_bring_a_full_round() {
        // Every third round lost at a long interval compared to the check: the rounds stay short,
        // so the loss reads as it is.
        let run = on_route(ms(1), |k| {
            (Some(4), if k % 3 == 2 { Some(4) } else { None })
        });
        wait_rounds(&run, |r| r.len() >= 15);
        run.handle.stop();
        let ttls = run.max_ttls.lock().unwrap();
        assert!(ttls[2..].iter().all(|&t| t == 4), "{ttls:?}");
    }

    #[test]
    fn a_round_that_stopped_short_of_a_longer_route_is_not_a_lost_round() {
        // The destination moves from TTL 4 to TTL 6 after round 5, and every router answers.
        let run = on_route(Duration::from_secs(60), |k| {
            (Some(if k < 5 { 4 } else { 6 }), None)
        });
        wait_rounds(&run, |r| r.iter().filter(|x| x.path_len == 6).count() >= 5);
        run.handle.stop();
        let rounds = run.rounds.lock().unwrap();
        assert!(rounds.iter().all(|x| x.reached), "no false loss");
        let ttls = run.max_ttls.lock().unwrap();
        // The round that ran into the longer route looks a little past its deepest router (TTL 4)
        // and finds the destination there, without a full round to TTL 12.
        assert!(
            ttls.iter().skip(1).all(|&t| t <= 6) && ttls.contains(&6),
            "{ttls:?}"
        );
        assert_eq!(*ttls.last().unwrap(), 6);
    }

    #[test]
    fn a_longer_route_behind_a_silent_router_is_found_by_a_full_round() {
        // The destination moves from TTL 4 to TTL 6 after round 3, and the router now at TTL 4
        // keeps silent: nothing in a round to TTL 4 says the route got longer.
        let run = on_route(ms(400), |k| {
            if k < 3 {
                (Some(4), None)
            } else {
                (Some(6), Some(4))
            }
        });
        wait_rounds(&run, |r| r.iter().filter(|x| x.path_len == 6).count() >= 5);
        run.handle.stop();
        let rounds = run.rounds.lock().unwrap();
        assert!(
            rounds.iter().any(|x| !x.reached),
            "lost until the full round"
        );
        // Reached again for good once it found the new length.
        assert!(rounds
            .iter()
            .rev()
            .take(3)
            .all(|x| x.reached && x.path_len == 6));
    }

    #[test]
    fn full_rounds_go_only_while_the_destination_does_not_answer() {
        // It answers for the first 15 rounds, then nothing on the way does.
        let run = on_route(ms(500), |k| (if k < 15 { Some(4) } else { None }, None));
        wait_rounds(&run, |r| r.len() >= 40);
        run.handle.stop();
        let ttls = run.max_ttls.lock().unwrap();
        // Round 0 knows nothing. While it answers, rounds stop at the destination.
        assert_eq!(ttls[0], 12);
        assert!(ttls[2..10].iter().all(|&t| t == 4), "{ttls:?}");
        // After that about every fifth round is a full one, at 100 ms apart and every 500 ms; a
        // machine that wakes the planner late sends fewer rounds in between.
        let full = ttls[20..].iter().filter(|&&t| t == 12).count();
        let rest = ttls.len() - 20;
        assert!(full >= 2 && full * 2 <= rest, "{full} of {rest}: {ttls:?}");
    }

    /// The platform backend at 0.5 s. Sends real ICMP, so it runs only by hand:
    /// `cargo test -p whilo-trace-engine -- --ignored --nocapture`.
    #[test]
    #[ignore = "sends real ICMP to 1.1.1.1"]
    fn real_backend_keeps_half_a_second() {
        let mut cfg = MonitorConfig::new("1.1.1.1");
        cfg.interval = ms(500);
        let (tx, rx) = channel();
        let handle = spawn_monitor(cfg, move |ev| {
            let _ = tx.send(ev);
        })
        .unwrap();
        sleep(ms(6000));
        handle.stop_and_join();
        let mut rounds = Vec::new();
        for ev in rx.try_iter() {
            match ev {
                MonitorEvent::Round(r) => rounds.push(r),
                MonitorEvent::Error(e) => panic!("{e}"),
            }
        }
        let waited = rounds
            .iter()
            .filter(|r| r.hops.iter().any(|h| h.kind == ReplyKind::Timeout))
            .count();
        eprintln!(
            "{} rounds, {} reached, {} waited for the timeout, path {:?}",
            rounds.len(),
            rounds.iter().filter(|r| r.reached).count(),
            waited,
            rounds.last().map(|r| r.path_len)
        );
        assert!(rounds.len() >= 11, "{} rounds in 6 s", rounds.len());
        for w in rounds.windows(2) {
            let gap = w[1].ts_ms - w[0].ts_ms;
            assert!((300..=800).contains(&gap), "rounds {gap} ms apart");
        }
    }

    #[test]
    fn a_destination_that_never_answers_gets_short_rounds_and_a_full_one_now_and_then() {
        // Nothing on the way answers at all: after the first full round, rounds go two TTLs deep,
        // and a full round looks again every 500 ms.
        let run = on_route(ms(500), |_| (None, None));
        wait_rounds(&run, |r| r.len() >= 12);
        run.handle.stop();
        let ttls = run.max_ttls.lock().unwrap();
        assert_eq!(ttls[0], 12, "{ttls:?}");
        assert!(
            ttls.iter().all(|&t| t == 12 || t == SILENT_PAST),
            "{ttls:?}"
        );
        // About one full round in five; more when the planner wakes late and sends fewer rounds.
        let short = ttls.iter().filter(|&&t| t == SILENT_PAST).count();
        let full = ttls.len() - short;
        assert!(full >= 2 && full < short, "{ttls:?}");
    }

    #[test]
    fn rounds_over_the_budget_are_not_sent() {
        // A budget of 10 probes a second against 20 rounds a second of 4 probes: the first full
        // round (8) and a few of the known length (4) go, the rest are skipped.
        let seen = Arc::new(Mutex::new(Seen::default()));
        let s = seen.clone();
        let prober: ProberFactory = Box::new(move || {
            Ok(Box::new(Fake {
                seen: s.clone(),
                delay: Arc::new(|_| ms(5)),
            }) as Box<dyn Prober>)
        });
        let mut cfg = MonitorConfig::new(HOST);
        cfg.interval = ms(50);
        cfg.timeout = ms(400);
        cfg.send_gap = Duration::ZERO;
        cfg.max_ttl = 8;
        let budget = ProbeBudget::new(10);
        let opts = MonitorOptions {
            prober: Some(prober),
            budget: Some(budget.clone()),
            ..Default::default()
        };
        let rounds = Arc::new(Mutex::new(0usize));
        let r = rounds.clone();
        let handle = spawn_monitor_with(cfg, opts, move |ev| {
            if let MonitorEvent::Round(_) = ev {
                *r.lock().unwrap() += 1;
            }
        })
        .unwrap();
        sleep(ms(2000));
        handle.stop_and_join();
        // About 30 probes in two seconds (10 held at the start, 20 more over them): 7 rounds.
        let n = *rounds.lock().unwrap();
        assert!((4..=8).contains(&n), "{n} rounds");
        // Most ticks find the share empty: about 33 of the 40 in two seconds. A machine that wakes
        // the planner late ticks less often and skips fewer (9 in one second on the macOS runner of
        // GitHub Actions in December 2026), but it never sends more: the share fills with the time
        // that passed, not per tick.
        let skipped = budget.skipped_recently();
        assert!(skipped as usize >= n, "{skipped} skipped, {n} sent");
        let ttls = seen.lock().unwrap().max_ttls.clone();
        assert_eq!(ttls[0], 8);
        assert!(ttls[1..].iter().all(|&t| t == PATH), "{ttls:?}");
    }

    #[test]
    fn the_first_round_waits_for_its_phase() {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let s = seen.clone();
        let prober: ProberFactory = Box::new(move || {
            Ok(Box::new(Fake {
                seen: s.clone(),
                delay: Arc::new(|_| ms(1)),
            }) as Box<dyn Prober>)
        });
        let mut cfg = MonitorConfig::new(HOST);
        cfg.interval = ms(1000);
        let opts = MonitorOptions {
            prober: Some(prober),
            phase: ms(300),
            ..Default::default()
        };
        let t0 = Instant::now();
        let handle = spawn_monitor_with(cfg, opts, |_| {}).unwrap();
        sleep(ms(600));
        handle.stop_and_join();
        let starts = seen.lock().unwrap().starts.clone();
        assert_eq!(starts.len(), 1);
        let at = starts[0].duration_since(t0);
        assert!(at >= ms(290), "first round after {at:?}");
    }

    #[test]
    fn a_round_that_took_longer_than_it_can_slept() {
        let cfg = MonitorConfig::new(HOST);
        // 30 sends 25 ms apart, a 2 s timeout and 0.5 s of slack: 3.25 s at most, 8.25 s with the margin.
        assert!(!slept(Duration::from_secs(3), &cfg, 30));
        assert!(!slept(Duration::from_secs(8), &cfg, 30));
        assert!(slept(Duration::from_secs(9), &cfg, 30));
        assert!(
            slept(Duration::from_secs(600), &cfg, 4),
            "ten minutes asleep"
        );
    }
}
