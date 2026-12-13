#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Whilo Trace desktop app: several targets at once, a timeline per target and per pinned hop,
//! the full trace of one target. Commands and their JSON: `docs/ui-contract.md`.

mod alerts;
mod compare;
mod contract;
mod errlog;
mod geo;
mod newver;
mod tray;

use contract::{
    AddTargetReq, ExportRes, History, HopRef, IdRes, PartialHop, PathSummary, ReportReq,
    RouteChangeOut, Row, Settings, SettingsPatch, Snapshot, SnapshotReq, Stats, Trace, TraceHop,
};
use geo::GeoState;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::IpAddr;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_notification::NotificationExt;
use whilo_trace_engine::dns::DnsCache;
use whilo_trace_engine::monitor::resolve_v4;
use whilo_trace_engine::sim::SimNet;
use whilo_trace_engine::stats::LOSS_NOTABLE_PCT;
use whilo_trace_engine::{
    hop_stats_toward, not_sent, now_ms, route_changes, spawn_monitor_with, timeline, verdict,
    Bucket, HopStats, HopStatus, MonitorConfig, MonitorEvent, MonitorHandle, MonitorOptions,
    ProbeBudget, ProbeKind, Prober, ProberFactory, Resolver, RoundRecord, RouteChange,
    RouteChangeKind, Verdict,
};
use whilo_trace_store::buckets::{self, Grid, HopInfo, LineStats, Pick, Window};
use whilo_trace_store::report::{self, Document, PinnedLine, Report, Section};
use whilo_trace_store::{default_db_path, PinRow, RowKey, Store, TargetRow, DEFAULT_INTERVAL_MS};

/// Rounds kept in memory per target: a day and a bucket of the 24-hour window, so that window
/// never needs the disk. Older rounds stay in SQLite only.
const KEEP_MS: i64 = 25 * 3600 * 1000;
const DAY_MS: i64 = 86_400_000;
const HISTORY_SLOTS: u32 = 200;
/// Seconds between rounds the interface offers.
const INTERVALS: [f64; 7] = [0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0];
const WINDOWS: [(&str, i64); 6] = [
    ("5m", 300),
    ("10m", 600),
    ("30m", 1800),
    ("1h", 3600),
    ("6h", 21600),
    ("24h", 86400),
];
/// How far back to look for a hop's address when it is pinned.
const PIN_LOOK_BACK: usize = 2000;
/// Probes per second for all targets together the settings offer.
const PROBE_CAPS: [u32; 4] = [25, 50, 100, 200];
/// Days of history on disk the settings offer; 0 keeps everything.
const KEEP_DAYS: [u32; 5] = [7, 30, 90, 365, 0];
/// The history is cleaned up this long after the start, then every `PRUNE_EVERY`, and within a
/// minute after the days to keep change. Five minutes leave time to choose "always" in the
/// settings on the first start of a version that brings the clean-up.
const PRUNE_FIRST: Duration = Duration::from_secs(300);
const PRUNE_EVERY: Duration = Duration::from_secs(600);
const PRUNE_LOOK: Duration = Duration::from_secs(60);
/// Rounds of each target deleted at a time, so writes of new rounds are never held up for long.
const PRUNE_BATCH: usize = 500;

/// What a target found, shared with its monitor thread.
struct TargetData {
    hist: buckets::History,
    error: Option<String>,
    /// Changes of the route over the last past window older than memory (`[from, to)`): the
    /// window's buckets are kept, its rounds are not.
    past_changes: Option<((i64, i64), Vec<RouteChange>)>,
}

struct Target {
    host: String,
    probe: ProbeKind,
    interval_s: f64,
    paused: bool,
    position: i64,
    data: Arc<Mutex<TargetData>>,
    /// Dropping it stops the monitor.
    monitor: MonitorHandle,
}

#[derive(Clone)]
struct Pin {
    target_id: i64,
    ttl: u8,
    addr: Option<String>,
    position: i64,
}

/// Tells the interface that a target has new data (the `round` event).
type Notify = Arc<dyn Fn(i64) + Send + Sync>;

/// Opens a probe backend for a monitor. `None` in `Core` is the platform one; tests pass a fake,
/// so no probe leaves the machine.
type ProberSource = Arc<dyn Fn() -> std::io::Result<Box<dyn Prober>> + Send + Sync>;

/// Where probes, host lookups and hop names come from. The core asks only this for them, so on
/// the simulated network nothing reaches the real one by accident.
struct Net {
    /// `None` is the platform probe backend.
    prober: Option<ProberSource>,
    resolve: Resolver,
    dns: DnsCache,
    /// The made-up network of `whilo_trace_engine::sim`: reports say so.
    simulated: bool,
}

impl Net {
    fn real() -> Self {
        Net {
            prober: None,
            resolve: Arc::new(resolve_v4),
            dns: DnsCache::new(),
            simulated: false,
        }
    }

    /// The made-up network of `whilo_trace_engine::sim`: no probe and no DNS query leaves the
    /// computer.
    fn simulated(sim: Arc<SimNet>) -> Self {
        let (probes, names) = (sim.clone(), sim.clone());
        Net {
            prober: Some(Arc::new(move || Ok(probes.prober()))),
            resolve: sim.resolver(),
            dns: DnsCache::with_lookup(move |ip| names.name(ip)),
            simulated: true,
        }
    }

    fn monitor_options(
        &self,
        paused: bool,
        budget: Arc<ProbeBudget>,
        phase: Duration,
    ) -> MonitorOptions {
        let prober = self
            .prober
            .clone()
            .map(|open| -> ProberFactory { Box::new(move || open()) });
        MonitorOptions {
            paused,
            prober,
            resolve: Some(self.resolve.clone()),
            budget: Some(budget),
            phase,
        }
    }
}

/// Where in its interval a target starts its rounds: the same for a host on every run, and
/// spread over the interval, so targets started together do not send at the same moment.
fn phase_of(host: &str, interval_s: f64) -> Duration {
    let h = host.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    Duration::from_secs_f64(interval_s * (h % 1000) as f64 / 1000.0)
}

/// Whether `WHILO_TRACE_SIMULATE` asks for the simulated network: any value but none, an
/// empty one, `0`, `false`, `no` and `off`. A value that is not text asks for it too.
fn simulate_value(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| {
        !matches!(
            v.to_string_lossy().trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "no" | "off"
        )
    })
}

/// The history of the simulated network: a file of its own next to the real one.
fn simulated_db_path(real: PathBuf) -> PathBuf {
    real.with_file_name("history-sim.db")
}

/// The first finding of a report of the simulated network, in the interface language.
fn simulated_note(lang: &str) -> &'static str {
    if lang == "en" {
        "Simulated network (WHILO_TRACE_SIMULATE): the data is made up, this report is not for a provider."
    } else {
        "Сеть имитирована (WHILO_TRACE_SIMULATE): данные выдуманы, это не отчет для провайдера."
    }
}

struct Core {
    db_path: PathBuf,
    notify: Notify,
    net: Net,
    /// Writes: rounds from the monitors, and every change the interface makes.
    store: Arc<Mutex<Store>>,
    /// Long reads (the past, reports) on their own connection, so rounds are never held up.
    reader: Mutex<Store>,
    targets: Mutex<BTreeMap<i64, Target>>,
    pins: Mutex<BTreeMap<i64, Pin>>,
    settings: Mutex<Settings>,
    recent: Mutex<Vec<String>>,
    /// Places of the routers on the map: the databases, or made-up places on the simulated
    /// network.
    geo: Arc<GeoState>,
    /// Probes per second of all monitors together (`settings.probe_cap`).
    budget: Arc<ProbeBudget>,
    /// The window went to the notification area once already, and the user was told.
    tray_hint: AtomicBool,
    /// A newer version that is out, from the daily check (`settings.update_check`).
    newer: Mutex<Option<String>>,
    /// Minutes with a lost round, per target, for the week and month strips.
    lost_minutes: Mutex<HashMap<i64, LostMinutes>>,
}

/// Minutes with a lost round of one target over `[from_ms, to_ms)`: read from disk once, then
/// only for the minutes since.
#[derive(Default)]
struct LostMinutes {
    from_ms: i64,
    to_ms: i64,
    minutes: Vec<i64>,
}

/// A poisoned lock still holds usable data: a panic in one command must not stop the others.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn db(e: impl std::fmt::Display) -> String {
    format!("db: {e}")
}

fn io(e: impl std::fmt::Display) -> String {
    format!("io: {e}")
}

/// What `resolve_v4` says when a name has only IPv6 addresses.
fn is_no_ipv4(text: &str) -> bool {
    text.ends_with("no IPv4 address")
}

/// The error code of a failed lookup.
fn resolve_code(e: &std::io::Error) -> &'static str {
    if is_no_ipv4(&e.to_string()) {
        "no_ipv4"
    } else {
        "resolve_failed"
    }
}

/// Turns a monitor message into an error code of the contract (docs/ui-contract.md):
/// "cannot resolve <host>: <why>", "cannot open <probe>: <os error>", "probe to <ip> failed: <os error>".
fn error_code(msg: &str) -> String {
    if msg.starts_with("cannot resolve") {
        return if is_no_ipv4(msg) {
            "no_ipv4"
        } else {
            "resolve_failed"
        }
        .into();
    }
    if msg.starts_with("cannot open") || msg.starts_with("probe to ") {
        let detail = msg.split_once(": ").map_or("", |(_, d)| d).trim();
        return if detail.is_empty() {
            "probe_unavailable".into()
        } else {
            format!("probe_unavailable: {detail}")
        };
    }
    io(msg)
}

fn row_key(id: &str) -> Option<RowKey> {
    if let Some(n) = id.strip_prefix('t') {
        n.parse().ok().map(RowKey::Target)
    } else if let Some(n) = id.strip_prefix('p') {
        n.parse().ok().map(RowKey::Pin)
    } else {
        None
    }
}

fn target_row_id(id: i64) -> String {
    format!("t{id}")
}

fn pin_row_id(id: i64) -> String {
    format!("p{id}")
}

/// Seconds between rounds of a target added without an interval.
const DEFAULT_INTERVAL_S: f64 = DEFAULT_INTERVAL_MS as f64 / 1000.0;

/// The nearest interval the interface offers, for intervals saved in the database.
fn snap_interval(s: f64) -> f64 {
    if !s.is_finite() {
        return DEFAULT_INTERVAL_S;
    }
    INTERVALS
        .into_iter()
        .min_by(|a, b| (a - s).abs().total_cmp(&(b - s).abs()))
        .unwrap_or(DEFAULT_INTERVAL_S)
}

/// An interval from the interface: one of the offered ones, else `invalid_interval`.
fn offered_interval(s: f64) -> Result<f64, String> {
    INTERVALS
        .into_iter()
        .find(|v| (v - s).abs() < 1e-6)
        .ok_or_else(|| "invalid_interval".into())
}

fn window_ms(w: &str) -> i64 {
    WINDOWS
        .iter()
        .find(|(name, _)| *name == w)
        .map_or(600, |(_, s)| *s)
        * 1000
}

impl Core {
    /// Opens the database and takes over what the window keeps between runs.
    fn open(db_path: PathBuf, notify: Notify) -> Result<Arc<Core>, String> {
        Self::open_with(db_path, notify, None)
    }

    /// `open` with another probe backend for the monitors.
    fn open_with(
        db_path: PathBuf,
        notify: Notify,
        prober: Option<ProberSource>,
    ) -> Result<Arc<Core>, String> {
        Self::open_net(
            db_path,
            notify,
            Net {
                prober,
                ..Net::real()
            },
        )
    }

    /// `open` on another network: the simulated one, or a fake probe backend in tests.
    fn open_net(db_path: PathBuf, notify: Notify, net: Net) -> Result<Arc<Core>, String> {
        let store = Store::open(&db_path).map_err(db)?;
        let reader = Store::open(&db_path).map_err(db)?;
        let pins = store.pins().map_err(db)?;
        let saved = store.settings().map_err(db)?;
        let settings = load_settings(&saved);
        let tray_hint = saved.iter().any(|(key, _)| key == "trayHint");
        let recent = store.recent().map_err(db)?;
        let geo = Arc::new(GeoState::new(&db_path, net.simulated));
        let budget = ProbeBudget::new(settings.probe_cap);
        Ok(Arc::new(Core {
            db_path,
            notify,
            net,
            store: Arc::new(Mutex::new(store)),
            reader: Mutex::new(reader),
            targets: Mutex::new(BTreeMap::new()),
            pins: Mutex::new(
                pins.into_iter()
                    .map(|p| {
                        let pin = Pin {
                            target_id: p.target_id,
                            ttl: p.ttl,
                            addr: p.addr,
                            position: p.position,
                        };
                        (p.id, pin)
                    })
                    .collect(),
            ),
            settings: Mutex::new(settings),
            recent: Mutex::new(recent),
            geo,
            budget,
            tray_hint: AtomicBool::new(tray_hint),
            newer: Mutex::new(None),
            lost_minutes: Mutex::new(HashMap::new()),
        }))
    }

    /// Starts every target that was on the main screen.
    fn start_saved(&self) -> Result<(), String> {
        let rows = lock(&self.store).targets().map_err(db)?;
        for t in rows.iter().filter(|t| t.active) {
            if let Err(e) = self.start(t) {
                errlog::log(&format!("cannot start {}: {e}", t.host));
            }
        }
        Ok(())
    }

    /// Starts watching a saved target: its monitor at once, its last day from disk in the background.
    fn start(&self, row: &TargetRow) -> Result<(), String> {
        let mut targets = lock(&self.targets);
        if targets.contains_key(&row.id) {
            return Ok(());
        }
        let started = now_ms();
        let data = Arc::new(Mutex::new(TargetData {
            hist: buckets::History::new(KEEP_MS, started),
            error: None,
            past_changes: None,
        }));
        let interval_s = snap_interval(row.interval_ms as f64 / 1000.0);
        let monitor = self.spawn(row.id, &row.host, interval_s, row.paused, &data)?;
        targets.insert(
            row.id,
            Target {
                host: row.host.clone(),
                probe: ProbeKind::parse(&row.probe).unwrap_or_default(),
                interval_s,
                paused: row.paused,
                position: row.position,
                data: data.clone(),
                monitor,
            },
        );
        drop(targets);

        let (path, notify, id) = (self.db_path.clone(), self.notify.clone(), row.id);
        let _ = std::thread::Builder::new()
            .name(format!("history {}", row.host))
            .spawn(move || {
                let older =
                    Store::open(&path).and_then(|s| s.load_rounds(id, started - KEEP_MS, started));
                {
                    let mut d = lock(&data);
                    match older {
                        Ok(rounds) => d.hist.prepend(rounds, started - KEEP_MS),
                        Err(e) => d.error = Some(db(e)),
                    }
                }
                notify(id);
            });
        Ok(())
    }

    fn spawn(
        &self,
        id: i64,
        host: &str,
        interval_s: f64,
        paused: bool,
        data: &Arc<Mutex<TargetData>>,
    ) -> Result<MonitorHandle, String> {
        let mut cfg = MonitorConfig::new(host.to_string());
        cfg.interval = Duration::from_secs_f64(interval_s);
        let (data, store, notify) = (data.clone(), self.store.clone(), self.notify.clone());
        let opts =
            self.net
                .monitor_options(paused, self.budget.clone(), phase_of(host, interval_s));
        // A target saved on pause starts paused: no probe and no lookup until it is resumed.
        spawn_monitor_with(cfg, opts, move |event| {
            match event {
                MonitorEvent::Round(round) => {
                    let saved = lock(&store).insert_round(id, &round);
                    // No probe left the computer: it has no network. Not loss, a gap.
                    let offline = not_sent(&round);
                    let mut d = lock(&data);
                    d.error = saved
                        .err()
                        .map(db)
                        .or_else(|| offline.then(|| "no_network".to_string()));
                    d.hist.push(round);
                }
                MonitorEvent::Error(msg) => lock(&data).error = Some(error_code(&msg)),
                #[allow(unreachable_patterns)]
                _ => {}
            }
            notify(id);
        })
        .map_err(io)
    }

    /// Positions changed in the database: take them over.
    fn reload_positions(&self) -> Result<(), String> {
        let (rows, pins) = {
            let s = lock(&self.store);
            (s.targets().map_err(db)?, s.pins().map_err(db)?)
        };
        let mut targets = lock(&self.targets);
        for r in rows {
            if let Some(t) = targets.get_mut(&r.id) {
                t.position = r.position;
            }
        }
        drop(targets);
        let mut mine = lock(&self.pins);
        for p in pins {
            if let Some(m) = mine.get_mut(&p.id) {
                m.position = p.position;
            }
        }
        Ok(())
    }

    fn pin_target(&self, pin: i64) -> Option<i64> {
        lock(&self.pins).get(&pin).map(|p| p.target_id)
    }

    /// The target behind a row id: itself, or the target a pinned hop belongs to.
    fn target_of(&self, row: &str) -> Result<i64, String> {
        match row_key(row) {
            Some(RowKey::Target(id)) => Ok(id),
            Some(RowKey::Pin(p)) => self.pin_target(p).ok_or_else(|| "no_such_target".into()),
            None => Err("no_such_target".into()),
        }
    }
}

/// The window of a snapshot on the bucket grid: bucket `k` covers `[k * b, (k + 1) * b)`.
struct Frame {
    n: usize,
    b: i64,
    from_k: i64,
    from_ms: i64,
    to_ms: i64,
    /// Buckets of the picked period `[fromMs, toMs)`, inside the window: from the bucket that holds
    /// fromMs up to the one that holds toMs - 1. Empty when the period misses the window.
    range: Option<Range<usize>>,
}

impl Frame {
    fn new(req: &SnapshotReq, now: i64) -> Self {
        let n = req.buckets.clamp(10, 2000) as usize;
        let b = ((window_ms(&req.window) as f64 / n as f64).round() as i64).max(1);
        // Live: the last bucket is the one now falls in. Past: the one that holds endMs.
        let last_k = match req.end_ms {
            None => now.div_euclid(b),
            Some(end) => (end.min(now) - 1).div_euclid(b),
        };
        let from_k = last_k - n as i64 + 1;
        let (from_ms, to_ms) = (from_k * b, (last_k + 1) * b);
        // Half-open like the window: toMs itself is not in the period.
        let range = req.range.map(|[a, z]| {
            let (a, z) = (a.min(z).max(from_ms), a.max(z).min(to_ms));
            let at = |t: i64| (t - from_ms).div_euclid(b) as usize;
            if z > a {
                at(a)..at(z - 1) + 1
            } else {
                0..0
            }
        });
        Frame {
            n,
            b,
            from_k,
            from_ms,
            to_ms,
            range,
        }
    }
}

fn r3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn r3s(v: Vec<Option<f64>>) -> Vec<Option<f64>> {
    v.into_iter().map(|x| x.map(r3)).collect()
}

/// Numbers of a line; `sent` counts the rounds that probed it (for a target, every round).
fn stats_of(s: &LineStats) -> Stats {
    Stats {
        loss_pct: r3(s.loss_pct()),
        no_reply_pct: r3(s.no_reply_pct()),
        avg: s.avg.map(r3),
        min: s.min.map(r3),
        max: s.max.map(r3),
        last: s.last.map(r3),
        last_lost: s.last_lost,
        jitter: s.jitter.map(r3),
        sent: s.sent,
        status: None,
    }
}

/// A silent hop does not answer this probe type at all: its misses say nothing about the path.
fn not_loss(s: &mut Stats) {
    s.loss_pct = 0.0;
    s.no_reply_pct = 0.0;
}

/// Top of the latency scale: a round number a little above the highest point of the line.
fn scale_top(series: &[Option<f64>]) -> f64 {
    let top = series.iter().flatten().copied().fold(0.0, f64::max);
    if top <= 0.0 {
        return 10.0;
    }
    let v = (top * 1.05).max(1.0);
    let p = 10f64.powf(v.log10().floor());
    for m in [1.0, 1.5, 2.0, 2.5, 3.0, 4.0, 5.0, 6.0, 8.0, 10.0] {
        if v <= m * p * (1.0 + 1e-9) {
            return (m * p * 1e6).round() / 1e6;
        }
    }
    10.0 * p
}

fn status_name(s: HopStatus) -> &'static str {
    match s {
        HopStatus::Ok => "ok",
        HopStatus::Lossy => "loss",
        HopStatus::RateLimited => "partial",
        HopStatus::Silent => "silent",
        HopStatus::NoReply => "noreply",
        HopStatus::Unreachable => "unreachable",
    }
}

/// Status of a target row, from its destination: the same rule for the window and a period.
fn target_status(s: &LineStats) -> &'static str {
    if s.sent == 0 {
        "ok"
    } else if s.recv == 0 {
        "noreply"
    } else if s.loss_pct() >= LOSS_NOTABLE_PCT {
        "loss"
    } else {
        "ok"
    }
}

/// Status of the hop at `ttl` among the hops of a window or a period. A TTL that no round of it
/// probed is `noreply`, or `ok` when it has no rounds at all.
fn hop_status(hops: &[HopInfo], ttl: u8, rounds: u32) -> HopStatus {
    match hops.iter().find(|h| h.ttl == ttl) {
        Some(h) => h.status,
        None if rounds == 0 => HopStatus::Ok,
        None => HopStatus::NoReply,
    }
}

/// A period picked on a timeline: its buckets and what their rounds found, so its statuses
/// follow the same rules as the window's.
struct Period {
    buckets: Range<usize>,
    hops: Vec<HopInfo>,
    dest: LineStats,
}

impl Period {
    fn new(w: &Window, buckets: Range<usize>) -> Self {
        Period {
            hops: w.hops_in(buckets.clone()),
            dest: w.stats(Pick::Dest, buckets.clone()),
            buckets,
        }
    }

    fn hop_status(&self, ttl: u8) -> HopStatus {
        hop_status(&self.hops, ttl, self.dest.sent)
    }
}

/// One line of a window, ready for a row or a trace hop.
struct Drawn {
    series: Vec<Option<f64>>,
    lo: Vec<Option<f64>>,
    hi: Vec<Option<f64>>,
    loss: Vec<u32>,
    partial: Vec<u32>,
    sent_n: Vec<u32>,
    lost_n: Vec<u32>,
    max: f64,
    stats: Stats,
    /// The picked period, without its status: the caller knows the rule.
    range_stats: Option<Stats>,
}

fn draw(w: &Window, pick: Pick, period: Option<&Period>) -> Drawn {
    let line = w.line(pick);
    Drawn {
        max: scale_top(&line.avg),
        series: r3s(line.avg),
        lo: r3s(line.lo),
        hi: r3s(line.hi),
        loss: line.loss,
        partial: line.partial,
        sent_n: line.sent,
        lost_n: line.lost,
        stats: stats_of(&w.stats(pick, w.all())),
        range_stats: period.map(|p| stats_of(&w.stats(pick, p.buckets.clone()))),
    }
}

/// The destination line of a target.
fn draw_target(w: &Window, period: Option<&Period>) -> Drawn {
    let mut d = draw(w, Pick::Dest, period);
    if let (Some(rs), Some(p)) = (d.range_stats.as_mut(), period) {
        rs.status = Some(target_status(&p.dest).into());
    }
    d
}

/// A hop of the given status over the window. A silent hop gets no marks and no loss, the
/// interface hatches it; over the period the same goes by its status there.
fn draw_hop(w: &Window, ttl: u8, status: HopStatus, period: Option<&Period>) -> Drawn {
    let mut d = draw(w, Pick::Hop(ttl), period);
    if status == HopStatus::Silent {
        d.loss.clear();
        d.partial.clear();
        not_loss(&mut d.stats);
    }
    if let (Some(rs), Some(p)) = (d.range_stats.as_mut(), period) {
        let in_period = p.hop_status(ttl);
        rs.status = Some(status_name(in_period).into());
        if in_period == HopStatus::Silent {
            not_loss(rs);
        }
    }
    d
}

/// Everything one target contributes to a snapshot.
struct Computed {
    row: Row,
    /// Pinned hop rows of this target, by pin id.
    pins: Vec<(i64, Row)>,
    trace: Option<Trace>,
}

struct TargetInfo {
    id: i64,
    host: String,
    probe: ProbeKind,
    interval_s: f64,
    paused: bool,
    position: i64,
    data: Arc<Mutex<TargetData>>,
}

/// The route over the buckets `range` of a window, from its hops over those buckets.
fn path_summary(core: &Core, w: &Window, hops: &[HopInfo], range: Range<usize>) -> PathSummary {
    PathSummary {
        hops: w.dest_ttl_in(range.clone()).unwrap_or(0),
        origin: hops.iter().find(|h| h.loss_origin).map(|h| HopRef {
            ttl: h.ttl,
            addr: h.addr.map(|a| a.to_string()),
        }),
        silent: hops
            .iter()
            .filter(|h| h.status == HopStatus::Silent)
            .map(|h| h.ttl)
            .collect(),
        partial: hops
            .iter()
            .filter(|h| h.status == HopStatus::RateLimited)
            .map(|h| PartialHop {
                ttl: h.ttl,
                addr: h.addr.map(|a| a.to_string()),
                name: h.addr.and_then(|a| core.net.dns.name(a)),
                no_reply_pct: r3(w.stats(Pick::Hop(h.ttl), range.clone()).no_reply_pct()),
            })
            .collect(),
        unreachable: hops
            .iter()
            .filter(|h| h.status == HopStatus::Unreachable)
            .map(|h| HopRef {
                ttl: h.ttl,
                addr: h.addr.map(|a| a.to_string()),
            })
            .collect(),
    }
}

fn compute(
    core: &Core,
    t: &TargetInfo,
    w: &Window,
    f: &Frame,
    pins: &[(i64, &Pin)],
    want_trace: bool,
    error: Option<String>,
    last: Option<&RoundRecord>,
) -> Computed {
    let probe = t.probe.as_str().to_string();
    let hops = w.hops();
    let rounds = w.rounds();
    let period = f.range.clone().map(|r| Period::new(w, r));
    let dest = draw_target(w, period.as_ref());
    let dst = last.map(|r| r.dst);
    let name = match t.host.parse::<IpAddr>() {
        Ok(ip) => core.net.dns.name(ip),
        Err(_) => dst.map(|ip| ip.to_string()),
    };
    let path = path_summary(core, w, &hops, w.all());
    let range_path = period
        .as_ref()
        .map(|p| path_summary(core, w, &p.hops, p.buckets.clone()));
    let row = Row {
        id: target_row_id(t.id),
        target_id: t.id,
        host: t.host.clone(),
        name,
        ip: dst.map(|ip| ip.to_string()),
        probe: probe.clone(),
        interval: t.interval_s,
        paused: t.paused,
        error,
        hop_of: None,
        hop: None,
        series: dest.series,
        lo: dest.lo,
        hi: dest.hi,
        loss: dest.loss,
        partial: Vec::new(),
        sent_n: dest.sent_n,
        lost_n: dest.lost_n,
        max: dest.max,
        status: target_status(&w.stats(Pick::Dest, w.all())).into(),
        stats: dest.stats,
        range_stats: dest.range_stats,
        path: Some(path),
        range_path,
    };
    let pin_rows = pins
        .iter()
        .map(|(pid, p)| {
            let info = hops.iter().find(|h| h.ttl == p.ttl);
            let addr = info
                .and_then(|h| h.addr)
                .map(|a| a.to_string())
                .or_else(|| p.addr.clone());
            let status = hop_status(&hops, p.ttl, rounds);
            let d = draw_hop(w, p.ttl, status, period.as_ref());
            let row = Row {
                id: pin_row_id(*pid),
                target_id: t.id,
                host: addr.clone().unwrap_or_else(|| format!("hop {}", p.ttl)),
                name: info.and_then(|h| h.addr).and_then(|a| core.net.dns.name(a)),
                ip: addr,
                probe: probe.clone(),
                interval: t.interval_s,
                paused: t.paused,
                error: None,
                hop_of: Some(target_row_id(t.id)),
                hop: Some(p.ttl),
                series: d.series,
                lo: d.lo,
                hi: d.hi,
                loss: d.loss,
                partial: d.partial,
                sent_n: d.sent_n,
                lost_n: d.lost_n,
                max: d.max,
                status: status_name(status).into(),
                stats: d.stats,
                range_stats: d.range_stats,
                path: None,
                range_path: None,
            };
            (*pid, row)
        })
        .collect();
    let trace = want_trace.then(|| Trace {
        target: target_row_id(t.id),
        changes: Vec::new(),
        rounds,
        hops: hops
            .iter()
            .map(|h| {
                let d = draw_hop(w, h.ttl, h.status, period.as_ref());
                let status = status_name(h.status);
                TraceHop {
                    ttl: h.ttl,
                    addr: h.addr.map(|a| a.to_string()),
                    name: h.addr.and_then(|a| core.net.dns.name(a)),
                    status: status.into(),
                    origin: h.loss_origin,
                    dest: h.is_destination,
                    max: d.max,
                    series: d.series,
                    lo: d.lo,
                    hi: d.hi,
                    loss: d.loss,
                    partial: d.partial,
                    sent_n: d.sent_n,
                    lost_n: d.lost_n,
                    by_probe: BTreeMap::from([(probe.clone(), status.to_string())]),
                    stats: d.stats,
                    range_stats: d.range_stats,
                    geo: None,
                }
            })
            .collect(),
        home: None,
    });
    Computed {
        row,
        pins: pin_rows,
        trace,
    }
}

impl Core {
    fn snapshot(&self, req: &SnapshotReq) -> Result<Snapshot, String> {
        let now = now_ms();
        let f = Frame::new(req, now);
        let live = req.end_ms.is_none();
        let infos: Vec<TargetInfo> = lock(&self.targets)
            .iter()
            .map(|(&id, t)| TargetInfo {
                id,
                host: t.host.clone(),
                probe: t.probe,
                interval_s: t.interval_s,
                paused: t.paused,
                position: t.position,
                data: t.data.clone(),
            })
            .collect();
        let pins: BTreeMap<i64, Pin> = lock(&self.pins).clone();
        // Only a target row has a trace; a pinned hop or an unknown id gets `trace: null`.
        let trace_of = match req.trace.as_deref().and_then(row_key) {
            Some(RowKey::Target(id)) => Some(id),
            _ => None,
        };

        // Positions of every row: targets and pinned hops share one order.
        let mut order: Vec<(i64, u8, i64, Row)> = Vec::new();
        let mut trace = None;
        // The history strip: a day, a week or a month that ends where the window ends.
        let days = match req.history_days {
            Some(7) => 7,
            Some(30) => 30,
            _ => 1,
        };
        let (h_from, h_to) = (f.to_ms - days * DAY_MS, f.to_ms);
        let slot_ms = days * DAY_MS / HISTORY_SLOTS as i64;
        let mut history: BTreeSet<u32> = BTreeSet::new();
        for t in &infos {
            let mut disk_changes: Option<Vec<RouteChange>> = None;
            let my_pins: Vec<(i64, &Pin)> = pins
                .iter()
                .filter(|(_, p)| p.target_id == t.id)
                .map(|(&id, p)| (id, p))
                .collect();
            let want_trace = trace_of == Some(t.id);
            let mut d = lock(&t.data);
            let error = d.error.clone();
            let last = d.hist.last().cloned();
            let in_memory = live || f.from_ms >= d.hist.complete_from();
            let c = if in_memory {
                let w = if live {
                    d.hist.live_window(f.b, f.from_k, f.n, now)
                } else {
                    // Never missing: in_memory is the condition past_window checks.
                    d.hist
                        .past_window(f.b, f.from_k, f.n)
                        .ok_or_else(|| db("past window out of memory"))?
                };
                compute(self, t, &w, &f, &my_pins, want_trace, error, last.as_ref())
            } else if let Some(w) = d.hist.kept_past(f.b, f.from_k, f.n) {
                compute(self, t, &w, &f, &my_pins, want_trace, error, last.as_ref())
            } else {
                drop(d);
                let rounds = lock(&self.reader)
                    .load_rounds(t.id, f.from_ms, f.to_ms)
                    .map_err(db)?;
                if want_trace {
                    disk_changes = Some(route_changes(&rounds));
                }
                let mut grid = Grid::build(&rounds, f.b, f.from_k, f.n);
                if let Some(last) = rounds.last().filter(|_| !rounds.iter().any(|r| r.reached)) {
                    grid.set_known_dest(
                        lock(&self.reader)
                            .dest_ttl_near(t.id, last.dst, f.from_ms, f.to_ms)
                            .map_err(db)?,
                    );
                }
                let c = compute(
                    self,
                    t,
                    &grid.window(f.from_k, f.n),
                    &f,
                    &my_pins,
                    want_trace,
                    error,
                    last.as_ref(),
                );
                d = lock(&t.data);
                d.hist.keep_past(f.b, f.from_k, f.n, grid);
                c
            };
            // Changes of the route over the window, for the trace: from memory, from the rounds
            // just read from disk, or for a past window kept as buckets from what was found when it
            // was read (or from its rounds read again).
            let mut c = c;
            if let Some(tr) = c.trace.as_mut() {
                let found = if let Some(found) = disk_changes.take() {
                    found
                } else if in_memory {
                    route_changes(d.hist.rounds_between(f.from_ms, f.to_ms))
                } else {
                    let key = (f.from_ms, f.to_ms);
                    let cached = d
                        .past_changes
                        .as_ref()
                        .filter(|(k, _)| *k == key)
                        .map(|(_, v)| v.clone());
                    match cached {
                        Some(v) => v,
                        None => {
                            drop(d);
                            let rounds = lock(&self.reader)
                                .load_rounds(t.id, f.from_ms, f.to_ms)
                                .map_err(db)?;
                            d = lock(&t.data);
                            route_changes(&rounds)
                        }
                    }
                };
                if !in_memory {
                    d.past_changes = Some(((f.from_ms, f.to_ms), found.clone()));
                }
                tr.changes = found.iter().map(change_out).collect();
            }
            // Loss marks of the history strip.
            if days > 1 {
                // A week or a month: what memory holds from its rounds, the rest by the minute
                // from disk (cached, so only new minutes are read again).
                let mem_from = d.hist.complete_from().clamp(h_from, h_to);
                let recent: Vec<i64> = d.hist.lost_between(mem_from, h_to).collect();
                drop(d);
                if h_from < mem_from {
                    let minutes = self.lost_minutes_in(t.id, h_from, mem_from)?;
                    history.extend(
                        minutes
                            .into_iter()
                            .map(|m| ((m * 60_000).max(h_from) - h_from) / slot_ms)
                            .map(|k| k as u32),
                    );
                }
                history.extend(
                    recent
                        .into_iter()
                        .map(|ts| ((ts - h_from) / slot_ms) as u32),
                );
            } else if live || h_from >= d.hist.complete_from() {
                history.extend(
                    d.hist
                        .lost_between(h_from, h_to)
                        .map(|ts| ((ts - h_from) / slot_ms) as u32),
                );
                drop(d);
            } else {
                drop(d);
                let lost = lock(&self.reader)
                    .lost_times(t.id, h_from, h_to)
                    .map_err(db)?;
                history.extend(lost.into_iter().map(|ts| ((ts - h_from) / slot_ms) as u32));
            }
            if c.trace.is_some() {
                trace = c.trace;
            }
            order.push((t.position, 0, t.id, c.row));
            for (pid, row) in c.pins {
                let pos = pins.get(&pid).map_or(i64::MAX, |p| p.position);
                order.push((pos, 1, pid, row));
            }
        }
        order.sort_by_key(|(pos, kind, id, _)| (*pos, *kind, *id));
        // Places of the routers, after the loop: no target's data is locked here.
        if let Some(t) = trace.as_mut() {
            let row = order.iter().map(|o| &o.3).find(|r| r.id == t.target);
            let settings = lock(&self.settings).clone();
            self.geo
                .enrich_trace(t, row.and_then(|r| r.ip.as_deref()), &settings);
        }
        // Not in the literal below: the settings and recent hosts locked there stay locked until
        // the function returns, and the places may wait for a finished download.
        let geo = self.geo.status();
        Ok(Snapshot {
            n: f.n as u32,
            now_ms: now,
            from_ms: f.from_ms,
            to_ms: f.to_ms,
            live,
            bucket_ms: f.b as f64,
            targets: order.into_iter().map(|(_, _, _, row)| row).collect(),
            trace,
            history: History {
                from_ms: h_from,
                to_ms: h_to,
                slots: HISTORY_SLOTS,
                loss: history.into_iter().filter(|&s| s < HISTORY_SLOTS).collect(),
            },
            loss: Vec::new(),
            settings: lock(&self.settings).clone(),
            probes_available: vec![ProbeKind::Icmp.as_str().into()],
            rate_pps: (self.budget.sent_per_s() * 10.0).round() / 10.0,
            rate_cap: self.budget.per_s(),
            rounds_skipped: self.budget.skipped_recently(),
            history_bytes: whilo_trace_store::history_bytes(&self.db_path),
            update: lock(&self.newer).clone(),
            version: env!("CARGO_PKG_VERSION"),
            recent: lock(&self.recent).clone(),
            geo,
        })
    }
}

#[tauri::command(async)]
fn snapshot(core: State<'_, Arc<Core>>, req: SnapshotReq) -> Result<Snapshot, String> {
    core.snapshot(&req)
}

/// A name or an IPv4 address as typed: no spaces, no characters that cannot be in a host name.
fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with(['.', '-'])
        && host
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
}

impl Core {
    fn add(&self, req: &AddTargetReq) -> Result<IdRes, String> {
        let host = req.host.trim().to_string();
        if !valid_host(&host) {
            return Err("invalid_host".into());
        }
        let probe = match req.probe.as_deref() {
            None => ProbeKind::Icmp,
            Some(p) => ProbeKind::parse(p).ok_or("probe_unavailable")?,
        };
        let interval_s = match req.interval_s {
            None => DEFAULT_INTERVAL_S,
            Some(s) => offered_interval(s)?,
        };
        let existing = lock(&self.targets)
            .iter()
            .find(|(_, t)| t.host.eq_ignore_ascii_case(&host) && t.probe == probe)
            .map(|(&id, _)| id);
        if let Some(id) = existing {
            self.remember(&host)?;
            return Ok(IdRes {
                id: target_row_id(id),
            });
        }
        // Resolve first, so a typo does not become a target.
        (self.net.resolve)(&host).map_err(|e| resolve_code(&e))?;
        let interval_ms = (interval_s * 1000.0).round() as i64;
        self.remember(&host)?;
        let row = {
            let s = lock(&self.store);
            let id = s
                .add_target_with(&host, probe.as_str(), Some(interval_ms))
                .map_err(db)?;
            s.targets()
                .map_err(db)?
                .into_iter()
                .find(|t| t.id == id)
                .ok_or("no_such_target")?
        };
        self.start(&row)?;
        Ok(IdRes {
            id: target_row_id(row.id),
        })
    }

    /// A host typed into the add field goes to the top of the recent inputs.
    fn remember(&self, host: &str) -> Result<(), String> {
        let s = lock(&self.store);
        s.add_recent(host).map_err(db)?;
        *lock(&self.recent) = s.recent().map_err(db)?;
        Ok(())
    }

    fn remove(&self, id: &str) -> Result<(), String> {
        let tid = match row_key(id) {
            Some(RowKey::Target(t)) => t,
            Some(RowKey::Pin(p)) => return self.unpin(p),
            None => return Err("no_such_target".into()),
        };
        // Dropping the target stops its monitor after the rounds in flight; history stays on disk.
        let removed = lock(&self.targets).remove(&tid);
        if removed.is_none() {
            return Err("no_such_target".into());
        }
        lock(&self.pins).retain(|_, p| p.target_id != tid);
        lock(&self.lost_minutes).remove(&tid);
        lock(&self.store).remove_target(tid).map_err(db)
    }

    fn pause(&self, id: &str, paused: bool) -> Result<(), String> {
        let tid = self.target_of(id)?;
        {
            let mut targets = lock(&self.targets);
            let t = targets.get_mut(&tid).ok_or("no_such_target")?;
            if t.paused == paused {
                return Ok(());
            }
            t.paused = paused;
            t.monitor.set_paused(paused);
        }
        lock(&self.store).set_paused(tid, paused).map_err(db)
    }

    fn set_interval(&self, id: &str, interval_s: f64) -> Result<(), String> {
        let interval_s = offered_interval(interval_s)?;
        let tid = self.target_of(id)?;
        {
            let mut targets = lock(&self.targets);
            let t = targets.get_mut(&tid).ok_or("no_such_target")?;
            t.interval_s = interval_s;
            t.monitor.set_interval(Duration::from_secs_f64(interval_s));
        }
        lock(&self.store)
            .set_interval(tid, (interval_s * 1000.0).round() as i64)
            .map_err(db)
    }

    fn order(&self, ids: &[String]) -> Result<(), String> {
        let keys: Vec<RowKey> = ids.iter().filter_map(|id| row_key(id)).collect();
        lock(&self.store).set_order(&keys).map_err(db)?;
        self.reload_positions()
    }

    fn pin(&self, target_id: &str, ttl: u8) -> Result<IdRes, String> {
        let tid = self.target_of(target_id)?;
        let (data, probe) = {
            let targets = lock(&self.targets);
            let t = targets.get(&tid).ok_or("no_such_target")?;
            (t.data.clone(), t.probe)
        };
        if ttl == 0 || ttl > whilo_trace_engine::probe::MAX_TTL {
            return Err("no_such_hop".into());
        }
        // A hop that never answered has nothing to show on its own timeline.
        let addr = lock(&data)
            .hist
            .addr_at(ttl, PIN_LOOK_BACK)
            .ok_or("no_such_hop")?
            .to_string();
        let pin: PinRow = {
            let s = lock(&self.store);
            let id = s
                .pin_hop(tid, ttl, probe.as_str(), Some(&addr))
                .map_err(db)?;
            s.pins()
                .map_err(db)?
                .into_iter()
                .find(|p| p.id == id)
                .ok_or("no_such_hop")?
        };
        lock(&self.pins).insert(
            pin.id,
            Pin {
                target_id: pin.target_id,
                ttl: pin.ttl,
                addr: pin.addr,
                position: pin.position,
            },
        );
        Ok(IdRes {
            id: pin_row_id(pin.id),
        })
    }

    fn unpin(&self, id: i64) -> Result<(), String> {
        let known = lock(&self.pins).remove(&id).is_some();
        let deleted = lock(&self.store).unpin_hop(id).map_err(db)?;
        if known || deleted {
            Ok(())
        } else {
            Err("no_such_hop".into())
        }
    }

    fn change_settings(&self, patch: &SettingsPatch) -> Result<Settings, String> {
        let mut s = lock(&self.settings);
        let changed = apply_settings(&mut s, patch);
        if self.budget.per_s() != s.probe_cap {
            self.budget.set_per_s(s.probe_cap);
        }
        let store = lock(&self.store);
        for (key, value) in changed {
            store.set_setting(key, &value).map_err(db)?;
        }
        Ok(s.clone())
    }

    /// Deletes the rounds older than the days to keep, a batch at a time on a connection of its
    /// own. Returns how many went.
    fn prune_history(&self) -> Result<usize, String> {
        let days = lock(&self.settings).keep_days;
        if days == 0 {
            return Ok(0);
        }
        let before = now_ms() - i64::from(days) * DAY_MS;
        let mut store = Store::open(&self.db_path).map_err(db)?;
        let mut gone = 0;
        loop {
            let n = store.prune_before(before, PRUNE_BATCH).map_err(db)?;
            if n == 0 {
                if gone > 0 {
                    // Loss marks of deleted rounds go too; the strips read the rest again.
                    lock(&self.lost_minutes).clear();
                }
                return Ok(gone);
            }
            gone += n;
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Cleans the history up in the background for as long as the app runs.
    fn keep_history_trimmed(core: Arc<Core>) {
        let _ = std::thread::Builder::new()
            .name("history clean-up".into())
            .spawn(move || {
                std::thread::sleep(PRUNE_FIRST);
                let mut last: Option<(u32, std::time::Instant)> = None;
                loop {
                    let days = lock(&core.settings).keep_days;
                    let due = last.is_none_or(|(d, at)| d != days || at.elapsed() >= PRUNE_EVERY);
                    if due {
                        if let Err(e) = core.prune_history() {
                            errlog::log(&format!("history clean-up: {e}"));
                        }
                        last = Some((days, std::time::Instant::now()));
                    }
                    std::thread::sleep(PRUNE_LOOK);
                }
            });
    }

    /// The minutes of `[from_ms, to_ms)` with a lost round of target `id`, from the cache, which
    /// reads from disk only what it does not hold yet. The minute at its end is read again: it may
    /// have got more rounds since. Only for times memory no longer holds (they are on disk).
    fn lost_minutes_in(&self, id: i64, from_ms: i64, to_ms: i64) -> Result<Vec<i64>, String> {
        let mut cache = lock(&self.lost_minutes);
        let e = cache.entry(id).or_default();
        let read = |a: i64, b: i64| lock(&self.reader).lost_minutes(id, a, b).map_err(db);
        if e.to_ms <= e.from_ms {
            e.minutes = read(from_ms, to_ms)?;
            e.from_ms = from_ms;
            e.to_ms = to_ms;
        } else {
            if from_ms < e.from_ms {
                let mut head = read(from_ms, e.from_ms)?;
                head.append(&mut e.minutes);
                e.minutes = head;
                e.from_ms = from_ms;
            }
            if to_ms > e.to_ms {
                let start = e.to_ms - e.to_ms.rem_euclid(60_000);
                e.minutes.retain(|&m| m * 60_000 < start);
                let mut tail = read(start, to_ms)?;
                e.minutes.append(&mut tail);
                e.to_ms = to_ms;
            }
        }
        Ok(e.minutes
            .iter()
            .copied()
            .filter(|&m| m * 60_000 + 60_000 > from_ms && m * 60_000 < to_ms)
            .collect())
    }

    /// Deletes the whole history of every target; targets, pinned hops and settings stay.
    fn clear_history(&self) -> Result<(), String> {
        lock(&self.store).clear_history().map_err(db)?;
        lock(&self.lost_minutes).clear();
        let now = now_ms();
        let ids: Vec<i64> = {
            let targets = lock(&self.targets);
            for t in targets.values() {
                let mut d = lock(&t.data);
                d.hist = buckets::History::new(KEEP_MS, now);
            }
            targets.keys().copied().collect()
        };
        for id in ids {
            (self.notify)(id);
        }
        Ok(())
    }
}

#[tauri::command(async)]
fn clear_history(core: State<'_, Arc<Core>>) -> Result<(), String> {
    core.clear_history()
}

#[tauri::command(async)]
fn add_target(core: State<'_, Arc<Core>>, req: AddTargetReq) -> Result<IdRes, String> {
    core.add(&req)
}

#[tauri::command]
fn remove_target(core: State<'_, Arc<Core>>, id: String) -> Result<(), String> {
    core.remove(&id)
}

#[tauri::command]
fn set_paused(core: State<'_, Arc<Core>>, id: String, paused: bool) -> Result<(), String> {
    core.pause(&id, paused)
}

#[tauri::command]
fn set_interval(core: State<'_, Arc<Core>>, id: String, interval_s: f64) -> Result<(), String> {
    core.set_interval(&id, interval_s)
}

#[tauri::command]
fn set_order(core: State<'_, Arc<Core>>, ids: Vec<String>) -> Result<(), String> {
    core.order(&ids)
}

#[tauri::command]
fn pin_hop(core: State<'_, Arc<Core>>, target_id: String, ttl: u8) -> Result<IdRes, String> {
    core.pin(&target_id, ttl)
}

#[tauri::command]
fn unpin_hop(core: State<'_, Arc<Core>>, id: String) -> Result<(), String> {
    match row_key(&id) {
        Some(RowKey::Pin(p)) => core.unpin(p),
        _ => Err("no_such_hop".into()),
    }
}

#[tauri::command]
fn get_settings(core: State<'_, Arc<Core>>) -> Settings {
    lock(&core.settings).clone()
}

/// Applies the valid fields of a patch; returns what changed as key and JSON text.
fn apply_settings(s: &mut Settings, p: &SettingsPatch) -> Vec<(&'static str, String)> {
    let ms = |v: f64| v.is_finite() && v > 0.0 && v < 1e6;
    let mut changed = Vec::new();
    if let Some(v) = p.warn_ms.filter(|v| ms(*v)) {
        s.warn_ms = v;
        changed.push(("warnMs", v.to_string()));
    }
    if let Some(v) = p.bad_ms.filter(|v| ms(*v)) {
        s.bad_ms = v;
        changed.push(("badMs", v.to_string()));
    }
    if let Some(v) = p
        .theme
        .as_deref()
        .filter(|v| ["system", "light", "dark"].contains(v))
    {
        s.theme = v.into();
        changed.push(("theme", format!("\"{v}\"")));
    }
    if let Some(v) = p.lang.as_deref().filter(|v| ["ru", "en"].contains(v)) {
        s.lang = v.into();
        changed.push(("lang", format!("\"{v}\"")));
    }
    if let Some(v) = p
        .window
        .as_deref()
        .filter(|v| WINDOWS.iter().any(|(w, _)| w == v))
    {
        s.window = v.into();
        changed.push(("window", format!("\"{v}\"")));
    }
    if let Some(v) = p.probe_cap.filter(|v| PROBE_CAPS.contains(v)) {
        s.probe_cap = v;
        changed.push(("probeCap", v.to_string()));
    }
    if let Some(v) = p.keep_days.filter(|v| KEEP_DAYS.contains(v)) {
        s.keep_days = v;
        changed.push(("keepDays", v.to_string()));
    }
    if let Some(v) = p.close_to_tray {
        s.close_to_tray = v;
        changed.push(("closeToTray", v.to_string()));
    }
    // Not saved: the system's own entry says whether the app starts with it.
    if let Some(v) = p.autostart {
        s.autostart = v;
    }
    if let Some(v) = p.alerts {
        s.alerts = v;
        changed.push(("alerts", v.to_string()));
    }
    if let Some(v) = p.alert_loss_pct.filter(|v| alerts::THRESHOLDS.contains(v)) {
        s.alert_loss_pct = v;
        changed.push(("alertLossPct", v.to_string()));
    }
    if let Some(v) = p.update_check {
        s.update_check = Some(v);
        changed.push(("updateCheck", v.to_string()));
    }
    geo::apply_settings(s, p, &mut changed);
    changed
}

/// Saved settings over the defaults; a value that does not fit is left at its default.
fn load_settings(saved: &[(String, String)]) -> Settings {
    let mut p = SettingsPatch::default();
    for (key, value) in saved {
        let v: serde_json::Value = serde_json::from_str(value).unwrap_or_default();
        match key.as_str() {
            "warnMs" => p.warn_ms = v.as_f64(),
            "badMs" => p.bad_ms = v.as_f64(),
            "theme" => p.theme = v.as_str().map(String::from),
            "lang" => p.lang = v.as_str().map(String::from),
            "window" => p.window = v.as_str().map(String::from),
            "probeCap" => p.probe_cap = v.as_u64().and_then(|x| u32::try_from(x).ok()),
            "keepDays" => p.keep_days = v.as_u64().and_then(|x| u32::try_from(x).ok()),
            "closeToTray" => p.close_to_tray = v.as_bool(),
            "alerts" => p.alerts = v.as_bool(),
            "alertLossPct" => p.alert_loss_pct = v.as_u64().and_then(|x| u32::try_from(x).ok()),
            "updateCheck" => p.update_check = v.as_bool(),
            _ => geo::load_setting(&mut p, key, &v),
        }
    }
    let mut s = Settings::default();
    apply_settings(&mut s, &p);
    s
}

#[tauri::command]
fn set_settings(
    app: AppHandle,
    core: State<'_, Arc<Core>>,
    settings: SettingsPatch,
) -> Result<Settings, String> {
    // Starting with the system is an entry of the system (the registry on Windows): change it
    // first, and keep the setting as the system has it.
    if let Some(on) = settings.autostart {
        let a = app.autolaunch();
        let done = if on { a.enable() } else { a.disable() };
        done.map_err(|e| format!("autostart_failed: {e}"))?;
    }
    core.change_settings(&settings)
}

/// Brings the window up, for the interface of another window or a test.
#[tauri::command]
fn show_window(app: AppHandle) {
    tray::show_main(&app);
}

#[tauri::command]
fn recent_inputs(core: State<'_, Arc<Core>>) -> Vec<String> {
    lock(&core.recent).clone()
}

/// What a report needs of one target, owned, so the report can borrow it.
struct ReportData {
    host: String,
    probe: ProbeKind,
    interval_s: f64,
    rounds: Vec<RoundRecord>,
    hops: Vec<HopStats>,
    names: Vec<Option<String>>,
    places: Vec<whilo_trace_store::report::HopPlace>,
    changes: Vec<RouteChange>,
    timeline: Vec<Bucket>,
    verdict: Verdict,
    pinned: Vec<PinnedLine>,
}

fn safe_name(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

impl Core {
    /// Rounds of `[from_ms, to_ms)`: from memory when it has them, else from disk.
    fn rounds_of(
        &self,
        data: &Mutex<TargetData>,
        id: i64,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<Vec<RoundRecord>, String> {
        {
            let mut d = lock(data);
            if from_ms >= d.hist.complete_from() {
                return Ok(d.hist.rounds_between(from_ms, to_ms).to_vec());
            }
        }
        lock(&self.reader)
            .load_rounds(id, from_ms, to_ms)
            .map_err(db)
    }

    /// Writes the report into a new folder under `req.dir`, or under `<docs>/Whilo Trace`.
    fn export(&self, req: ReportReq, docs: Option<PathBuf>) -> Result<ExportRes, String> {
        let (from_ms, to_ms) = (req.from_ms.min(req.to_ms), req.from_ms.max(req.to_ms));
        // A live window ends with its bucket, later than now: the report ends when it is made.
        let to_ms = to_ms.min(now_ms());
        if to_ms <= from_ms {
            return Err("io: empty period".into());
        }
        // Targets in the order of the rows, with the hops pinned from them.
        let mut wanted: Vec<(i64, Vec<u8>)> = Vec::new();
        for row in &req.rows {
            let (tid, ttl) = match row_key(row) {
                Some(RowKey::Target(t)) => (t, None),
                Some(RowKey::Pin(p)) => match lock(&self.pins).get(&p) {
                    Some(pin) => (pin.target_id, Some(pin.ttl)),
                    None => continue,
                },
                None => continue,
            };
            let i = match wanted.iter().position(|(t, _)| *t == tid) {
                Some(i) => i,
                None => {
                    wanted.push((tid, Vec::new()));
                    wanted.len() - 1
                }
            };
            if let Some(ttl) = ttl {
                if !wanted[i].1.contains(&ttl) {
                    wanted[i].1.push(ttl);
                }
            }
        }
        let mut datas: Vec<ReportData> = Vec::new();
        for (tid, ttls) in wanted {
            let (host, probe, interval_s, data) = {
                let targets = lock(&self.targets);
                let Some(t) = targets.get(&tid) else { continue };
                (t.host.clone(), t.probe, t.interval_s, t.data.clone())
            };
            let rounds = self.rounds_of(&data, tid, from_ms, to_ms)?;
            let changes = route_changes(&rounds);
            // No round reached the destination in the period: it is where the nearest round
            // found it, as on the screen.
            let toward = match rounds.last() {
                Some(last) if !rounds.iter().any(|r| r.reached) => lock(&self.reader)
                    .dest_ttl_near(tid, last.dst, from_ms, to_ms)
                    .map_err(db)?,
                _ => None,
            };
            let hops = hop_stats_toward(&rounds, toward);
            let v = verdict(&rounds, &hops);
            // What the rounds of the period did: the interval may have changed since.
            let interval_s = report::round_interval_s(&rounds, interval_s);
            let n = report::bucket_count(to_ms - from_ms, interval_s, 300);
            let line = timeline(&rounds, None, from_ms, to_ms, n, None);
            let pinned = ttls
                .into_iter()
                .map(|ttl| {
                    let info = hops.iter().find(|h| h.ttl == ttl);
                    // A hop that kept silent in the period is known by who answered when pinned.
                    let addr = info.and_then(|h| h.addr).or_else(|| {
                        lock(&self.pins)
                            .values()
                            .find(|p| p.target_id == tid && p.ttl == ttl)
                            .and_then(|p| p.addr.as_ref())
                            .and_then(|a| a.parse().ok())
                    });
                    PinnedLine {
                        ttl,
                        addr,
                        name: addr.and_then(|a| self.net.dns.name(a)),
                        timeline: timeline(&rounds, Some(ttl), from_ms, to_ms, n, toward),
                        silent: info.is_some_and(|h| h.status == HopStatus::Silent),
                    }
                })
                .collect();
            datas.push(ReportData {
                host,
                probe,
                interval_s,
                rounds,
                hops,
                names: Vec::new(),
                places: Vec::new(),
                changes,
                timeline: line,
                verdict: v,
                pinned,
            });
        }
        if datas.is_empty() {
            return Err("no_such_target".into());
        }
        // Reverse DNS runs in the background; give pending names a moment.
        let ask = |d: &ReportData| -> Vec<Option<String>> {
            d.hops
                .iter()
                .map(|h| h.addr.and_then(|a| self.net.dns.name(a)))
                .collect()
        };
        let mut names: Vec<Vec<Option<String>>> = datas.iter().map(ask).collect();
        if names.iter().flatten().any(Option::is_none) {
            std::thread::sleep(Duration::from_millis(600));
            names = datas.iter().map(ask).collect();
        }
        for (d, n) in datas.iter_mut().zip(names) {
            d.names = n;
        }
        // Where the hops are and whose networks, as the trace screen has them.
        let settings = lock(&self.settings).clone();
        for d in &mut datas {
            d.places = self
                .geo
                .hop_places(d.rounds.last().map(|r| r.dst), &d.hops, &settings);
        }

        let generated_ms = now_ms();
        let lang = lock(&self.settings).lang.clone();
        // The route map the interface drew: map.png, and inline in report.html.
        let map = req.map_png_base64.as_deref().and_then(geo::png_of);
        let doc = Document {
            sections: datas
                .iter()
                .map(|d| Section {
                    report: Report {
                        host: &d.host,
                        dst: d.rounds.last().map(|r| r.dst),
                        probe: d.probe,
                        from_ms,
                        to_ms,
                        tz_offset_min: req.tz_offset_min,
                        interval_s: d.interval_s,
                        hops: &d.hops,
                        names: &d.names,
                        places: &d.places,
                        changes: &d.changes,
                        timeline: &d.timeline,
                        verdict: &d.verdict,
                        generated_ms,
                    },
                    pinned: d
                        .pinned
                        .iter()
                        .map(|p| PinnedLine {
                            ttl: p.ttl,
                            addr: p.addr,
                            name: p.name.clone(),
                            timeline: p.timeline.clone(),
                            silent: p.silent,
                        })
                        .collect(),
                })
                .collect(),
            from_ms,
            to_ms,
            tz_offset_min: req.tz_offset_min,
            generated_ms,
            // Exactly what the dialog shows, in its language; none when it shows none. A report
            // of the simulated network says first that its data is made up.
            findings: Some(
                self.net
                    .simulated
                    .then(|| simulated_note(&lang).to_string())
                    .into_iter()
                    .chain(req.findings.iter().cloned())
                    .collect(),
            ),
            lang: &lang,
            map_png: map.as_deref(),
        };

        let formats: Vec<&str> = {
            let known: Vec<&str> = ["html", "png", "csv", "json"]
                .into_iter()
                .filter(|f| req.formats.iter().any(|x| x == f))
                .collect();
            if known.is_empty() {
                vec!["html"]
            } else {
                known
            }
        };
        let mut files: Vec<(&str, Vec<u8>)> = Vec::new();
        for f in formats {
            match f {
                "html" => files.push(("report.html", report::document_html(&doc).into_bytes())),
                "csv" => {
                    files.push(("hops.csv", report::document_hops_csv(&doc).into_bytes()));
                    let samples: Vec<(&str, &[RoundRecord])> = datas
                        .iter()
                        .map(|d| (d.host.as_str(), d.rounds.as_slice()))
                        .collect();
                    files.push((
                        "samples.csv",
                        report::document_samples_csv(&samples).into_bytes(),
                    ));
                }
                "json" => files.push(("report.json", report::document_json(&doc).into_bytes())),
                "png" => {
                    if let Some(png) = req.png_base64.as_deref().and_then(decode_base64) {
                        files.push(("timeline.png", png));
                    }
                }
                _ => {}
            }
        }
        if let Some(png) = &map {
            files.push(("map.png", png.clone()));
        }

        let base: PathBuf = match req.dir.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None => docs.ok_or("io: no Documents folder")?.join("Whilo Trace"),
        };
        let name = match datas.as_slice() {
            [one] => safe_name(&one.host),
            _ => "whilo-trace".to_string(),
        };
        // The folder name marks the CSV and JSON of the simulated network too.
        let sim = if self.net.simulated { "-simulated" } else { "" };
        let stem = format!(
            "{name}{sim}-{}",
            report::file_stamp(to_ms, req.tz_offset_min)
        );
        let mut dir = base.join(&stem);
        let mut k = 2;
        while dir.exists() {
            dir = base.join(format!("{stem}-{k}"));
            k += 1;
        }
        std::fs::create_dir_all(&dir).map_err(io)?;
        let mut written = Vec::new();
        for (name, body) in files {
            std::fs::write(dir.join(name), body).map_err(io)?;
            written.push(name.to_string());
        }
        Ok(ExportRes {
            dir: dir.display().to_string(),
            files: written,
        })
    }
}

#[tauri::command(async)]
fn export_report(
    app: AppHandle,
    core: State<'_, Arc<Core>>,
    req: ReportReq,
) -> Result<ExportRes, String> {
    core.export(req, app.path().document_dir().ok())
}

/// Folder dialog for the report. Runs off the main thread: the dialog blocks until it closes.
#[tauri::command]
async fn pick_folder(app: AppHandle) -> Result<Option<String>, String> {
    use tauri_plugin_dialog::DialogExt;
    let start = app
        .path()
        .document_dir()
        .ok()
        .map(|d| d.join("Whilo Trace"))
        .filter(|d| d.is_dir())
        .or_else(|| app.path().document_dir().ok());
    let title = match app.try_state::<Arc<Core>>() {
        Some(core) if lock(&core.settings).lang == "en" => "Folder for the report",
        _ => "Папка для отчета",
    };
    let picked = tauri::async_runtime::spawn_blocking(move || {
        let mut dialog = app.dialog().file().set_title(title);
        if let Some(window) = app.get_webview_window("main") {
            dialog = dialog.set_parent(&window);
        }
        if let Some(dir) = start {
            dialog = dialog.set_directory(dir);
        }
        dialog.blocking_pick_folder()
    })
    .await
    .map_err(io)?;
    Ok(picked
        .and_then(|p| p.into_path().ok())
        .map(|p| p.display().to_string()))
}

/// Files a report writes; `open_folder` opens no other kind of file.
const REPORT_FILES: [&str; 4] = ["html", "png", "csv", "json"];

/// What `open_folder` may open: a folder, or a file of a report (opened in its default program).
fn openable(path: &str) -> Result<PathBuf, String> {
    let path = path.trim();
    #[cfg(windows)]
    let path = path.replace('/', "\\");
    let p = PathBuf::from(path);
    let report_file = || {
        p.is_file()
            && p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| REPORT_FILES.iter().any(|x| e.eq_ignore_ascii_case(x)))
    };
    if p.is_dir() || report_file() {
        Ok(p)
    } else {
        Err(io(format!("not a report folder or file: {}", p.display())))
    }
}

/// Shows a report folder, or opens a file of it: the report dialog opens report.html this way.
#[tauri::command]
fn open_folder(path: String) -> Result<(), String> {
    let p = openable(&path)?;
    #[cfg(windows)]
    let cmd = "explorer";
    #[cfg(target_os = "macos")]
    let cmd = "open";
    #[cfg(all(unix, not(target_os = "macos")))]
    let cmd = "xdg-open";
    std::process::Command::new(cmd)
        .arg(&p)
        .spawn()
        .map(|_| ())
        .map_err(io)
}

/// Accepts a plain base64 string or a `data:` URL.
fn decode_base64(s: &str) -> Option<Vec<u8>> {
    let s = s.rsplit(',').next()?;
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let bytes: Vec<u8> = s
        .bytes()
        .filter(|c| !c.is_ascii_whitespace() && *c != b'=')
        .collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut acc = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            acc |= val(c)? << (18 - 6 * i);
        }
        let n = chunk.len().saturating_sub(1);
        out.extend_from_slice(&acc.to_be_bytes()[1..1 + n]);
    }
    Some(out)
}

/// The window behind the page in the page's own background (`--bg` in ui/base/tokens.css): its edges stay in
/// the theme while the window grows and before the first paint, instead of flashing white.
fn window_background(dark: bool) -> tauri::window::Color {
    if dark {
        tauri::window::Color(0x1C, 0x1C, 0x1C, 255)
    } else {
        tauri::window::Color(0xED, 0xED, 0xED, 255)
    }
}

/// The page tells which theme it shows (the "system" setting follows the system theme).
#[tauri::command]
fn set_background(window: tauri::WebviewWindow, dark: bool) -> Result<(), String> {
    window
        .set_background_color(Some(window_background(dark)))
        .map_err(|e| format!("io: {e}"))
}

/// A change of the route as the interface takes it.
fn change_out(c: &RouteChange) -> RouteChangeOut {
    let ip = |a: Option<IpAddr>| a.map(|a| a.to_string());
    let (kind, ttl, from, to) = match &c.change {
        RouteChangeKind::Address { from, to } => ("address", None, ip(Some(*from)), ip(Some(*to))),
        RouteChangeKind::Router { ttl, from, to } => ("router", Some(*ttl), ip(*from), ip(*to)),
        RouteChangeKind::Length { from, to } => {
            ("length", None, Some(from.to_string()), Some(to.to_string()))
        }
    };
    RouteChangeOut {
        t_ms: c.ts_ms,
        kind: kind.into(),
        ttl,
        from,
        to,
    }
}

/// How often the core looks whether a day has passed since the last check for a newer version.
const RELEASE_LOOK: Duration = Duration::from_secs(3600);

/// Looks for a newer Whilo Trace once a day, while the user said yes to it; never on the
/// simulated network. The day of the check is kept before it goes out: answered or not, the
/// next one is tomorrow.
fn watch_releases(core: Arc<Core>) {
    let _ = std::thread::Builder::new()
        .name("releases".into())
        .spawn(move || {
            std::thread::sleep(Duration::from_secs(60));
            loop {
                let on = lock(&core.settings).update_check == Some(true);
                let today = (now_ms() / DAY_MS).to_string();
                let last = lock(&core.store)
                    .settings()
                    .ok()
                    .and_then(|all| all.into_iter().find(|(k, _)| k == "updateDay"))
                    .map(|(_, v)| v);
                if on && last.as_deref() != Some(today.as_str()) {
                    let _ = lock(&core.store).set_setting("updateDay", &today);
                    let updater = whilo_trace_geo::update::Updater::with_base(newver::LATEST_API);
                    match updater.fetch_text("latest", 256 * 1024) {
                        Ok(json) => {
                            *lock(&core.newer) = newver::newer_in(&json, env!("CARGO_PKG_VERSION"));
                        }
                        Err(e) => errlog::log(&format!("release check: {e}")),
                    }
                }
                std::thread::sleep(RELEASE_LOOK);
            }
        });
}

impl Core {
    /// `compare_periods`: the target over two periods, hop by hop.
    fn compare_periods(&self, req: &contract::CompareReq) -> Result<contract::CompareRes, String> {
        let tid = self.target_of(&req.target)?;
        let data = lock(&self.targets)
            .get(&tid)
            .map(|t| t.data.clone())
            .ok_or_else(|| "no_such_target".to_string())?;
        let now = now_ms();
        let span = |r: [i64; 2]| (r[0].min(r[1]), r[0].max(r[1]).min(now));
        let (a0, a1) = span(req.before);
        let (b0, b1) = span(req.after);
        let before = self.rounds_of(&data, tid, a0, a1)?;
        let after = self.rounds_of(&data, tid, b0, b1)?;
        Ok(compare::compare(&before, &after))
    }
}

#[tauri::command(async)]
fn compare_periods(
    core: State<'_, Arc<Core>>,
    req: contract::CompareReq,
) -> Result<contract::CompareRes, String> {
    core.compare_periods(&req)
}

/// Opens an address in the browser of the system.
fn open_url(url: &str) -> Result<(), String> {
    #[cfg(windows)]
    let cmd = "explorer";
    #[cfg(target_os = "macos")]
    let cmd = "open";
    #[cfg(all(unix, not(target_os = "macos")))]
    let cmd = "xdg-open";
    std::process::Command::new(cmd)
        .arg(url)
        .spawn()
        .map(|_| ())
        .map_err(io)
}

/// Opens the page of the latest release in the browser.
#[tauri::command]
fn open_releases() -> Result<(), String> {
    open_url(newver::RELEASES_PAGE)
}

/// Pages of the project that the About block of the settings links to. The interface names one,
/// so no other address can be opened from it.
fn page_url(page: &str) -> Option<&'static str> {
    Some(match page {
        "repo" => "https://github.com/Whilo-Labs/whilo-trace",
        "license" => "https://github.com/Whilo-Labs/whilo-trace#license",
        "signing" => "https://github.com/Whilo-Labs/whilo-trace#code-signing-policy",
        _ => return None,
    })
}

/// Opens a page of the project in the browser: "repo", "license" or "signing".
#[tauri::command]
fn open_page(page: String) -> Result<(), String> {
    open_url(page_url(&page).ok_or("invalid_page")?)
}

/// How often the alerts look at the rounds.
const ALERT_EVERY: Duration = Duration::from_secs(5);

/// The alert of one target: on or not, and where its loss starts counting (the start of the app
/// or the end of its last outage).
struct Track {
    active: Option<alerts::Active>,
    loss_from: i64,
}

impl Core {
    /// Looks at every running target once: raises and clears alerts in `states`, and tells `send`
    /// (title, text) what changed. Returns the targets with an alert, and the running targets.
    fn alert_pass(
        &self,
        states: &mut HashMap<i64, Track>,
        started_ms: i64,
        send: &dyn Fn(&str, &str),
    ) -> (usize, usize) {
        let s = lock(&self.settings).clone();
        let running: Vec<(i64, String, Arc<Mutex<TargetData>>)> = lock(&self.targets)
            .iter()
            .filter(|(_, t)| !t.paused)
            .map(|(&id, t)| (id, t.host.clone(), t.data.clone()))
            .collect();
        states.retain(|id, _| s.alerts && running.iter().any(|r| r.0 == *id));
        if !s.alerts {
            return (0, running.len());
        }
        let threshold = f64::from(s.alert_loss_pct);
        let now = now_ms();
        for (id, host, data) in &running {
            let (rounds, answered) = {
                let mut d = lock(data);
                let answered = d
                    .hist
                    .rounds_between(now - KEEP_MS, now + 1)
                    .iter()
                    .rev()
                    .any(|r| r.reached);
                let recent = d
                    .hist
                    .rounds_between(now - alerts::LOOK_BACK_MS, now + 1)
                    .to_vec();
                (recent, answered)
            };
            // Loss from before the app started was never watched: it counts from the start.
            let track = states.entry(*id).or_insert_with(|| Track {
                active: None,
                loss_from: started_ms,
            });
            let cond = alerts::assess(&rounds, now, threshold, answered, track.loss_from);
            let (next, change) = alerts::step(track.active, &cond, threshold);
            track.active = next;
            if change == Some(alerts::Change::Answers) {
                // After an outage the loss is judged over the rounds since its end.
                track.loss_from = now;
            }
            if let Some(c) = change {
                let (title, body) = alerts::text(host, c, &cond, &s.lang);
                send(&title, &body);
            }
        }
        let alerting = states.values().filter(|t| t.active.is_some()).count();
        (alerting, running.len())
    }

    /// Whether the window has gone to the notification area before; marks it as gone.
    fn first_hide(&self) -> bool {
        if self.tray_hint.swap(true, Ordering::SeqCst) {
            return false;
        }
        let _ = lock(&self.store).set_setting("trayHint", "true");
        true
    }
}

/// Watches the targets for alerts for as long as the app runs: notifications and the tray icon.
fn watch_alerts(app: AppHandle, core: Arc<Core>, simulated: bool) {
    let _ = std::thread::Builder::new()
        .name("alerts".into())
        .spawn(move || {
            let mut states: HashMap<i64, Track> = HashMap::new();
            let started_ms = now_ms();
            let mut shown: Option<(usize, usize, String)> = None;
            loop {
                std::thread::sleep(ALERT_EVERY);
                let lang = lock(&core.settings).lang.clone();
                let send = |title: &str, body: &str| {
                    // Made-up data must not pass for real.
                    let title = if simulated {
                        format!(
                            "{title} ({})",
                            if lang == "en" {
                                "simulated"
                            } else {
                                "имитация"
                            }
                        )
                    } else {
                        title.to_string()
                    };
                    eprintln!("alert: {title}: {body}");
                    let _ = app.notification().builder().title(title).body(body).show();
                };
                let (alerting, targets) = core.alert_pass(&mut states, started_ms, &send);
                let now = (alerting, targets, lang.clone());
                if shown.as_ref() != Some(&now) {
                    tray::set_alerts(&app, alerting, targets, &lang);
                    shown = Some(now);
                }
            }
        });
}

fn main() {
    let simulate = simulate_value(std::env::var_os("WHILO_TRACE_SIMULATE").as_deref());
    // A portable copy keeps the browser data of its window next to it too.
    if let Some(dir) = whilo_trace_store::portable_dir() {
        if std::env::var_os("WEBVIEW2_USER_DATA_FOLDER").is_none() {
            std::env::set_var("WEBVIEW2_USER_DATA_FOLDER", dir.join("webview"));
        }
    }
    errlog::init(whilo_trace_store::data_dir());
    // Started by the system at sign-in (autostart): straight to the notification area.
    let minimized = std::env::args().any(|a| a == "--minimized");
    let mut builder = tauri::Builder::default();
    // A second copy would probe every target twice, and a pause in one window would not stop the
    // other: it brings up the first window instead. The simulated network sends nothing and has
    // a history of its own, so it may run next to the real app.
    if !simulate {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _, _| {
            tray::show_main(app);
        }));
    }
    builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--minimized"]),
        ))
        .on_window_event(|window, event| {
            if window.label() != "main" {
                return;
            }
            // Minimized or brought back (the taskbar, Alt+Tab): the page learns whether it is seen.
            if let tauri::WindowEvent::Resized(_) = event {
                let hidden = window.is_minimized().unwrap_or(false)
                    || !window.is_visible().unwrap_or(true);
                tray::page_shown(window.app_handle(), !hidden);
            }
            // Closing the window leaves the app in the notification area, probing.
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let core = window.state::<Arc<Core>>();
                let (to_tray, lang) = {
                    let s = lock(&core.settings);
                    (s.close_to_tray, s.lang.clone())
                };
                if !to_tray {
                    return;
                }
                api.prevent_close();
                let _ = window.hide();
                tray::page_shown(window.app_handle(), false);
                if core.first_hide() {
                    let (title, body) = if lang == "en" {
                        (
                            "Whilo Trace keeps running",
                            "The targets are still probed. Open the window or quit from the icon in the notification area.",
                        )
                    } else {
                        (
                            "Whilo Trace работает дальше",
                            "Цели опрашиваются. Открыть окно или выйти можно через значок в области уведомлений.",
                        )
                    };
                    let _ = window
                        .app_handle()
                        .notification()
                        .builder()
                        .title(title)
                        .body(body)
                        .show();
                }
            }
        })
        .setup(move |app| {
            let handle = app.handle().clone();
            let notify: Notify = Arc::new(move |id| {
                let _ = handle.emit("round", id);
            });
            let core = if simulate {
                let db_path = simulated_db_path(default_db_path());
                Core::open_net(db_path, notify, Net::simulated(SimNet::new()))?
            } else {
                Core::open(default_db_path(), notify)?
            };
            geo::wire_app(app, &core.geo);
            core.start_saved()?;
            Core::keep_history_trimmed(core.clone());
            // Whether the app starts with the system is the system's own entry: take it from there.
            let autostart = app.autolaunch().is_enabled().unwrap_or(false);
            let lang = {
                let mut s = lock(&core.settings);
                s.autostart = autostart;
                s.lang.clone()
            };
            tray::build(app, &lang)?;
            watch_alerts(app.handle().clone(), core.clone(), simulate);
            if !simulate {
                watch_releases(core.clone());
            }
            if let Some(window) = app.get_webview_window("main") {
                // The window starts hidden (tauri.conf.json): shown here unless the system
                // started the app at sign-in.
                if !minimized {
                    let _ = window.show();
                }
                tray::page_shown(app.handle(), !minimized);
                let (theme, lang) = {
                    let s = lock(&core.settings);
                    (s.theme.clone(), s.lang.clone())
                };
                let dark = match theme.as_str() {
                    "dark" => true,
                    "light" => false,
                    _ => matches!(window.theme(), Ok(tauri::Theme::Dark)),
                };
                let _ = window.set_background_color(Some(window_background(dark)));
                if simulate {
                    // Made-up data must not pass for real: the title says so.
                    let _ = window.set_title(if lang == "en" {
                        "Whilo Trace (simulated network)"
                    } else {
                        "Whilo Trace (имитация сети)"
                    });
                }
            }
            app.manage(core);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            snapshot,
            add_target,
            remove_target,
            set_paused,
            set_interval,
            set_order,
            pin_hop,
            unpin_hop,
            get_settings,
            set_settings,
            recent_inputs,
            export_report,
            pick_folder,
            open_folder,
            set_background,
            clear_history,
            show_window,
            open_releases,
            open_page,
            compare_periods,
            geo::geo_check,
            geo::geo_download,
            geo::geo_cancel,
            geo::geo_remove,
            geo::save_image
        ])
        .run(tauri::generate_context!())
        .expect("failed to start Whilo Trace");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn about_opens_only_its_own_pages() {
        for page in ["repo", "license", "signing"] {
            let url = page_url(page).unwrap();
            assert!(url.starts_with("https://github.com/Whilo-Labs/whilo-trace"));
        }
        assert_eq!(page_url("https://example.com"), None);
        assert_eq!(open_page("file:///C:/".into()), Err("invalid_page".into()));
    }

    #[test]
    fn decodes_base64() {
        assert_eq!(decode_base64("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(decode_base64("data:image/png;base64,aGk=").unwrap(), b"hi");
        assert_eq!(decode_base64("YWJj").unwrap(), b"abc");
    }

    #[test]
    fn scale_tops_are_round_numbers() {
        assert_eq!(scale_top(&[Some(7.8), None]), 10.0);
        assert_eq!(scale_top(&[Some(16.5)]), 20.0);
        assert_eq!(scale_top(&[Some(128.0)]), 150.0);
        assert_eq!(scale_top(&[Some(231.0)]), 250.0);
        assert_eq!(scale_top(&[Some(0.6)]), 1.0);
        assert_eq!(scale_top(&[None]), 10.0);
    }

    #[test]
    fn intervals_snap_to_the_offered_ones() {
        assert_eq!(snap_interval(2.5), 2.5);
        assert_eq!(snap_interval(0.4), 0.5);
        assert_eq!(snap_interval(7.0), 5.0);
        assert_eq!(snap_interval(1000.0), 60.0);
        assert_eq!(snap_interval(f64::NAN), 2.5);
    }

    #[test]
    fn the_interface_may_set_only_offered_intervals() {
        for s in INTERVALS {
            assert_eq!(offered_interval(s), Ok(s));
        }
        for s in [0.0, 0.4, 2.0, 7.0, 120.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(offered_interval(s).unwrap_err(), "invalid_interval", "{s}");
        }
    }

    #[test]
    fn monitor_messages_become_error_codes() {
        // The texts of the engine's MonitorEvent::Error.
        let no_v4 = whilo_trace_engine::monitor::resolve_v4("::1").unwrap_err();
        assert_eq!(resolve_code(&no_v4), "no_ipv4");
        assert_eq!(
            error_code(&format!("cannot resolve ::1: {no_v4}")),
            "no_ipv4"
        );
        assert_eq!(
            error_code("cannot resolve example.invalid: No such host is known. (os error 11001)"),
            "resolve_failed"
        );
        assert_eq!(
            error_code("cannot open ICMP: Access is denied. (os error 5)"),
            "probe_unavailable: Access is denied. (os error 5)"
        );
        assert_eq!(
            error_code("probe to 1.1.1.1 failed: The handle is invalid. (os error 6)"),
            "probe_unavailable: The handle is invalid. (os error 6)"
        );
        assert_eq!(error_code("cannot open ICMP"), "probe_unavailable");
        assert_eq!(error_code("something else"), "io: something else");
    }

    #[test]
    fn row_ids_round_trip() {
        assert_eq!(row_key("t12"), Some(RowKey::Target(12)));
        assert_eq!(row_key("p7"), Some(RowKey::Pin(7)));
        assert_eq!(row_key("x1"), None);
        assert_eq!(row_key("t"), None);
    }

    #[test]
    fn settings_ignore_values_that_do_not_fit() {
        let s = load_settings(&[
            ("warnMs".into(), "80".into()),
            ("badMs".into(), "-1".into()),
            ("theme".into(), "\"dark\"".into()),
            ("lang".into(), "\"de\"".into()),
            ("window".into(), "\"1h\"".into()),
        ]);
        assert_eq!(s.warn_ms, 80.0);
        assert_eq!(s.bad_ms, 200.0);
        assert_eq!(s.theme, "dark");
        assert_eq!(s.lang, "ru");
        assert_eq!(s.window, "1h");
    }

    use std::net::Ipv4Addr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;
    use whilo_trace_engine::{HopSample, ReplyKind, RoundSpec};

    /// A probe backend that never touches the network: hop 1 and the destination at TTL 2
    /// answer. Counts the rounds it ran.
    struct FakeProber(Arc<AtomicUsize>);

    impl Prober for FakeProber {
        fn round(&mut self, spec: &RoundSpec) -> std::io::Result<Vec<HopSample>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            let hop = |ttl, kind, addr| HopSample {
                ttl,
                kind,
                addr: Some(IpAddr::V4(addr)),
                rtt_us: Some(500 * ttl as u32),
            };
            Ok(vec![
                hop(1, ReplyKind::TimeExceeded, Ipv4Addr::new(10, 0, 1, 1)),
                hop(2, ReplyKind::Echo, spec.dst),
            ])
        }
    }

    fn fake_backend(rounds: &Arc<AtomicUsize>) -> ProberSource {
        let rounds = rounds.clone();
        Arc::new(move || Ok(Box::new(FakeProber(rounds.clone())) as Box<dyn Prober>))
    }

    /// Stops every monitor and waits for it, so the database is closed before its folder goes.
    fn shut_down(core: Arc<Core>) {
        let targets = std::mem::take(&mut *lock(&core.targets));
        for t in targets.into_values() {
            t.monitor.stop_and_join();
        }
        drop(core);
    }

    /// Waits up to `secs` for `done`.
    fn wait_for(secs: u64, what: &str, mut done: impl FnMut() -> bool) {
        let t0 = Instant::now();
        while !done() {
            assert!(t0.elapsed() < Duration::from_secs(secs), "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A folder of its own for one test, removed at the end.
    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir(name: &str) -> TempDir {
        let p = std::env::temp_dir().join(format!(
            "whilo-trace-app-test-{}-{name}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }

    /// One round: `path[i]` says whether TTL i + 1 answered; the last one is the destination.
    fn round(ts_ms: i64, path: &[bool], dst: Ipv4Addr) -> RoundRecord {
        let n = path.len() as u8;
        let hops = path
            .iter()
            .enumerate()
            .map(|(i, &ok)| {
                let ttl = i as u8 + 1;
                if !ok {
                    return HopSample::lost(ttl, ReplyKind::Timeout);
                }
                let (kind, addr) = if ttl == n {
                    (ReplyKind::Echo, dst)
                } else {
                    (ReplyKind::TimeExceeded, Ipv4Addr::new(10, 0, ttl, 1))
                };
                HopSample {
                    ttl,
                    kind,
                    addr: Some(IpAddr::V4(addr)),
                    rtt_us: Some(1000 * ttl as u32),
                }
            })
            .collect();
        RoundRecord {
            ts_ms,
            probe: ProbeKind::Icmp,
            dst: IpAddr::V4(dst),
            path_len: n,
            reached: *path.last().unwrap(),
            hops,
        }
    }

    fn req(window: &str, end_ms: Option<i64>) -> SnapshotReq {
        SnapshotReq {
            window: window.into(),
            end_ms,
            range: None,
            trace: None,
            buckets: 120,
            history_days: None,
        }
    }

    /// A report over an outage: no round of the period reached the destination. The table, the
    /// pinned hop and the screen over the same period still know where it is.
    #[test]
    fn a_report_over_an_outage_knows_where_the_destination_is() {
        let dir = temp_dir("outage");
        let db_path = dir.0.join("history.db");
        let now = now_ms();
        let out_from = now - 420_000;
        let ip = Ipv4Addr::new(10, 0, 0, 5);
        {
            let mut s = Store::open(&db_path).unwrap();
            let a = s.add_target("10.0.0.5").unwrap();
            s.set_paused(a, true).unwrap();
            // A path of 5; for the last seven minutes nothing past hop 2, kept as the monitor
            // keeps it: one silent slot after the last answer.
            for k in 0..240 {
                let ts = now - 600_000 + k * 2500;
                let r = if ts < out_from {
                    round(ts, &[true; 5], ip)
                } else {
                    let mut r = round(ts, &[true, true, false, false, false], ip);
                    r.hops.truncate(3);
                    r.path_len = 3;
                    r
                };
                s.insert_round(a, &r).unwrap();
            }
            s.pin_hop(a, 4, "icmp", Some("10.0.4.1")).unwrap();
        }
        let probes = Arc::new(AtomicUsize::new(0));
        let core = Core::open_with(
            db_path.clone(),
            Arc::new(|_| {}),
            Some(fake_backend(&probes)),
        )
        .unwrap();
        core.start_saved().unwrap();
        let data = lock(&core.targets).values().next().unwrap().data.clone();
        wait_for(20, "history did not load", || lock(&data).hist.len() >= 240);

        let res = core
            .export(
                ReportReq {
                    rows: vec!["t1".into(), "p1".into()],
                    from_ms: out_from,
                    to_ms: now,
                    formats: vec!["html".into(), "csv".into(), "json".into()],
                    tz_offset_min: 0,
                    findings: Vec::new(),
                    png_base64: None,
                    dir: Some(dir.0.display().to_string()),
                    map_png_base64: None,
                },
                None,
            )
            .unwrap();
        let folder = PathBuf::from(&res.dir);
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(folder.join("report.json")).unwrap())
                .unwrap();
        let target = &json["targets"][0];
        let hops = target["hops"].as_array().unwrap();
        assert_eq!(hops.len(), 5, "as many rows as on the screen");
        assert_eq!(hops[4]["is_destination"], true);
        assert_eq!(
            hops[2]["is_destination"], false,
            "not the hop of the outage"
        );
        assert_eq!(target["verdict"]["dest_ttl"], 5);
        assert_eq!(target["verdict"]["dest_loss_pct"], 100.0);
        let csv = std::fs::read_to_string(folder.join("hops.csv")).unwrap();
        assert_eq!(csv.lines().count(), 6, "{csv}");
        let pinned = &target["pinned"][0];
        assert_eq!(pinned["address"], "10.0.4.1");
        let line = pinned["timeline"].as_array().unwrap();
        let lost: u64 = line.iter().map(|b| b["lost"].as_u64().unwrap()).sum();
        assert!(lost >= 40, "rounds of the outage are lost at hop 4: {lost}");

        // On the screen, a period inside the outage (the picked range snaps to 5 s buckets):
        // statuses and the path summary are of the period, not of the window.
        let mut r = req("10m", None);
        r.trace = Some("t1".into());
        r.range = Some([out_from + 10_000, now]);
        let snap = core.snapshot(&r).unwrap();
        assert_eq!(snap.version, env!("CARGO_PKG_VERSION"));
        let row = &snap.targets[0];
        let whole = row.path.as_ref().unwrap();
        let period = row.range_path.as_ref().unwrap();
        assert_eq!(period.hops, whole.hops);
        assert_eq!(whole.origin.as_ref().map(|o| o.ttl), Some(3));
        assert!(
            period.origin.is_none(),
            "nothing answers past hop 2: {period:?}"
        );
        let hops = snap.trace.unwrap().hops;
        assert_eq!(hops.len(), 5);
        assert!(hops[4].dest);
        // A window inside the outage takes the destination from the rounds before it.
        let mut r = req("5m", None);
        r.trace = Some("t1".into());
        let hops = core.snapshot(&r).unwrap().trace.unwrap().hops;
        assert_eq!(hops.len(), 5);
        assert!(hops[4].dest && !hops[2].dest, "{hops:?}");
        shut_down(core);
    }

    /// The route changes of a past window older than memory: found when it is read from disk, and
    /// still there when the window's buckets are used again.
    #[test]
    fn a_past_window_keeps_its_route_changes() {
        let dir = temp_dir("past-changes");
        let db_path = dir.0.join("history.db");
        let now = now_ms();
        let ip = Ipv4Addr::new(10, 0, 0, 5);
        {
            let mut s = Store::open(&db_path).unwrap();
            let a = s.add_target("10.0.0.5").unwrap();
            s.set_paused(a, true).unwrap();
            // Two days ago, an hour of rounds a minute apart; from the 30th on another router
            // answers at hop 2.
            for k in 0..60 {
                let mut r = round(now - 2 * DAY_MS + k * 60_000, &[true; 4], ip);
                if k >= 30 {
                    r.hops[1].addr = Some(IpAddr::V4(Ipv4Addr::new(10, 9, 2, 1)));
                }
                s.insert_round(a, &r).unwrap();
            }
        }
        let probes = Arc::new(AtomicUsize::new(0));
        let core = Core::open_with(
            db_path.clone(),
            Arc::new(|_| {}),
            Some(fake_backend(&probes)),
        )
        .unwrap();
        core.start_saved().unwrap();
        let mut r = req("1h", Some(now - 2 * DAY_MS + 3_600_000));
        r.trace = Some("t1".into());
        let kinds = |s: &Snapshot| -> Vec<(String, Option<u8>)> {
            let t = s.trace.as_ref().unwrap();
            t.changes.iter().map(|c| (c.kind.clone(), c.ttl)).collect()
        };
        let first = core.snapshot(&r).unwrap();
        assert_eq!(kinds(&first), vec![("router".to_string(), Some(2))]);
        let again = core.snapshot(&r).unwrap();
        assert_eq!(kinds(&again), kinds(&first));
    }

    /// Saved history in, snapshots and a report out: the commands without the window.
    /// Monitors use the fake backend, so no probe leaves the machine.
    #[test]
    fn snapshot_and_report_from_a_saved_history() {
        let dir = temp_dir("core");
        let db_path = dir.0.join("history.db");
        let now = now_ms();
        let (ip_a, ip_b) = (Ipv4Addr::new(10, 0, 0, 5), Ipv4Addr::new(10, 0, 0, 9));
        {
            let mut s = Store::open(&db_path).unwrap();
            let a = s.add_target("10.0.0.5").unwrap();
            let b = s.add_target("10.0.0.9").unwrap();
            s.set_paused(a, true).unwrap();
            s.set_paused(b, true).unwrap();
            // The last 10 minutes, a round every 2.5 s. Target a: hop 2 never answers,
            // hop 3 and the destination lose rounds 20..30 together.
            for k in 0..240 {
                let ts = now - 600_000 + k * 2500;
                let lost = (20..30).contains(&k);
                s.insert_round(a, &round(ts, &[true, false, !lost, !lost], ip_a))
                    .unwrap();
                s.insert_round(b, &round(ts, &[true, true], ip_b)).unwrap();
            }
            // Two days ago: an hour of rounds, every tenth lost.
            for k in 0..60 {
                let ts = now - 2 * DAY_MS + k * 60_000;
                s.insert_round(a, &round(ts, &[true, true, true, k % 10 != 0], ip_a))
                    .unwrap();
            }
            s.pin_hop(a, 1, "icmp", Some("10.0.1.1")).unwrap();
        }

        let probes = Arc::new(AtomicUsize::new(0));
        let core = Core::open_with(
            db_path.clone(),
            Arc::new(|_| {}),
            Some(fake_backend(&probes)),
        )
        .unwrap();
        core.start_saved().unwrap();
        let datas: Vec<Arc<Mutex<TargetData>>> = lock(&core.targets)
            .values()
            .map(|t| t.data.clone())
            .collect();
        assert_eq!(datas.len(), 2);
        wait_for(20, "history did not load", || {
            datas.iter().all(|d| lock(d).hist.len() >= 240)
        });
        let rounds_in = |from: i64, to: i64| {
            (0..240)
                .map(|k| now - 600_000 + k * 2500)
                .filter(|ts| (from..to).contains(ts))
                .count() as u32
        };

        let mut r = req("10m", None);
        r.trace = Some("t1".into());
        let snap = core.snapshot(&r).unwrap();
        assert!(snap.live);
        assert_eq!((snap.n, snap.bucket_ms), (120, 5000.0));
        assert_eq!(snap.to_ms - snap.from_ms, 600_000);
        assert!(snap.from_ms <= now && now < snap.to_ms);
        let ids: Vec<&str> = snap.targets.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["t1", "t2", "p1"]);
        let a = &snap.targets[0];
        assert_eq!(
            (a.host.as_str(), a.ip.as_deref()),
            ("10.0.0.5", Some("10.0.0.5"))
        );
        assert!(a.paused);
        assert_eq!(a.series.len(), 120);
        assert_eq!(a.status, "loss");
        // Every round in the window. It ends at the snapshot, so its oldest rounds leave it while the
        // history loads: 238 or 239 when that is quick, fewer on a slow machine.
        assert_eq!(a.stats.sent, rounds_in(snap.from_ms, snap.to_ms));
        assert!(!a.loss.is_empty() && a.partial.is_empty());
        // Probes per bucket: every round of the window, the 10 lost ones without an answer.
        assert_eq!((a.sent_n.len(), a.lost_n.len()), (120, 120));
        assert_eq!(a.sent_n.iter().sum::<u32>(), a.stats.sent);
        assert_eq!(a.lost_n.iter().sum::<u32>(), 10);
        assert!(
            a.stats.status.is_none(),
            "a status of its own only for a period"
        );
        let path = a.path.as_ref().unwrap();
        assert_eq!(path.hops, 4);
        assert_eq!(path.origin.as_ref().map(|o| o.ttl), Some(3));
        assert_eq!(path.silent, vec![2]);
        let b = &snap.targets[1];
        assert_eq!((b.status.as_str(), b.loss.len()), ("ok", 0));
        assert!(b.stats.avg.is_some_and(|v| (v - 2.0).abs() < 1e-9));
        let p = &snap.targets[2];
        assert_eq!((p.hop_of.as_deref(), p.hop), (Some("t1"), Some(1)));
        assert_eq!((p.host.as_str(), p.status.as_str()), ("10.0.1.1", "ok"));
        assert!(p.paused, "a pinned hop of a paused target is paused too");
        assert!(p.path.is_none());
        assert_eq!(p.sent_n.iter().sum::<u32>(), p.stats.sent);
        let trace = snap.trace.as_ref().unwrap();
        assert_eq!(trace.target, "t1");
        assert_eq!(trace.hops.len(), 4);
        let silent = &trace.hops[1];
        assert_eq!(silent.status, "silent");
        assert!(silent.series.iter().all(Option::is_none));
        assert!(silent.loss.is_empty() && silent.partial.is_empty());
        assert_eq!(silent.stats.loss_pct, 0.0, "a silent hop is not loss");
        let st = &silent.stats;
        assert_eq!(
            (st.avg, st.min, st.max, st.last, st.jitter),
            (None, None, None, None, None)
        );
        assert_eq!(silent.lost_n, silent.sent_n, "no probe answered");
        assert!(!trace.hops[2].loss.is_empty(), "loss on the path at hop 3");
        assert!(trace.hops[2].origin && trace.hops[3].dest);
        assert_eq!(
            trace.hops[2].by_probe.get("icmp").map(String::as_str),
            Some("loss")
        );
        assert_eq!(trace.rounds, a.stats.sent);
        assert!(!snap.history.loss.is_empty());
        assert_eq!(snap.history.to_ms - snap.history.from_ms, DAY_MS);
        assert_eq!(snap.rate_pps, 0.0, "paused targets send nothing");
        assert_eq!(snap.probes_available, ["icmp"]);

        // Only a target row has a trace.
        for id in ["p1", "t99", "x1", ""] {
            let mut r = req("10m", None);
            r.trace = Some(id.into());
            assert!(core.snapshot(&r).unwrap().trace.is_none(), "{id}");
        }

        // A picked period is [from, to): the bucket that starts at `to` is not in it.
        let picked = |range: [i64; 2]| {
            let mut r = req("10m", None);
            r.range = Some(range);
            r.trace = Some("t1".into());
            core.snapshot(&r).unwrap()
        };
        let f0 = snap.from_ms;
        for range in [[f0 + 60_000, f0 + 70_000], [f0 + 70_000, f0 + 60_000]] {
            let rs = picked(range).targets[0].range_stats.clone().unwrap();
            assert_eq!(rs.sent, 4, "two buckets of two rounds, {range:?}");
        }
        // The loss of rounds 20..30 is in this period: statuses for it follow the window's rules.
        let lossy = picked([f0 + 30_000, f0 + 90_000]);
        let rs = |row: &Row| row.range_stats.clone().unwrap();
        let ta = &lossy.targets[0];
        assert_eq!(rs(ta).sent, rounds_in(f0 + 30_000, f0 + 90_000));
        assert_eq!(rs(ta).status.as_deref(), Some("loss"));
        assert!((rs(ta).loss_pct - 100.0 * 10.0 / rs(ta).sent as f64).abs() < 1e-3);
        assert_eq!(rs(&lossy.targets[1]).status.as_deref(), Some("ok"));
        assert_eq!(
            rs(&lossy.targets[2]).status.as_deref(),
            Some("ok"),
            "pinned hop 1"
        );
        let hops = &lossy.trace.as_ref().unwrap().hops;
        let hop_st = |i: usize| hops[i].range_stats.clone().unwrap();
        assert_eq!(hop_st(1).status.as_deref(), Some("silent"));
        assert_eq!(hop_st(1).loss_pct, 0.0);
        assert_eq!(hop_st(2).status.as_deref(), Some("loss"));
        assert_eq!(hop_st(3).status.as_deref(), Some("loss"));
        // The last minute has no loss: the same target is fine there.
        let clean = picked([snap.to_ms - 60_000, snap.to_ms]);
        assert_eq!(rs(&clean.targets[0]).status.as_deref(), Some("ok"));
        let hops = &clean.trace.as_ref().unwrap().hops;
        assert_eq!(
            hops[2].range_stats.as_ref().unwrap().status.as_deref(),
            Some("ok")
        );
        // A period outside the window has no rounds.
        let outside = picked([f0 - 20_000, f0 - 10_000]);
        let rs0 = rs(&outside.targets[0]);
        assert_eq!((rs0.sent, rs0.status.as_deref()), (0, Some("ok")));
        assert!(rs0.avg.is_none());

        // Order, pins, interval and settings are kept in the database.
        core.order(&["p1".into(), "t2".into()]).unwrap();
        let ids: Vec<String> = core
            .snapshot(&req("10m", None))
            .unwrap()
            .targets
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ids, ["p1", "t2", "t1"]);
        assert_eq!(
            core.pin("t1", 2).unwrap_err(),
            "no_such_hop",
            "a silent hop"
        );
        assert_eq!(core.pin("t1", 3).unwrap().id, "p2");
        assert_eq!(core.pin("t1", 3).unwrap().id, "p2", "pinned once");
        assert_eq!(core.pin("t9", 1).unwrap_err(), "no_such_target");
        assert_eq!(
            core.set_interval("t2", 7.0).unwrap_err(),
            "invalid_interval"
        );
        assert_eq!(core.set_interval("t9", 5.0).unwrap_err(), "no_such_target");
        core.set_interval("t2", 5.0).unwrap();
        core.pause("t2", false).unwrap();
        core.pause("t2", true).unwrap();
        // What add_target refuses before any lookup.
        let add = |host: &str, interval_s: Option<f64>| {
            core.add(&AddTargetReq {
                host: host.into(),
                probe: None,
                interval_s,
            })
        };
        assert_eq!(add("bad host", None).unwrap_err(), "invalid_host");
        assert_eq!(add("10.0.0.11", Some(3.0)).unwrap_err(), "invalid_interval");
        assert_eq!(add("::1", Some(1.0)).unwrap_err(), "no_ipv4");
        assert_eq!(add("10.0.0.9", None).unwrap().id, "t2", "already there");
        let s = core
            .change_settings(&SettingsPatch {
                lang: Some("en".into()),
                warn_ms: Some(80.0),
                theme: Some("blue".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            (s.lang.as_str(), s.warn_ms, s.theme.as_str()),
            ("en", 80.0, "system")
        );
        {
            let st = Store::open(&db_path).unwrap();
            let t2 = st
                .targets()
                .unwrap()
                .into_iter()
                .find(|t| t.id == 2)
                .unwrap();
            assert_eq!((t2.interval_ms, t2.paused), (5000, true));
            assert_eq!(load_settings(&st.settings().unwrap()).warn_ms, 80.0);
            assert_eq!(st.pins().unwrap().len(), 2);
        }

        // Two days back: older than memory, read from disk.
        let end = now - 2 * DAY_MS + 3_600_000;
        let past = core.snapshot(&req("1h", Some(end))).unwrap();
        assert!(!past.live);
        assert!(past.to_ms >= end && past.to_ms - end < 30_000);
        let pa = past.targets.iter().find(|r| r.id == "t1").unwrap();
        assert!(pa.stats.sent >= 59, "{}", pa.stats.sent);
        assert!(
            (pa.stats.loss_pct - 10.0).abs() < 2.0,
            "{}",
            pa.stats.loss_pct
        );
        assert!(!past.history.loss.is_empty());
        let again = core.snapshot(&req("1h", Some(end))).unwrap();
        assert_eq!(again.targets[0].series, past.targets[0].series);

        // A week and a month: the loss two days ago by the minute from disk, the recent loss from
        // memory; the second look comes from the cache.
        for (days, old) in [(7i64, 142u32..=144), (30, 185..=187)] {
            let mut r = req("10m", None);
            r.history_days = Some(days as u32);
            let s = core.snapshot(&r).unwrap();
            let h = &s.history;
            assert_eq!(h.to_ms - h.from_ms, days * DAY_MS);
            assert!(
                h.loss.iter().any(|k| old.contains(k)),
                "{days}: {:?}",
                h.loss
            );
            assert!(h.loss.contains(&199), "{days}: {:?}", h.loss);
            assert_eq!(core.snapshot(&r).unwrap().history.loss, h.loss);
        }

        // A report of two targets and a pinned hop.
        let report_req = || ReportReq {
            rows: vec!["t1".into(), "p1".into(), "t2".into()],
            from_ms: now - 600_000,
            to_ms: now,
            formats: vec!["html".into(), "csv".into(), "json".into(), "png".into()],
            tz_offset_min: 240,
            findings: vec!["Потери начинаются на хопе 3.".into()],
            png_base64: Some("data:image/png;base64,aGk=".into()),
            dir: Some(dir.0.display().to_string()),
            map_png_base64: None,
        };
        let res = core.export(report_req(), None).unwrap();
        assert_eq!(
            res.files,
            [
                "report.html",
                "timeline.png",
                "hops.csv",
                "samples.csv",
                "report.json"
            ]
        );
        // A new folder inside the picked one, named like the core names it for the interface.
        let out = PathBuf::from(&res.dir);
        assert_eq!(out.parent(), Some(dir.0.as_path()));
        let stem = out.file_name().unwrap().to_string_lossy().to_string();
        assert!(stem.starts_with("whilo-trace-"), "{stem}");
        let html = std::fs::read_to_string(out.join("report.html")).unwrap();
        assert!(html.contains("10.0.0.5") && html.contains("10.0.0.9"));
        assert!(html.contains("<li>Потери начинаются на хопе 3.</li>"));
        assert!(!html.contains("Packet loss"), "no findings of the engine");
        assert!(html.contains("Network path report"));
        assert!(html.contains("Hop 1: <span class=\"mono\">10.0.1.1</span>"));
        assert!(html.contains("<span class=\"badge\">No reply to ICMP</span>"));
        let csv = std::fs::read_to_string(out.join("hops.csv")).unwrap();
        assert!(csv.starts_with("target,ttl,"));
        assert!(csv.contains("\n10.0.0.9,2,10.0.0.9,"));
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(out.join("report.json")).unwrap())
                .unwrap();
        assert_eq!(json["targets"].as_array().unwrap().len(), 2);
        assert_eq!(json["targets"][0]["pinned"][0]["ttl"], 1);
        assert_eq!(json["findings"][0], "Потери начинаются на хопе 3.");
        assert!(json["targets"][0].get("findings").is_none());
        assert_eq!(std::fs::read(out.join("timeline.png")).unwrap(), b"hi");
        let res2 = core.export(report_req(), None).unwrap();
        assert_ne!(
            res2.dir, res.dir,
            "a second report does not overwrite the first"
        );
        // One target, no findings in the dialog: the folder has its name, the report no findings.
        let one = core
            .export(
                ReportReq {
                    rows: vec!["t2".into()],
                    findings: Vec::new(),
                    formats: vec!["html".into(), "json".into()],
                    ..report_req()
                },
                None,
            )
            .unwrap();
        let out = PathBuf::from(&one.dir);
        let stem = out.file_name().unwrap().to_string_lossy().to_string();
        assert!(stem.starts_with("10.0.0.9-"), "{stem}");
        let html = std::fs::read_to_string(out.join("report.html")).unwrap();
        assert!(!html.contains("class=\"findings\"") && !html.contains("No notable loss"));
        let json = std::fs::read_to_string(out.join("report.json")).unwrap();
        assert!(!json.contains("No notable loss"));

        // Removing a target takes its pinned hops along.
        core.remove("t1").unwrap();
        let ids: Vec<String> = core
            .snapshot(&req("10m", None))
            .unwrap()
            .targets
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ids, ["t2"]);
        assert_eq!(core.remove("t1").unwrap_err(), "no_such_target");
        shut_down(core);
    }

    #[test]
    fn live_frame_ends_with_the_bucket_of_now() {
        let frame = |range: [i64; 2]| {
            let req = SnapshotReq {
                window: "10m".into(),
                end_ms: None,
                range: Some(range),
                trace: None,
                buckets: 120,
                history_days: None,
            };
            Frame::new(&req, 1_600_002)
        };
        let f = frame([1_000_000 + 7_000, 1_000_000 + 2_000]);
        assert_eq!(f.b, 5000);
        assert_eq!(f.to_ms, 1_605_000);
        assert_eq!(f.from_ms, 1_005_000);
        assert_eq!(f.range, Some(0..1), "cut to the window");
        // Half-open: a period that ends where a bucket starts does not take that bucket.
        assert_eq!(frame([1_010_000, 1_020_000]).range, Some(1..3));
        assert_eq!(frame([1_010_000, 1_020_001]).range, Some(1..4));
        assert_eq!(frame([1_012_500, 1_013_000]).range, Some(1..2));
        assert_eq!(frame([1_600_000, 1_700_000]).range, Some(119..120));
        assert_eq!(
            frame([900_000, 1_000_000]).range,
            Some(0..0),
            "before the window"
        );
        assert_eq!(frame([1_010_000, 1_010_000]).range, Some(0..0), "empty");
    }

    /// Saved targets start as they were saved: a paused one sends nothing until it is resumed,
    /// at its saved interval. What a monitor reports comes back as an error code of the row.
    #[test]
    fn saved_targets_start_as_saved() {
        let dir = temp_dir("start");
        let db_path = dir.0.join("history.db");
        {
            let s = Store::open(&db_path).unwrap();
            let a = s.add_target_with("10.0.0.7", "icmp", Some(500)).unwrap();
            s.set_paused(a, true).unwrap();
            // A literal IPv6 address: the lookup needs no DNS and finds no IPv4 address.
            s.add_target("::1").unwrap();
        }
        let probes = Arc::new(AtomicUsize::new(0));
        let core = Core::open_with(db_path, Arc::new(|_| {}), Some(fake_backend(&probes))).unwrap();
        core.start_saved().unwrap();
        let row = |host: &str| {
            core.snapshot(&req("10m", None))
                .unwrap()
                .targets
                .into_iter()
                .find(|t| t.host == host)
                .unwrap()
        };
        wait_for(10, "no error from the monitor", || {
            row("::1").error.is_some()
        });
        assert_eq!(row("::1").error.as_deref(), Some("no_ipv4"));
        let a = row("10.0.0.7");
        assert!(a.paused && a.error.is_none());
        assert_eq!(a.interval, 0.5);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            probes.load(Ordering::SeqCst),
            0,
            "a paused target sent probes"
        );
        core.pause(&a.id, false).unwrap();
        wait_for(10, "no rounds after resume", || {
            probes.load(Ordering::SeqCst) >= 2
        });
        wait_for(10, "rounds did not reach the row", || {
            row("10.0.0.7").stats.sent >= 1
        });
        core.pause(&a.id, true).unwrap();

        // A backend that cannot open: the row says so with the system's words.
        let dir2 = temp_dir("noprobe");
        let db2 = dir2.0.join("history.db");
        Store::open(&db2).unwrap().add_target("10.0.0.8").unwrap();
        let refuse: ProberSource = Arc::new(|| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "no ICMP here",
            ))
        });
        let core2 = Core::open_with(db2, Arc::new(|_| {}), Some(refuse)).unwrap();
        core2.start_saved().unwrap();
        let error = || {
            core2.snapshot(&req("10m", None)).unwrap().targets[0]
                .error
                .clone()
        };
        wait_for(10, "no error from the backend", || error().is_some());
        assert_eq!(error().as_deref(), Some("probe_unavailable: no ICMP here"));
        shut_down(core);
        shut_down(core2);
    }

    #[test]
    fn only_report_folders_and_files_open() {
        let dir = temp_dir("open");
        let page = dir.0.join("report.html");
        let tool = dir.0.join("tool.exe");
        std::fs::write(&page, "<p>").unwrap();
        std::fs::write(&tool, "MZ").unwrap();
        fn path(p: &std::path::Path) -> String {
            p.display().to_string()
        }
        assert_eq!(openable(&path(&dir.0)).unwrap(), dir.0);
        assert_eq!(openable(&path(&page)).unwrap(), page);
        assert!(openable(&path(&tool)).unwrap_err().starts_with("io: "));
        assert!(openable(&path(&dir.0.join("gone.html"))).is_err());
        assert!(openable("").is_err());
        #[cfg(windows)]
        assert_eq!(openable(&path(&page).replace('\\', "/")).unwrap(), page);
    }

    #[test]
    fn simulation_is_asked_for_by_any_value_but_off() {
        use std::ffi::OsStr;
        for on in ["1", "true", "yes", "on", " 1 ", "anything"] {
            assert!(simulate_value(Some(OsStr::new(on))), "{on}");
        }
        for off in ["", " ", "0", "false", "No", "OFF"] {
            assert!(!simulate_value(Some(OsStr::new(off))), "{off}");
        }
        assert!(!simulate_value(None));
        let real = PathBuf::from("data").join("history.db");
        assert_eq!(
            simulated_db_path(real),
            PathBuf::from("data").join("history-sim.db")
        );
    }

    /// The simulated network end to end. Names under `.example` resolve nowhere for real, and
    /// every hop answers from the made-up network, for an IP address too; the report says the
    /// data is made up.
    #[test]
    fn runs_on_the_simulated_network() {
        let dir = temp_dir("sim");
        let db_path = dir.0.join("history-sim.db");
        let sim = SimNet::with(false, 11);
        let core = Core::open_net(db_path.clone(), Arc::new(|_| {}), Net::simulated(sim)).unwrap();
        let add = |host: &str| {
            core.add(&AddTargetReq {
                host: host.into(),
                probe: None,
                interval_s: Some(0.5),
            })
        };
        for host in [
            "loss.example",
            "down.example",
            "8.8.8.8",
            "unreachable.example",
        ] {
            add(host).unwrap();
        }
        assert_eq!(add("typo.invalid").err().as_deref(), Some("resolve_failed"));
        let datas: Vec<Arc<Mutex<TargetData>>> = lock(&core.targets)
            .values()
            .map(|t| t.data.clone())
            .collect();
        wait_for(20, "no rounds on the simulated network", || {
            datas.iter().all(|d| lock(d).hist.len() >= 6)
        });

        let s = Store::open(&db_path).unwrap();
        let rounds = |host: &str| {
            let t = s
                .targets()
                .unwrap()
                .into_iter()
                .find(|t| t.host == host)
                .unwrap();
            s.load_rounds(t.id, 0, i64::MAX).unwrap()
        };
        let cgnat = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1));
        let loss = rounds("loss.example");
        assert!(loss
            .iter()
            .all(|r| r.hop(2).and_then(|h| h.addr) == Some(cgnat)));
        assert!(loss.iter().any(|r| r.reached));
        assert!(rounds("down.example").iter().all(|r| !r.reached));
        let quad8 = IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8));
        assert!(rounds("8.8.8.8")
            .iter()
            .all(|r| r.dst == quad8 && r.hop(2).and_then(|h| h.addr) == Some(cgnat)));
        wait_for(10, "no simulated hop name", || {
            core.net.dns.name(cgnat).as_deref() == Some("cgnat.provider.example")
        });
        let dst = loss[0].dst;
        wait_for(10, "no name for the destination", || {
            core.net.dns.name(dst).as_deref() == Some("loss.example")
        });

        // The trace as the interface gets it. Lost rounds end at hop 7 and count as lost at every
        // hop from there to the destination, also those lost before it first answered.
        wait_for(20, "no lost rounds to loss.example", || {
            rounds("loss.example").iter().filter(|r| !r.reached).count() >= 2
        });
        let snapshot = |id: &str| {
            let mut r = req("10m", None);
            r.trace = Some(id.into());
            core.snapshot(&r).unwrap()
        };
        let snap = snapshot("t1");
        let t = snap.trace.unwrap();
        let origin: Vec<u8> = t.hops.iter().filter(|h| h.origin).map(|h| h.ttl).collect();
        assert_eq!(origin, [7]);
        assert_eq!(t.hops.iter().filter(|h| h.dest).count(), 1);
        // The destination row of the trace counts the rounds the target row counts.
        let dest = t.hops.iter().find(|h| h.dest).unwrap();
        let row = snap.targets.iter().find(|r| r.id == "t1").unwrap();
        assert_eq!(dest.stats.sent, row.stats.sent);
        assert!((dest.stats.loss_pct - row.stats.loss_pct).abs() < 1e-9);
        // The router that says the destination is unreachable: the end of the path, not the
        // destination.
        let t = snapshot("t4").trace.unwrap();
        assert_eq!(t.hops.last().unwrap().status, "unreachable");
        assert!(t.hops.iter().all(|h| !h.dest && !h.origin));

        // Made-up places: home in Baku at the provider's core, the home network and the
        // provider's NAT drawn at home, every city on the way within reach of light in fibre.
        let snap = snapshot("t1");
        assert_eq!(snap.geo.state, "simulated");
        assert_eq!(snap.geo.source.as_deref(), Some("simulated"));
        let t = snap.trace.unwrap();
        let home = t.home.clone().unwrap();
        assert_eq!(
            (
                home.city.as_deref(),
                home.cc.as_deref(),
                home.source.as_str(),
                home.ttl
            ),
            (Some("Baku"), Some("AZ"), "auto", Some(3))
        );
        assert_eq!((home.lat, home.lon), (40.41, 49.87));
        let place = |ttl: u8| {
            let hop = t.hops.iter().find(|h| h.ttl == ttl).unwrap();
            let g = hop.geo.clone().unwrap();
            (g.level, g.special)
        };
        assert_eq!(place(1), ("own".into(), Some("private".into())));
        assert_eq!(place(2), ("own".into(), Some("cgnat".into())));
        let checked: Vec<(u8, contract::HopGeo)> = t
            .hops
            .iter()
            .filter_map(|h| Some((h.ttl, h.geo.clone()?)))
            .filter(|(_, g)| g.level == "city" && g.verdict.is_some())
            .collect();
        for (ttl, g) in &checked {
            assert_eq!(g.verdict.as_deref(), Some("ok"), "hop {ttl}: {g:?}");
            assert!(g.special.is_none(), "hop {ttl}: {g:?}");
        }
        // The provider's core (TTL 3 and 4), transit routers on the way, and the destination.
        let dest_ttl = t.hops.iter().find(|h| h.dest).unwrap().ttl;
        let ttls: Vec<u8> = checked.iter().map(|(ttl, _)| *ttl).collect();
        assert!(ttls.starts_with(&[3, 4]), "{ttls:?}");
        assert!(ttls.contains(&dest_ttl), "{ttls:?}");
        assert!(ttls.iter().any(|&x| x > 4 && x < dest_ttl), "{ttls:?}");
        assert!(
            checked
                .iter()
                .any(|(_, g)| g.dist_km.is_some_and(|d| d > 100.0)),
            "{checked:?}"
        );
        // No update on the simulated network, whatever it is given: nothing reaches the network.
        let remote = Arc::new(geo::testing::FakeRemote::default());
        let given: Arc<dyn geo::Remote> = remote.clone();
        core.geo.wire(None, Some(given), geo::testing::quiet());
        let res = core
            .geo
            .check(true, std::time::SystemTime::now(), "2026-10-28");
        assert_eq!((res.offer, res.reason.as_str()), (None, "simulated"));
        assert_eq!(core.geo.download("2026-11").unwrap_err(), "geo_unavailable");
        assert_eq!(core.geo.remove().unwrap_err(), "geo_unavailable");
        assert!(remote.checks().is_empty() && remote.downloads() == 0);

        let res = core
            .export(
                ReportReq {
                    rows: vec!["t1".into()],
                    from_ms: 0,
                    to_ms: now_ms() + 1000,
                    formats: vec!["html".into()],
                    tz_offset_min: 0,
                    findings: Vec::new(),
                    png_base64: None,
                    dir: Some(dir.0.display().to_string()),
                    map_png_base64: None,
                },
                None,
            )
            .unwrap();
        assert!(res.dir.contains("loss.example-simulated-"), "{}", res.dir);
        let html = std::fs::read_to_string(PathBuf::from(&res.dir).join("report.html")).unwrap();
        assert!(html.contains(simulated_note("ru")));
        assert!(html.contains("cgnat.provider.example"));
        drop(s);
        shut_down(core);
    }

    use contract::HomeSetting;
    use geo::testing::{bundle, quiet};

    /// The route of the map tests: an address and the round trip in ms per TTL, none for a
    /// hop that never answers. The places are those of `geo::testing::city_db`.
    const ROUTE: [Option<(&str, f64)>; 7] = [
        Some(("192.168.1.1", 1.0)),
        // Baku: home.
        Some(("5.0.20.1", 3.0)),
        Some(("5.0.10.1", 40.0)),
        None,
        // Only its country is known.
        Some(("5.0.30.1", 45.0)),
        // Not in the database.
        Some(("5.0.50.1", 48.0)),
        // Mountain View, too far for 50 ms.
        Some(("5.0.40.5", 50.0)),
    ];

    /// A round along ROUTE, the last hop the destination; `extra_ms` is added to every round
    /// trip.
    fn round_via(ts_ms: i64, extra_ms: f64) -> RoundRecord {
        let n = ROUTE.len() as u8;
        let hops = ROUTE
            .iter()
            .enumerate()
            .map(|(i, hop)| {
                let ttl = i as u8 + 1;
                let Some((addr, ms)) = hop else {
                    return HopSample::lost(ttl, ReplyKind::Timeout);
                };
                HopSample {
                    ttl,
                    kind: if ttl == n {
                        ReplyKind::Echo
                    } else {
                        ReplyKind::TimeExceeded
                    },
                    addr: Some(addr.parse().unwrap()),
                    rtt_us: Some(((ms + extra_ms) * 1000.0).round() as u32),
                }
            })
            .collect();
        RoundRecord {
            ts_ms,
            probe: ProbeKind::Icmp,
            dst: "5.0.40.5".parse().unwrap(),
            path_len: n,
            reached: true,
            hops,
        }
    }

    /// A core with the paused target 5.0.40.5 and five minutes of rounds along ROUTE. Hop
    /// names come from nowhere: no lookup of these addresses leaves the machine.
    fn route_core(dir: &TempDir) -> Arc<Core> {
        let db_path = dir.0.join("history.db");
        let now = now_ms();
        {
            let mut s = Store::open(&db_path).unwrap();
            let id = s.add_target("5.0.40.5").unwrap();
            s.set_paused(id, true).unwrap();
            for k in 0..60 {
                // The minimum over the window is the round trip of ROUTE.
                let extra = (k % 3) as f64 * 0.5;
                s.insert_round(id, &round_via(now - 300_000 + k * 5000, extra))
                    .unwrap();
            }
        }
        let probes = Arc::new(AtomicUsize::new(0));
        let net = Net {
            prober: Some(fake_backend(&probes)),
            resolve: Arc::new(resolve_v4),
            dns: DnsCache::with_lookup(|_| None),
            simulated: false,
        };
        let core = Core::open_net(db_path, Arc::new(|_| {}), net).unwrap();
        core.start_saved().unwrap();
        let data = lock(&core.targets).values().next().unwrap().data.clone();
        wait_for(20, "history did not load", || lock(&data).hist.len() >= 60);
        assert_eq!(probes.load(Ordering::SeqCst), 0, "a paused target");
        core
    }

    fn trace_of(core: &Core) -> (Trace, contract::GeoStatus) {
        let mut r = req("10m", None);
        r.trace = Some("t1".into());
        let snap = core.snapshot(&r).unwrap();
        (snap.trace.unwrap(), snap.geo)
    }

    fn patch(json: &str) -> SettingsPatch {
        serde_json::from_str(json).unwrap()
    }

    /// The trace gets places from the bundled databases: home, distances and the
    /// speed-of-light check from each hop's minimum round trip over the window.
    #[test]
    fn a_trace_gets_places_from_the_databases() {
        let dir = temp_dir("geo-places");
        let core = route_core(&dir);
        let bundled = dir.0.join("bundled");
        bundle(&bundled, Some("2026-10"));
        core.geo.wire(Some(bundled), None, quiet());

        // The main screen: found, not opened before a trace needs it.
        let main = core.snapshot(&req("10m", None)).unwrap();
        assert!(main.trace.is_none());
        let found = contract::GeoStatus {
            state: "ok".into(),
            month: Some("2026-10".into()),
            source: Some("bundled".into()),
            download: None,
        };
        assert_eq!(main.geo, found);
        assert_eq!(
            serde_json::to_value(&main).unwrap()["geo"],
            serde_json::json!({"state": "ok", "month": "2026-10", "source": "bundled", "download": null})
        );

        let (t, status) = trace_of(&core);
        assert_eq!(status, found);
        assert_eq!(
            t.home,
            Some(contract::TraceHome {
                lat: 40.41,
                lon: 49.87,
                city: Some("Baku".into()),
                cc: Some("AZ".into()),
                country: Some("Азербайджан".into()),
                source: "auto".into(),
                ttl: Some(2),
            })
        );
        let geo = |ttl: u8| t.hops[ttl as usize - 1].geo.clone();
        assert_eq!(
            geo(1),
            Some(contract::HopGeo {
                level: "own".into(),
                special: Some("private".into()),
                ..Default::default()
            })
        );
        let baku = geo(2).unwrap();
        assert_eq!(
            (
                baku.level.as_str(),
                baku.city.as_deref(),
                baku.region.as_deref()
            ),
            ("city", Some("Baku"), Some("Baku"))
        );
        assert_eq!(
            (baku.asn, baku.as_org.as_deref()),
            (Some(64500), Some("Demo provider"))
        );
        assert_eq!(
            (
                baku.dist_km,
                baku.rtt_ms,
                baku.extra_ms,
                baku.verdict.as_deref()
            ),
            (Some(0.0), Some(3.0), Some(3.0), Some("ok"))
        );
        // Frankfurt: 40 ms is more than light in fibre needs for about 3350 km and back.
        let fra = geo(3).unwrap();
        assert_eq!(fra.country.as_deref(), Some("Германия"));
        let km = fra.dist_km.unwrap();
        assert!((3300.0..3400.0).contains(&km), "{km}");
        let fiber = fra.fiber_ms.unwrap();
        assert!((fiber - km / 99.93).abs() < 0.02, "{fiber}");
        assert!(fra.vacuum_ms.unwrap() < fiber);
        assert_eq!(fra.rtt_ms, Some(40.0), "the minimum over the window");
        assert!((fra.extra_ms.unwrap() - (40.0 - fiber)).abs() < 0.02);
        assert_eq!(fra.verdict.as_deref(), Some("ok"));
        // A hop that never answered has no place.
        assert_eq!(t.hops[3].addr, None);
        assert_eq!(geo(4), None);
        // Only the country: no check.
        let bg = geo(5).unwrap();
        assert_eq!(
            (
                bg.level.as_str(),
                bg.cc.as_deref(),
                bg.country.as_deref(),
                bg.city
            ),
            ("country", Some("BG"), Some("Болгария"), None)
        );
        assert_eq!((bg.dist_km, bg.verdict), (None, None));
        // A public address the database does not know.
        assert_eq!(
            geo(6),
            Some(contract::HopGeo {
                level: "none".into(),
                ..Default::default()
            })
        );
        // The destination: Mountain View is farther than light in vacuum gets in 50 ms.
        let dst = geo(7).unwrap();
        assert_eq!(dst.city.as_deref(), Some("Mountain View"));
        assert_eq!(
            (dst.asn, dst.as_org.as_deref()),
            (Some(15169), Some("Google LLC"))
        );
        assert!(dst.vacuum_ms.unwrap() > 51.0);
        assert_eq!(
            (dst.verdict.as_deref(), dst.extra_ms),
            (Some("impossible"), None)
        );

        // The JSON the interface reads.
        let json = serde_json::to_value(&t).unwrap();
        assert_eq!(json["home"]["source"], "auto");
        assert_eq!(json["hops"][3].get("geo"), Some(&serde_json::Value::Null));
        let fra = &json["hops"][2]["geo"];
        for key in ["distKm", "fiberMs", "vacuumMs", "rttMs", "extraMs"] {
            assert!(fra[key].is_number(), "{key}");
        }
        assert_eq!(fra["asOrg"], "Transit DE");
        assert_eq!(json["hops"][4]["geo"]["verdict"], serde_json::Value::Null);

        // Country names follow the interface language.
        core.change_settings(&patch(r#"{"lang":"en"}"#)).unwrap();
        let (t, _) = trace_of(&core);
        assert_eq!(
            t.home.as_ref().unwrap().country.as_deref(),
            Some("Azerbaijan")
        );
        assert_eq!(
            t.hops[2].geo.as_ref().unwrap().country.as_deref(),
            Some("Germany")
        );

        // A home put by hand: Frankfurt. Baku is then 3350 km away, too far for 3 ms.
        core.change_settings(&patch(r#"{"home":{"lat":50.1109,"lon":8.6821}}"#))
            .unwrap();
        let (t, _) = trace_of(&core);
        assert_eq!(
            t.home,
            Some(contract::TraceHome {
                lat: 50.1,
                lon: 8.7,
                city: None,
                cc: None,
                country: None,
                source: "manual".into(),
                ttl: None,
            })
        );
        let baku = t.hops[1].geo.clone().unwrap();
        assert_eq!(baku.verdict.as_deref(), Some("impossible"));
        let fra = t.hops[2].geo.clone().unwrap();
        assert!(fra.dist_km.unwrap() < 5.0, "{fra:?}");
        assert_eq!(fra.verdict.as_deref(), Some("ok"));
        core.change_settings(&patch(r#"{"home":null}"#)).unwrap();
        assert_eq!(trace_of(&core).0.home.unwrap().source, "auto");
        shut_down(core);
    }

    /// Without databases, or with ones that do not open, the trace has no places; the home
    /// network is still drawn at home.
    #[test]
    fn missing_and_unreadable_databases_leave_the_map_without_places() {
        let dir = temp_dir("geo-none");
        let core = route_core(&dir);
        core.geo.wire(Some(dir.0.join("nowhere")), None, quiet());
        let (t, status) = trace_of(&core);
        assert_eq!(status, contract::GeoStatus::default());
        assert_eq!(status.state, "missing");
        assert_eq!(t.home, None);
        let level = |t: &Trace, i: usize| t.hops[i].geo.as_ref().map(|g| g.level.clone());
        assert_eq!(level(&t, 0).as_deref(), Some("own"));
        for i in [1, 2, 4, 5, 6] {
            assert_eq!(level(&t, i).as_deref(), Some("none"), "hop {}", i + 1);
        }
        assert_eq!(level(&t, 3), None);

        // A City file that is not a database.
        let broken = dir.0.join("broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("dbip-city-lite.mmdb"), b"not a database").unwrap();
        std::fs::write(broken.join("manifest.json"), br#"{"month":"2026-10"}"#).unwrap();
        core.geo.wire(Some(broken), None, quiet());
        assert_eq!(core.snapshot(&req("10m", None)).unwrap().geo.state, "ok");
        let (t, status) = trace_of(&core);
        assert_eq!(
            (
                status.state.as_str(),
                status.source.as_deref(),
                status.month.as_deref()
            ),
            ("unreadable", Some("bundled"), Some("2026-10"))
        );
        assert_eq!(t.home, None);
        assert_eq!(level(&t, 2).as_deref(), Some("none"));
        // It stays unreadable: no new attempt on every snapshot.
        assert_eq!(trace_of(&core).1.state, "unreadable");
        shut_down(core);
    }

    #[test]
    fn map_settings_are_kept_in_the_database() {
        let dir = temp_dir("geo-settings");
        let db_path = dir.0.join("history.db");
        let probes = Arc::new(AtomicUsize::new(0));
        let core = Core::open_with(
            db_path.clone(),
            Arc::new(|_| {}),
            Some(fake_backend(&probes)),
        )
        .unwrap();
        let s = lock(&core.settings).clone();
        assert!(s.geo_check.is_none() && s.home.is_none());
        let json = serde_json::to_value(&s).unwrap();
        assert!(json.get("geoCheck").is_some_and(|v| v.is_null()));
        assert!(json.get("home").is_some_and(|h| h.is_null()));

        let s = core
            .change_settings(&patch(
                r#"{"geoCheck":false,"home":{"lat":40.4093,"lon":49.8671}}"#,
            ))
            .unwrap();
        let rounded = Some(HomeSetting {
            lat: 40.4,
            lon: 49.9,
        });
        assert_eq!((s.geo_check, s.home), (Some(false), rounded));
        let saved = || load_settings(&Store::open(&db_path).unwrap().settings().unwrap());
        assert_eq!((saved().geo_check, saved().home), (Some(false), rounded));
        // A patch without the key leaves the home as it is; null clears it, on disk too.
        core.change_settings(&patch(r#"{"lang":"en"}"#)).unwrap();
        assert_eq!(saved().home, rounded);
        core.change_settings(&patch(r#"{"home":null}"#)).unwrap();
        assert_eq!(saved().home, None);
        assert_eq!(saved().geo_check, Some(false));
        let back: Vec<(String, String)> = Store::open(&db_path).unwrap().settings().unwrap();
        assert!(back.contains(&("home".into(), "null".into())), "{back:?}");
        // Saved values that do not fit are left at their defaults.
        let s = load_settings(&[
            ("geoCheck".into(), "\"no\"".into()),
            ("home".into(), r#"{"lat":"x"}"#.into()),
        ]);
        assert!(s.geo_check.is_none() && s.home.is_none());
        let s = load_settings(&[("home".into(), r#"{"lat":95,"lon":0}"#.into())]);
        assert!(s.home.is_none());
        // The check of the places database waits for an answer: nothing saved means not asked
        // yet. A saved value stays: up to 0.4.0 the check was on by default and only a change of
        // it was saved, so a saved true or false is the user's own choice.
        assert_eq!(load_settings(&[]).geo_check, None);
        let answer = |v: &str| load_settings(&[("geoCheck".into(), v.into())]).geo_check;
        assert_eq!((answer("true"), answer("false")), (Some(true), Some(false)));
        drop(core);
    }

    /// The report for the provider shows the route map inline, credits DB-IP for its places
    /// and keeps the picture as map.png.
    #[test]
    fn a_report_with_the_route_map() {
        let dir = temp_dir("geo-report");
        let core = route_core(&dir);
        // The interface may leave the map out.
        let req = |map: &str| {
            let json = format!(
                r#"{{"rows":["t1"],"fromMs":0,"toMs":1,"formats":["html"],"tzOffsetMin":0,"pngBase64":null,"dir":null{map}}}"#
            );
            serde_json::from_str::<ReportReq>(&json).unwrap()
        };
        assert_eq!(req("").map_png_base64, None);
        assert_eq!(
            req(r#","mapPngBase64":"data:image/png;base64,iVBO""#).map_png_base64,
            Some("data:image/png;base64,iVBO".to_string())
        );
        // A picture of 1 x 1 pixels.
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";
        let export = |map: Option<String>, formats: &[&str]| {
            core.export(
                ReportReq {
                    rows: vec!["t1".into()],
                    from_ms: now_ms() - 600_000,
                    to_ms: now_ms(),
                    formats: formats.iter().map(|f| f.to_string()).collect(),
                    tz_offset_min: 240,
                    findings: Vec::new(),
                    png_base64: None,
                    dir: Some(dir.0.display().to_string()),
                    map_png_base64: map,
                },
                None,
            )
            .unwrap()
        };
        let res = export(
            Some(format!("data:image/png;base64,{png}")),
            &["html", "csv"],
        );
        assert_eq!(
            res.files,
            ["report.html", "hops.csv", "samples.csv", "map.png"]
        );
        let out = PathBuf::from(&res.dir);
        let bytes = decode_base64(png).unwrap();
        assert_eq!(std::fs::read(out.join("map.png")).unwrap(), bytes);
        let html = std::fs::read_to_string(out.join("report.html")).unwrap();
        assert!(html.contains("<h3>Карта маршрута</h3><figure class=\"map\">"));
        let inline = html.split("data:image/png;base64,").nth(1).unwrap();
        let inline = &inline[..inline.find('"').unwrap()];
        assert_eq!(decode_base64(inline).unwrap(), bytes, "the same picture");
        assert!(html.contains("IP Geolocation by DB-IP (https://db-ip.com), CC BY 4.0."));
        // No map, or something that is not a PNG picture: no figure and no credit.
        for map in [None, Some("data:image/png;base64,aGk=".to_string())] {
            let res = export(map, &["html"]);
            assert_eq!(res.files, ["report.html"]);
            let html =
                std::fs::read_to_string(PathBuf::from(&res.dir).join("report.html")).unwrap();
            assert!(!html.contains("<figure") && !html.contains("DB-IP"));
        }
        shut_down(core);
    }
}
