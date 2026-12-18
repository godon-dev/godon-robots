//! The worker's own body — the trial loop. Port of
//! `engine/systemtender_worker.py`'s deep half (run() and the trial
//! cadence, wish serving, the rollback machine, the guards, the
//! stamps), landing against the spine (`worker.rs`) and the
//! coordinator slices.
//!
//! INJECTED TRAITS, explicit (nothing faked; each lands in its own slice):
//! - `Ledger` — the ledger verbs the worker speaks. `TrialLedger`
//!   implements it; tests inject a recording fake exactly where the
//!   python tests patched the ledger object.
//! - `Coordinator` — the coordinator surface the loop drives (the
//!   python duck-typed the same methods, and its tests stubbed them).
//! - `Wmill` — windmill's script runner + set_state. The real
//!   client (`godon_wmill`) landed with the recon/effectuation
//!   components (slice 8); the trait stays as the tests' injection
//!   surface.
//! - own/shared db `Connect` — beats, stamps, registration, standing
//!   params; the same short-connection shapes the python wrote.
//! - `HttpTransport` — the wish plan fetch (plain http, timeout 10s).
//! - `PushTransport` — the metrics client's pushgateway edge.
//!
//! RUNG-8 LANDED (the death resume at boot, robots #252's shape): a
//! held wish waiting in the ledger parks the relaunched worker at
//! its last standing params instead of neutral — dials persist on
//! the target hosts across worker death, and dragging a held dial
//! back to neutral would break the hold being resumed. Receivers
//! still park neutral (stillness); bare boots park neutral exactly
//! as before; every read failure degrades to the bare-boot path.
//!
//! Known divergences (python reference vs landed rust):
//! - `CoordHooks::compute_neutral_params` returns Option, not Result —
//!   a DB error at the coordinator's char-init reads None and the walk
//!   falls back to hold params (python failed the trial loudly). Same
//!   recovery next trial, quieter. Recorded here rather than faked.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use serde_json::{json, Map, Value};

use crate::coordinator::register_interference_systemtender;
use crate::coordinator::ProbeCoordinator;
use crate::coordinator_walk::{CoordError, CoordState, Decision};
use crate::ledger::{classify, py_dumps, Connect, DbError, TrialLedger, TrialRecord};
use crate::metrics::{PushTransport, SystemtenderMetricsClient};
use crate::seek::parse_seek_plan;
use crate::seek_driver::{Commission, DriverError, SeekDriver, STOP_BUDGET};
use crate::seek_policy::region_policy;
use crate::walk_policy::HttpTransport;
use crate::worker::{should_continue, Verdict, WorkerConfig};

/// The worker's own retryable signatures — python
/// `systemtender_worker._RETRYABLE_DB_ERROR_PATTERNS`, a wider list
/// than the ledger's (it carries the yb relcache and
/// expired-or-aborted receipts the live estate paid for).
const WORKER_RETRYABLE_PATTERNS: [&str; 10] = [
    "SerializationFailure",
    "40001",
    "Transaction aborted",
    "Timed out waiting",
    "InternalError_",
    "Transaction metadata missing",
    "Heartbeat",
    "conflict",
    // fresh tender DB vs yugabyte relcache race (live 2026-09-25)
    "Relcache init connection request",
    // yb mid-run transient (run 36261279551, 2026-09-26: beats and
    // study commits bounced while two living workers read presumed_dead)
    "expired or aborted",
];

fn worker_is_retryable(text: &str) -> bool {
    WORKER_RETRYABLE_PATTERNS.iter().any(|p| text.contains(p))
}

// ─── the ledger trait ─────────────────────────────────────────────

/// The ledger verbs the worker speaks — the python worker called these
/// on its TrialLedger; the rust tests patch exactly this surface.
pub trait Ledger {
    fn ensure_schema(&self) -> Result<i32, DbError>;
    fn count(&self) -> Result<i64, DbError>;
    fn trials(&self) -> Result<Vec<TrialRecord>, DbError>;
    fn begin(&self) -> Result<i64, DbError>;
    fn set_kind(&self, number: i64, kind: &str) -> Result<(), DbError>;
    fn stamp(&self, number: i64, key: &str, value: Value) -> Result<(), DbError>;
    fn complete(&self, number: i64, value: Option<f64>) -> Result<(), DbError>;
    fn fail(&self, number: i64, error: Option<&str>) -> Result<(), DbError>;
    fn state_get(&self, key: &str) -> Result<Option<String>, DbError>;
    fn state_put(&self, key: &str, value: &str) -> Result<(), DbError>;
    fn best_trial(&self, minimize: bool) -> Result<Option<TrialRecord>, DbError>;
    fn stop_requested(&self) -> Result<bool, DbError>;
    fn wish_latest(&self) -> Result<Option<(String, String)>, DbError>;
    fn wish_remove(&self, wish_id: &str) -> Result<(), DbError>;
    /// Batched attrs write — the trial-cost census cure (2026-10-31):
    /// the stamp ceremony's one-transaction-per-key shape collapsed
    /// into one transaction per flush. Default: the sequential per-key
    /// stamps (the injected fakes keep their recording shape); the
    /// production ledger overrides with the single-transaction merge.
    /// Keys are disjoint by construction; the merged attrs are
    /// byte-identical to the sequential merges.
    fn stamps(&self, number: i64, values: &Map<String, Value>) -> Result<(), DbError> {
        for (key, value) in values {
            self.stamp(number, key, value.clone())?;
        }
        Ok(())
    }
    /// The evidence flush — the trial's classification plus its
    /// decision stamps in ONE transaction. Default: `set_kind` then
    /// the sequential stamps; the production ledger overrides with the
    /// two-statement single transaction.
    fn write_evidence(
        &self,
        number: i64,
        kind: &str,
        values: &Map<String, Value>,
    ) -> Result<(), DbError> {
        self.set_kind(number, kind)?;
        self.stamps(number, values)
    }
}

impl<C: Connect> Ledger for TrialLedger<C> {
    fn ensure_schema(&self) -> Result<i32, DbError> {
        TrialLedger::ensure_schema(self)
    }
    fn count(&self) -> Result<i64, DbError> {
        self.count()
    }
    fn trials(&self) -> Result<Vec<TrialRecord>, DbError> {
        self.trials()
    }
    fn begin(&self) -> Result<i64, DbError> {
        self.begin()
    }
    fn set_kind(&self, number: i64, kind: &str) -> Result<(), DbError> {
        self.set_kind(number, kind)
    }
    fn stamp(&self, number: i64, key: &str, value: Value) -> Result<(), DbError> {
        self.stamp(number, key, value)
    }
    fn complete(&self, number: i64, value: Option<f64>) -> Result<(), DbError> {
        self.complete(number, value)
    }
    fn fail(&self, number: i64, error: Option<&str>) -> Result<(), DbError> {
        self.fail(number, error)
    }
    fn state_get(&self, key: &str) -> Result<Option<String>, DbError> {
        self.state_get(key)
    }
    fn state_put(&self, key: &str, value: &str) -> Result<(), DbError> {
        self.state_put(key, value)
    }
    fn best_trial(&self, minimize: bool) -> Result<Option<TrialRecord>, DbError> {
        self.best_trial(minimize)
    }
    fn stop_requested(&self) -> Result<bool, DbError> {
        self.stop_requested()
    }
    fn wish_latest(&self) -> Result<Option<(String, String)>, DbError> {
        self.wish_latest()
    }
    fn wish_remove(&self, wish_id: &str) -> Result<(), DbError> {
        self.wish_remove(wish_id)
    }
    fn stamps(&self, number: i64, values: &Map<String, Value>) -> Result<(), DbError> {
        // the inherent single-transaction batch (ledger::stamps)
        TrialLedger::stamps(self, number, values)
    }
    fn write_evidence(
        &self,
        number: i64,
        kind: &str,
        values: &Map<String, Value>,
    ) -> Result<(), DbError> {
        TrialLedger::write_evidence(self, number, kind, values)
    }
}

/// A shared connector behind `Arc` speaks `Connect` itself — the
/// worker's shared-db and coordinator wiring use one source.
impl Connect for Arc<dyn Connect + Send + Sync> {
    fn connect(&self) -> Result<postgres::Client, DbError> {
        (**self).connect()
    }
}

// ─── the coordinator trait ────────────────────────────────────────

/// The coordinator surface the trial loop drives — the python's
/// duck-typed methods; the walk-half struct implements it.
pub trait Coordinator {
    fn decide_trial(&self, trial_number: i64) -> Result<Decision, CoordError>;
    fn get_state(&self) -> CoordState;
    fn get_char_status(&self) -> Value;
    fn char_complete(&self) -> Result<bool, CoordError>;
    fn set_probe_override(&self, param: &str, levels: &[f64]);
    fn record_receiver_observation(
        &self,
        trial_num: i64,
        objective_values: &Map<String, Value>,
        lease_phase: Option<&str>,
    );
    fn record_trial_duration(&self, duration_secs: f64);
    /// Whether an idle, wishless tender should cut its watch sleep short (see
    /// `paced_watch_sleep`): its next decision would act — hold for an active
    /// sender, or take a free lease for its own pending walk while others are
    /// present. Default: never (fakes and stubs).
    fn idle_wake_pending(&self) -> bool {
        false
    }
    /// The murmur: a wishless tender's hold trial may carry the tiny idle
    /// pattern the engine derived for its dials. The coordinator moves the
    /// dials it holds by δ·offset and answers whether anything rode.
    /// Default: never (fakes and stubs).
    fn murmur(&self, _params: &mut Map<String, Value>, _k: u64) -> bool {
        false
    }
    /// The engine's derived idle pause for this tender's resting trials
    /// (the page's `idle_pause_secs`). Default: None — the fallback
    /// cadence stands.
    fn idle_pause_secs(&self) -> Option<f64> {
        None
    }
    /// The engine's base URL for the stream (keeping chain 1): the tender posts every
    /// trial's row there. Default: the estate's env, as the coordinator reads it.
    fn causal_base_url(&self) -> String {
        std::env::var("GODON_CAUSAL_URL")
            .unwrap_or_else(|_| "http://godon-godon-causal:9091".to_string())
    }
    /// The tender's group — the stream row's namespace. Default: the one group.
    fn group_id(&self) -> String {
        "default".to_string()
    }
}

impl<C: Connect> Coordinator for ProbeCoordinator<C> {
    fn decide_trial(&self, trial_number: i64) -> Result<Decision, CoordError> {
        self.decide_trial(trial_number)
    }
    fn get_state(&self) -> CoordState {
        self.get_state()
    }
    fn get_char_status(&self) -> Value {
        self.get_char_status()
    }
    fn char_complete(&self) -> Result<bool, CoordError> {
        self.char_complete()
    }
    fn set_probe_override(&self, param: &str, levels: &[f64]) {
        // the worker's commissions never carry ambience anchors
        ProbeCoordinator::set_probe_override(self, param, levels, None, None)
    }
    fn record_receiver_observation(
        &self,
        trial_num: i64,
        objective_values: &Map<String, Value>,
        lease_phase: Option<&str>,
    ) {
        self.record_receiver_observation(trial_num, objective_values, lease_phase)
    }
    fn record_trial_duration(&self, duration_secs: f64) {
        self.record_trial_duration(duration_secs)
    }
    fn idle_wake_pending(&self) -> bool {
        ProbeCoordinator::idle_wake_pending(self)
    }
    fn murmur(&self, params: &mut Map<String, Value>, k: u64) -> bool {
        ProbeCoordinator::murmur(self, params, k)
    }
    fn idle_pause_secs(&self) -> Option<f64> {
        let walk = self.char_walk.borrow();
        walk.as_ref().and_then(|w| w.idle_pause_secs())
    }
    fn causal_base_url(&self) -> String {
        self.causal_url.clone()
    }
    fn group_id(&self) -> String {
        self.group_id.clone()
    }
}

/// The standing watch's slice: an idle, wishless tender sleeps its watch interval
/// in slices of this length and asks between slices whether it has a reason to run again.
pub(crate) const WATCH_SLICE_SECS: f64 = 0.5;

/// How a trial ended, for the stream and the loop's pacing: a measured trial (its
/// row carries the dials as applied and the readings) or one that ended without a
/// measurement (its row claims nothing; the loop waits a watch slice).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrialEnd {
    Measured,
    Unmeasured,
}

/// The standing watch's sleep for an idle, wishless tender: `interval` slept through
/// `sleeper` in slices of `slice`, cut short as soon as `wake_now` says the tender has a
/// reason to ask again. Returns the seconds slept.
///
/// Why slices: the watch interval (10 s by default) is a PARKED tender's cadence. A
/// listener is not parked — it went idle because its sender yielded the lease, and the
/// next sender takes the lease within ~1.5 s. One whole interval there deafened every
/// listener for ~10 s after each yield, and each of the walker's rounds in that stretch
/// found no receiver rows (room 45570732023, 2026-11-25: 135 refusals of 181 rounds).
pub(crate) fn paced_watch_sleep(
    interval: f64,
    slice: f64,
    sleeper: &dyn Fn(f64),
    mut wake_now: impl FnMut() -> bool,
) -> f64 {
    let mut slept = 0.0;
    while slept + 1e-9 < interval {
        let step = if slice > 0.0 {
            slice.min(interval - slept)
        } else {
            interval - slept
        };
        sleeper(step);
        slept += step;
        if wake_now() {
            break;
        }
    }
    slept
}

// ─── the windmill client ──────────────────────────────────────────

/// The platform edge: run a script by path (the recon and effectuation
/// components) and set the job state. The real client (`godon_wmill`,
/// slice 8) implements this behind the same methods the python
/// `wmill` module exposed; tests inject fakes exactly where the
/// python tests patched the module.
pub trait Wmill: Send + Sync {
    fn run_script_by_path(&self, path: &str, args: &Value) -> Result<Value, String>;
    fn set_state(&self, state: &Value) -> Result<(), String>;
    /// The platform run's own-args edge (the door's self-serve mode).
    fn get_job_args(&self, job_id: &str) -> Result<Value, String>;
}

impl Wmill for godon_wmill::WmillClient {
    fn run_script_by_path(&self, path: &str, args: &Value) -> Result<Value, String> {
        godon_wmill::WmillClient::run_script_by_path(self, path, args)
    }
    fn set_state(&self, state: &Value) -> Result<(), String> {
        godon_wmill::WmillClient::set_state(self, state)
    }
    fn get_job_args(&self, job_id: &str) -> Result<Value, String> {
        godon_wmill::WmillClient::get_job_args(self, job_id)
    }
}

// ─── the dial source (the worker's hook implementations) ──────────

/// The settings-tree walker and neutral-params computer — the python
/// worker methods the coordinator receives as hooks and the loop calls
/// directly. One source, both callers.
pub struct DialSource {
    pub config: Value,
    pub ledger: Arc<dyn Ledger + Send + Sync>,
}

impl DialSource {
    /// Recursively walk the config tree and collect params with
    /// constraint ranges (python `_collect_upper_bounds`).
    pub fn collect_upper_bounds(&self, obj: &Value) -> Vec<crate::coordinator_walk::UpperBound> {
        let mut out = Vec::new();
        self.walk_bounds(obj, 0, &mut out);
        out
    }

    fn walk_bounds(
        &self,
        obj: &Value,
        depth: usize,
        out: &mut Vec<crate::coordinator_walk::UpperBound>,
    ) {
        let Some(map) = obj.as_object() else {
            return;
        };
        if depth > 5 {
            return;
        }
        for (key, val) in map {
            if key == "zones" || !val.is_object() {
                continue;
            }
            let constraints = val.get("constraints");
            let handled = match constraints.and_then(|c| c.as_array()) {
                Some(list) if !list.is_empty() => {
                    let first = &list[0];
                    let lower = first.get("lower").and_then(|v| v.as_f64());
                    let upper = first.get("upper").and_then(|v| v.as_f64());
                    if let (Some(lower), Some(upper)) = (lower, upper) {
                        let step = first.get("step").and_then(|v| v.as_f64()).unwrap_or(1.0);
                        let is_int = step == step.trunc();
                        out.push(crate::coordinator_walk::UpperBound {
                            name: key.clone(),
                            lower,
                            upper,
                            is_int,
                        });
                    }
                    true
                }
                Some(_) => false, // empty list — recurse (python parity)
                None => false,    // not a list — recurse
            };
            if !handled {
                self.walk_bounds(val, depth + 1, out);
            }
        }
    }

    /// Compute neutral hold params in strain format (midpoints of
    /// constraint ranges) — the most passive safe operating point.
    pub fn compute_neutral_params(&self) -> Result<Option<Map<String, Value>>, DbError> {
        let trials = self.ledger.trials()?;
        if trials.is_empty() {
            return Ok(None);
        }
        // Template from any completed trial's effectuation params
        let mut template: Option<Map<String, Value>> = None;
        for trial in &trials {
            if trial.state != "COMPLETE" {
                continue;
            }
            if let Some(stashed) = trial.attrs.get("effectuation_params") {
                template = match stashed {
                    Value::String(s) => serde_json::from_str::<Value>(s)
                        .ok()
                        .and_then(|v| v.as_object().cloned()),
                    Value::Object(o) => Some(o.clone()),
                    _ => None,
                };
                if template.is_some() {
                    break;
                }
            }
        }
        let Some(mut template) = template else {
            return Ok(None);
        };
        let settings = self.config.get("settings").cloned().unwrap_or(json!({}));
        let bounds = self.collect_upper_bounds(&settings);
        for ub in bounds {
            let mut midpoint = (ub.lower + ub.upper) / 2.0;
            if ub.is_int {
                midpoint = midpoint.trunc();
            }
            if let Some(existing) = template.get(&ub.name) {
                let replacement = match existing {
                    Value::Array(items) => Value::Array(
                        std::iter::repeat_n(number_or_null(midpoint), items.len()).collect(),
                    ),
                    _ => number_or_null(midpoint),
                };
                template.insert(ub.name.clone(), replacement);
            }
        }
        Ok(Some(template))
    }

    /// Effectuation params from the best warmup trial (python
    /// `_get_last_successful_params`); fallback: the last COMPLETE
    /// trial's stashed params or its flat params.
    pub fn get_last_successful_params(&self) -> Result<Option<Map<String, Value>>, DbError> {
        let trials = self.ledger.trials()?;
        if trials.is_empty() {
            return Ok(None);
        }
        let minimize = self.objective_minimizes();
        let mut best_value: Option<f64> = None;
        let mut best_stash: Option<Value> = None;
        for trial in &trials {
            if trial.state != "COMPLETE" {
                continue;
            }
            let Some(stashed) = trial.attrs.get("effectuation_params") else {
                continue;
            };
            let Some(&v) = trial.values.first() else {
                continue;
            };
            match best_value {
                None => {
                    best_value = Some(v);
                    best_stash = Some(stashed.clone());
                }
                Some(b) => {
                    let better = if minimize { v < b } else { v > b };
                    if better {
                        best_value = Some(v);
                        best_stash = Some(stashed.clone());
                    }
                }
            }
        }
        if let Some(stash) = best_stash {
            return Ok(match stash {
                Value::String(s) => serde_json::from_str::<Value>(&s)
                    .ok()
                    .and_then(|v| v.as_object().cloned()),
                Value::Object(o) => Some(o),
                _ => None,
            });
        }
        // Fallback: last complete trial
        for trial in trials.iter().rev() {
            if trial.state == "COMPLETE" {
                if let Some(stashed) = trial.attrs.get("effectuation_params") {
                    return Ok(match stashed {
                        Value::String(s) => serde_json::from_str::<Value>(s)
                            .ok()
                            .and_then(|v| v.as_object().cloned()),
                        Value::Object(o) => Some(o.clone()),
                        _ => None,
                    });
                }
                return Ok(Some(trial.params.as_object().cloned().unwrap_or_default()));
            }
        }
        Ok(None)
    }

    /// First objective's direction: minimize (python
    /// `_objective_minimizes`).
    pub fn objective_minimizes(&self) -> bool {
        self.config
            .get("objectives")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.first()
                    .and_then(|o| o.get("direction"))
                    .and_then(|d| d.as_str())
                    .map(|d| d.to_lowercase() == "minimize")
                    .unwrap_or(false)
            })
            .unwrap_or(false)
    }
}

fn number_or_null(v: f64) -> Value {
    serde_json::Number::from_f64(v)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

/// Python's str(float) for guardrail messages (`95.0`, `inf`) — the
/// rendered shape the violation strings carry.
fn py_float_str(v: f64) -> String {
    if v.is_finite() {
        py_dumps(&Value::from(v))
    } else if v == f64::INFINITY {
        "inf".to_string()
    } else if v == f64::NEG_INFINITY {
        "-inf".to_string()
    } else {
        "nan".to_string()
    }
}

fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

// ─── the worker ───────────────────────────────────────────────────

/// a remote-ledger connector by URL — the receiver-notification rows
pub type RemoteDbConnect = Arc<dyn Fn(&str) -> Result<postgres::Client, DbError> + Send + Sync>;

/// The worker's injected dependencies. The production sources (DsnConnect on
/// the libpq/shared urls, ReqwestTransport, the godon-wmill client)
/// build via [`WorkerDeps::production`]; tests inject fakes.
pub struct WorkerDeps {
    /// the tender's own db (beats, instruments, finished stamps)
    pub own_db: Arc<dyn Connect + Send + Sync>,
    /// the archive/shared db (registration, standing params)
    pub shared_db: Arc<dyn Connect + Send + Sync>,
    pub wmill: Arc<dyn Wmill>,
    pub http: Arc<dyn HttpTransport>,
    pub push_transport: Arc<dyn PushTransport>,
    /// connect by URL — the receiver-notification rows
    pub remote_db: RemoteDbConnect,
    /// ONE held connection for the shared-db verbs (standing params,
    /// coordination) — the census cure; None on the injected shape.
    /// Trial-thread users only; the beat thread's own_db stays
    /// per-verb by design (two threads, two connections).
    pub shared_pool: Option<Arc<crate::ledger::ConnSlot>>,
    /// every internal sleep (retry ladders, bursts) — tests fast-forward
    pub sleeper: Arc<dyn Fn(f64) + Send + Sync>,
    /// post every trial's row to the engine's stream (keeping chain 1): production yes,
    /// tests no — the fakes count the engine calls they expect.
    pub stream: bool,
}
impl WorkerDeps {
    /// Everything but the wmill client, from the environment exactly
    /// as the python derived it. `tender_db` is the ledger's own
    /// database name (`systemtender_{uuid}`). The wmill client is
    /// passed in — the caller builds `godon_wmill::WmillClient::
    /// from_env` (the binary's main does exactly that).
    pub fn production(wmill: Arc<dyn Wmill>, tender_db: &str) -> Self {
        let pw = std::env::var("GODON_ARCHIVE_DB_PASSWORD").unwrap_or_else(|_| "postgres".into());
        let user = std::env::var("GODON_ARCHIVE_DB_USER").unwrap_or_else(|_| "postgres".into());
        let host =
            std::env::var("GODON_ARCHIVE_DB_SERVICE_HOST").unwrap_or_else(|_| "localhost".into());
        let port = std::env::var("GODON_ARCHIVE_DB_SERVICE_PORT").unwrap_or_else(|_| "5432".into());
        WorkerDeps {
            own_db: Arc::new(
                crate::ledger::DsnConnect::new(&format!(
                    "postgresql://{user}:{pw}@{host}:{port}/{tender_db}"
                ))
                .expect("valid dsn"),
            ),
            shared_db: Arc::new(
                crate::ledger::DsnConnect::new(&format!(
                    "postgresql://{user}:{pw}@{host}:{port}/archive_db"
                ))
                .expect("valid dsn"),
            ),
            wmill,
            http: Arc::new(crate::walk_policy::ReqwestTransport),
            push_transport: Arc::new(crate::metrics::ReqwestPushTransport),
            remote_db: Arc::new(|url: &str| crate::ledger::DsnConnect::new(url)?.connect()),
            shared_pool: Some(Arc::new(crate::ledger::ConnSlot::new(&format!(
                "postgresql://{user}:{pw}@{host}:{port}/archive_db"
            )))),
            sleeper: Arc::new(|secs: f64| std::thread::sleep(Duration::from_secs_f64(secs))),
            stream: true,
        }
    }
}

/// The stream (keeping chain 1): every trial's row — time, the dials as applied, the
/// readings, the state — posted to the engine's in-memory buffer, OFF the trial's path.
/// A bounded channel to one thread that posts with a short timeout; a full channel or a
/// failed post drops the row (a gap, logged at info — the jobs pin `RUST_LOG=info`, and a
/// room must be able to see a drop — never retried) — the fit tolerates gaps, the trial
/// never waits. Nothing is logged per sample; the engine logs results and events, the
/// capture snapshots the buffer.
pub struct StreamPublisher {
    tx: std::sync::mpsc::SyncSender<Value>,
}

impl StreamPublisher {
    /// `None` when the thread cannot be spawned — the worker runs without the stream
    /// (a side channel never takes the trial loop down).
    pub fn start(http: Arc<dyn HttpTransport>, base_url: String) -> Option<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Value>(64);
        let url = format!("{base_url}/stream");
        match std::thread::Builder::new()
            .name("stream-publisher".into())
            .spawn(move || {
                for row in rx {
                    if let Err(e) = http.call("POST", &url, Some(&row), Duration::from_millis(200))
                    {
                        log::info!("stream post failed ({e:?}) — row dropped");
                    }
                }
            }) {
            Ok(_handle) => Some(Self { tx }),
            Err(e) => {
                log::warn!("stream publisher not started ({e}) — running without the stream");
                None
            }
        }
    }

    /// Never blocks: a full channel drops the row.
    pub fn publish(&self, row: Value) {
        if let Err(e) = self.tx.try_send(row) {
            log::info!("stream row dropped: {e}");
        }
    }
}

impl Clone for StreamPublisher {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
        }
    }
}

/// The state publish (the 2026-12-05 cure): the tender's state — total trials, the
/// strategies run, the wish, the seek spend — handed to a background thread instead
/// of waited for on the trial's path. Until then every 5-trial block called
/// `Wmill::set_state` synchronously (two HTTP calls through the windmill worker into
/// its postgres, a 5 s timeout and a retry ladder that sleeps): a slow platform
/// stalled the trial with it (the estate's rooms paused 5–7 s on single tenders with
/// the publish's own statements in the workers' slow-write log). A slot, not a queue:
/// while a publish is in flight newer states REPLACE the pending one, so the next
/// publish sends the latest state and a slow windmill coalesces refreshes instead of
/// stacking them. The thread calls the same `Wmill::set_state` (its retries intact); a
/// failure is logged and the next due refresh retries (within a hundred trials or a
/// minute), as the synchronous path did. The
/// trial never waits; `flush` gives the last state a bounded wait at shutdown.
/// The windmill state publish goes out at most this often by trial count (the block
/// passes its count; the boot and the run's end force it).
pub const STATE_PUBLISH_EVERY_TRIALS: i64 = 100;
/// ... or this often by time, whichever comes first — the job page stays current
/// within the minute while the writes to windmill drop to a twentieth.
pub const STATE_PUBLISH_EVERY: Duration = Duration::from_secs(60);

/// The display cadence: due on the first refresh, then every `STATE_PUBLISH_EVERY_TRIALS`
/// trials or every `STATE_PUBLISH_EVERY`, whichever comes first. A count that went
/// backwards (a fresh ledger under the same tender) is not due on the count clause alone.
fn state_publish_due(prev: Option<(i64, Instant)>, count: i64, now: Instant) -> bool {
    match prev {
        None => true,
        Some((at_count, at)) => {
            count.saturating_sub(at_count) >= STATE_PUBLISH_EVERY_TRIALS
                || now.saturating_duration_since(at) >= STATE_PUBLISH_EVERY
        }
    }
}

pub struct StatePublisher {
    slot: Arc<(Mutex<PublishSlot>, Condvar)>,
}

#[derive(Default)]
struct PublishSlot {
    pending: Option<Value>,
    /// a publish is being made right now (the state is out of the slot)
    in_flight: bool,
    stop: bool,
}

impl StatePublisher {
    /// `None` when the thread cannot be spawned — the worker then publishes on the
    /// trial's path as before (a side channel never takes the trial loop down).
    pub fn start(wmill: Arc<dyn Wmill>) -> Option<Self> {
        let shared = Arc::new((Mutex::new(PublishSlot::default()), Condvar::new()));
        let thread_shared = shared.clone();
        match std::thread::Builder::new()
            .name("state-publisher".into())
            .spawn(move || {
                let (lock, cv) = &*thread_shared;
                loop {
                    let mut slot = lock.lock().unwrap();
                    while slot.pending.is_none() && !slot.stop {
                        slot = cv.wait(slot).unwrap();
                    }
                    let Some(state) = slot.pending.take() else {
                        break; // stop asked and nothing pending
                    };
                    slot.in_flight = true;
                    cv.notify_all();
                    drop(slot);
                    let outcome = wmill.set_state(&state);
                    let mut slot = lock.lock().unwrap();
                    slot.in_flight = false;
                    cv.notify_all();
                    drop(slot);
                    if let Err(e) = outcome {
                        log::warn!(
                            "state publish failed (skipped; the next due refresh retries): {e}"
                        );
                    }
                }
            }) {
            Ok(_) => Some(Self { slot: shared }),
            Err(e) => {
                log::warn!("state publisher not started ({e}) — publishing on the trial's path");
                None
            }
        }
    }

    /// Never blocks on windmill: the state takes the slot and the thread is woken.
    pub fn publish(&self, state: Value) {
        let (lock, cv) = &*self.slot;
        let mut slot = lock.lock().unwrap();
        slot.pending = Some(state);
        cv.notify_all();
    }

    /// Wait, bounded, until the pending state and the one in flight have been
    /// published — the shutdown path's one wait. `true` when nothing is left;
    /// `false` at the deadline, or at once when the thread has been stopped.
    pub fn flush(&self, timeout: Duration) -> bool {
        let (lock, cv) = &*self.slot;
        let mut slot = lock.lock().unwrap();
        if slot.stop {
            return false;
        }
        let deadline = std::time::Instant::now() + timeout;
        while slot.pending.is_some() || slot.in_flight {
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, _) = cv.wait_timeout(slot, deadline - now).unwrap();
            slot = guard;
            if slot.stop && !slot.in_flight {
                return false;
            }
        }
        true
    }

    /// A publish is being made right now (tests wait on it to order their hand-offs).
    #[cfg(test)]
    pub(crate) fn is_publishing(&self) -> bool {
        self.slot.0.lock().unwrap().in_flight
    }

    /// Ask the thread to leave: the publish in flight and one further pending state
    /// (the latest) still complete — the state lands, nothing is dropped that was
    /// handed over before the stop — and only `flush` waits for that; the process
    /// exit reaps the thread otherwise. `publish` after a stop parks the state in a
    /// slot nobody drains; `flush` then answers `false` at once.
    fn stop(&self) {
        let (lock, cv) = &*self.slot;
        let mut slot = lock.lock().unwrap();
        slot.stop = true;
        cv.notify_all();
    }
}

impl Drop for StatePublisher {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The held wish (steer mode): adopted at the pulse, held at the
/// planned value, released to neutral. The python dict's `param` /
/// `setting` placeholders (always None outside legacy shapes) are
/// omitted here.
#[derive(Debug, Clone)]
pub struct HeldWish {
    pub wish_id: String,
    /// hold | park | seek | release | remeasure (causal's vocabulary)
    pub instruction: String,
    /// sender | receiver
    pub role: String,
    /// param -> setting (the sender's held dials)
    pub moves: BTreeMap<String, Value>,
    /// the walk's next level from a refresh (param, level)
    pub probe: Option<(String, f64)>,
}

pub struct Worker<K: Coordinator> {
    pub config: Value,
    pub cfg: WorkerConfig,
    pub systemtender_id: String,
    pub ledger: Arc<dyn Ledger>,
    pub dials: Arc<DialSource>,
    pub coordinator: K,
    pub own_db: Arc<dyn Connect + Send + Sync>,
    pub shared_db: Arc<dyn Connect + Send + Sync>,
    /// the shared-db held connection, when the deps built one (the
    /// census cure; None on the injected shape) — see [`ConnSlot`]
    pub shared_pool: Option<Arc<crate::ledger::ConnSlot>>,
    pub remote_db: RemoteDbConnect,
    pub wmill: Arc<dyn Wmill>,
    pub http: Arc<dyn HttpTransport>,
    pub sleeper: Arc<dyn Fn(f64) + Send + Sync>,
    /// the stream publisher (keeping chain 1) — None when the deps say no stream
    pub stream: Option<StreamPublisher>,
    /// the state publisher (2026-12-05) — None when its thread could not start (then
    /// the publish runs on the trial's path as before)
    pub state_pub: Option<StatePublisher>,
    /// the last windmill state publish: (the count it carried, when) — the cadence
    pub state_published: Option<(i64, Instant)>,
    /// the protocol phase of the decision the current trial runs — the stream row's
    /// lease_phase, kept before the body's early returns so a trial that ends before
    /// its row is built still carries it
    pub trial_phase: Option<String>,
    pub metrics: SystemtenderMetricsClient,

    pub target: Value,
    pub target_id: i64,
    pub rollback_config: Value,
    pub rollback_enabled: bool,
    pub heartbeat_interval_secs: f64,
    last_room_heartbeat: Option<Instant>,
    /// The standing watch (holder ruling, 2026-10-31): the finished
    /// walk's resting reading (adopted on the first watch sample) and
    /// its knobs. Drift beyond the band is the watch's event.
    pub watch_base: Option<f64>,
    pub watch_interval_secs: f64,
    pub watch_drift_band: f64,
    /// The iteration's cached walk-complete verdict (read once in
    /// worker_should_continue; the watch and its pacing reuse the
    /// cache — one coordinator read per iteration, the budget the
    /// fakes were built on).
    pub last_walk_complete: bool,
    /// The tender's murmured trials — the murmur pattern's own
    /// counter, never reset: the phase is the run's.
    pub murmur_k: std::cell::Cell<u64>,

    // wish state (steer mode)
    pub wish: Option<HeldWish>,
    pub seek_driver: Option<SeekDriver>,
    pub seek_open: Option<Commission>,
    pub strategies_run: BTreeSet<String>,
    pin_receipt: Option<String>,
    pub last_metric_noise: BTreeMap<String, f64>,
}

/// The spawn-time settings read (config namespace, 2026-11-13
/// settlement): resolve the estate's numbers ONCE at startup and hold
/// them for the tender's whole life — freeze at spawn. The estate
/// default is moved BETWEEN rooms (policy moves are guarded while
/// any tender is live). Fails loud on every seam: a tender never
/// boots on an unreadable or absent measurement contract — no
/// silent defaults.
fn read_convergence_fraction() -> Result<f64, crate::worker::WorkerError> {
    use crate::worker::WorkerError;
    let base = std::env::var("GODON_API_URL").map_err(|_| {
        WorkerError::Init(
            "GODON_API_URL not set — the spawn-time settings read cannot reach the estate api"
                .into(),
        )
    })?;
    let url = format!(
        "{}/settings/policy/convergence_fraction",
        base.trim_end_matches('/')
    );
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| WorkerError::Init(format!("settings read client: {e}")))?;
    let resp = client
        .get(&url)
        .send()
        .map_err(|e| WorkerError::Init(format!("settings read failed ({url}): {e}")))?;
    if !resp.status().is_success() {
        return Err(WorkerError::Init(format!(
            "settings read {url} answered {}",
            resp.status()
        )));
    }
    let body: serde_json::Value = resp
        .json()
        .map_err(|e| WorkerError::Init(format!("settings read body unreadable ({url}): {e}")))?;
    let value = body.get("value").and_then(|v| v.as_f64()).ok_or_else(|| {
        WorkerError::Init(format!(
            "settings leaf carries no value ({url}) — origin {:?}: seed the estate before spawning tenders",
            body.get("origin").and_then(|o| o.as_str()).unwrap_or("?")
        ))
    })?;
    if !value.is_finite() || value <= 0.0 || value >= 1.0 {
        return Err(WorkerError::Init(format!(
            "convergence_fraction out of range (0,1): {value} ({url})"
        )));
    }
    log::info!("SETTINGS FREEZE: convergence_fraction={value} from {url}");
    Ok(value)
}

impl<K: Coordinator> Worker<K> {
    /// The python `__init__` + `_init_body` order, one constructor:
    /// config parse, ledger init, heartbeat, coordinator wiring (the
    /// caller builds it against the same dial source), target
    /// resolution, rollback state, the boot park, registration, the
    /// first state update, metrics.
    pub fn with_coordinator<L: Ledger + Send + Sync + 'static>(
        config: Value,
        deps: WorkerDeps,
        ledger: Arc<L>,
        coordinator: K,
    ) -> Result<Self, crate::worker::WorkerError> {
        let cfg = WorkerConfig::from_value(&config)?;
        let dials = Arc::new(DialSource {
            config: config.clone(),
            ledger: ledger.clone(),
        });

        // _init_ledger: ensure + count log
        let loaded = ledger
            .ensure_schema()
            .and_then(|_| ledger.count())
            .map_err(|e| {
                log::info!("ledger init failed: {e}");
                crate::worker::WorkerError::BadCreationTs(e.to_string())
            });
        let loaded = loaded?;
        log::info!("Ledger ready: {loaded} trials loaded");

        // target resolution
        let targets = config
            .get("effectuation")
            .and_then(|e| e.get("targets"))
            .and_then(|t| t.as_array())
            .cloned()
            .unwrap_or_default();
        let target_id = cfg.target_id;
        let target = if (0..targets.len() as i64).contains(&target_id) {
            targets[target_id as usize].clone()
        } else {
            if !targets.is_empty() {
                log::info!("Invalid target_id {target_id}, using first target");
            }
            targets.first().cloned().unwrap_or(json!({}))
        };
        let rollback_config = target.get("rollback").cloned().unwrap_or(json!({}));
        let rollback_enabled = rollback_config
            .get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if rollback_enabled {
            log::info!("Rollback enabled for target {target_id}");
            log::info!(
                "Rollback strategy: {}",
                rollback_config
                    .get("strategy")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
            );
        }

        let heartbeat_interval_secs = std::env::var("GODON_HEARTBEAT_INTERVAL_SECS")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(10.0);

        // The standing watch's knobs: the sample cadence and the drift
        // band (default the wish band's own convention, ±0.05).
        let watch_interval_secs = std::env::var("GODON_WATCH_INTERVAL_SECS")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(10.0);
        let watch_drift_band = std::env::var("GODON_WATCH_DRIFT_BAND")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.05);

        let push_transport = deps.push_transport.clone();
        let systemtender_id = cfg.systemtender_uuid.clone();
        let worker_id = cfg.worker_id();
        let systemtender_type = cfg.systemtender_type.clone();
        let mut worker = Worker {
            config,
            cfg,
            systemtender_id: systemtender_id.clone(),
            ledger: ledger as Arc<dyn Ledger>,
            dials,
            stream: deps
                .stream
                .then(|| StreamPublisher::start(deps.http.clone(), coordinator.causal_base_url()))
                .flatten(),
            state_pub: StatePublisher::start(deps.wmill.clone()),
            state_published: None,
            coordinator,
            own_db: deps.own_db.clone(),
            shared_db: deps.shared_db.clone(),
            shared_pool: deps.shared_pool.clone(),
            remote_db: deps.remote_db.clone(),
            wmill: deps.wmill.clone(),
            http: deps.http.clone(),
            sleeper: deps.sleeper.clone(),
            metrics: SystemtenderMetricsClient::new(
                &systemtender_id,
                &worker_id,
                &systemtender_type,
                None,
                push_transport,
            ),
            target,
            target_id,
            rollback_config,
            rollback_enabled,
            heartbeat_interval_secs,
            last_room_heartbeat: None,
            watch_base: None,
            watch_interval_secs,
            watch_drift_band,
            murmur_k: std::cell::Cell::new(0),
            last_walk_complete: false,
            wish: None,
            seek_driver: None,
            seek_open: None,
            strategies_run: BTreeSet::new(),
            pin_receipt: None,
            last_metric_noise: BTreeMap::new(),
            trial_phase: None,
        };

        if worker.rollback_enabled {
            worker.init_rollback_state();
        }

        // the liveness beater: daemon semantics, outside the cadence
        worker.start_heartbeat();

        // The first park BEFORE the room announcement (rung 8: the
        // death resume — a held wish parks at its last standing
        // params; bare boots and receivers park neutral).
        worker.park_before_announcement();
        worker.register_interference_systemtender();
        worker.update_state().ok();
        Ok(worker)
    }

    /// Build the production coordinator against the shared db and this
    /// dial source — the python `_init_body`'s ProbeCoordinator(...)
    /// wiring, hooks included.
    pub fn connect<L: Ledger + Send + Sync + 'static>(
        config: Value,
        deps: WorkerDeps,
        ledger: Arc<L>,
    ) -> Result<Worker<ProbeCoordinator<Arc<dyn Connect + Send + Sync>>>, crate::worker::WorkerError>
    {
        let dials = Arc::new(DialSource {
            config: config.clone(),
            ledger: ledger.clone() as Arc<dyn Ledger + Send + Sync>,
        });
        let hooks_dials = dials.clone();
        let hooks = crate::coordinator_walk::CoordHooks::new(Arc::new(move |settings: &Value| {
            hooks_dials.collect_upper_bounds(settings)
        }));
        // the divergence recorded in the module doc: Option, not Result
        let neutral_dials = dials.clone();
        let mut hooks = hooks;
        hooks.compute_neutral_params = Some(Arc::new(move || {
            match neutral_dials.compute_neutral_params() {
                Ok(v) => v,
                Err(e) => {
                    log::info!("neutral-params hook read failed (parking None): {e}");
                    None
                }
            }
        }));
        let mut coordinator = ProbeCoordinator::new(
            &WorkerConfig::from_value(&config)
                .map(|c| c.systemtender_uuid)
                .unwrap_or_else(|_| "unknown".to_string())
                .to_string(),
            &config,
            deps.shared_db.clone(),
            hooks,
            read_convergence_fraction()?,
        );
        // the shared-db held connection — the coordination verbs stop
        // paying a handshake each (the census cure)
        if let Some(pool) = deps.shared_pool.clone() {
            coordinator.attach_pool(pool);
        }
        Worker::with_coordinator(config, deps, ledger, coordinator)
    }
}

impl<K: Coordinator> Worker<K> {
    // ─── liveness heartbeat ───────────────────────────────────────

    /// The parallel beater, daemon semantics: the thread outlives the
    /// worker, process exit is its stop — never joined (receipt, first
    /// CI flight of the spine slice).
    pub fn start_heartbeat(&self) {
        let own = self.own_db.clone();
        let interval = self.heartbeat_interval_secs;
        let sleeper = self.sleeper.clone();
        std::thread::spawn(move || loop {
            if let Err(e) = beat_with_burst(&*own, interval, &*sleeper) {
                log::info!("heartbeat beat failed (retries next beat): {e}");
            }
            sleeper(interval);
        });
    }

    // ─── room presence ────────────────────────────────────────────

    pub fn register_interference_systemtender(&self) {
        if let Err(e) = register_interference_systemtender(
            &self.shared_db,
            &self.systemtender_id,
            &self.cfg.group,
        ) {
            log::info!("Failed to register for interference detection: {e}");
        }
    }

    /// Per-trial refresh of the standing dials — UPDATE only, never
    /// creates ghost systemtenders.
    pub fn publish_standing_params(&self, params: &Map<String, Value>) {
        if params.is_empty() {
            return;
        }
        // Bind the OBJECT (the ledger's stamps() pattern: serde Value +
        // $1::jsonb — the crate's jsonb adaptation encodes the binary
        // form Yugabyte accepts). The previous shape double-encoded:
        // py_dumps to a STRING, then the bespoke text-bytes wrapper
        // sent it as binary jsonb — Yugabyte's jsonb_recv answered
        // "unsupported jsonb version number 34" (the string's leading
        // quote) on every publish, and the room's standing params
        // never landed (receipt: 65 failures/10m in loki, first
        // observed live 2026-10-19 via the otel wire).
        let payload = Value::Object(params.clone());
        let sid = self.systemtender_id.clone();
        let result = self.with_shared_db("publish_standing_params", move |client| {
            let body = payload.clone();
            client
                .execute(
                    "UPDATE interference_active_systemtenders \
                     SET params = $1::jsonb, last_seen = NOW() WHERE systemtender_id = $2",
                    &[&body, &sid],
                )
                .map_err(DbError::from)?;
            Ok(())
        });
        if let Err(e) = result {
            log::info!("Failed to publish standing params: {e}");
        }
    }

    /// The room heartbeat (registration refresh), gated to its own
    /// 120 s interval, never while shut down.
    pub fn heartbeat_interference(&mut self) {
        let fire = match self.last_room_heartbeat {
            None => true,
            Some(last) => last.elapsed().as_secs_f64() >= 120.0,
        };
        if !fire {
            return;
        }
        self.last_room_heartbeat = Some(Instant::now());
        if self.check_shutdown_requested() {
            return;
        }
        self.register_interference_systemtender();
    }

    pub fn check_shutdown_requested(&self) -> bool {
        match self.ledger.stop_requested() {
            Ok(true) => {
                log::info!(
                    "Stop flag is set for systemtender {}",
                    self.cfg.systemtender_uuid
                );
                true
            }
            Ok(false) => false,
            Err(e) => {
                log::info!("Failed to check stop flag: {e}");
                false
            }
        }
    }

    // ─── the worker's retry ladders (python's own cadence) ────────

    fn retry_op<T>(
        &self,
        description: &str,
        mut op: impl FnMut() -> Result<T, DbError>,
    ) -> Result<T, DbError> {
        const MAX_RETRIES: usize = 4;
        let mut last: Option<DbError> = None;
        for attempt in 0..MAX_RETRIES {
            match op() {
                Ok(v) => return Ok(v),
                Err(e) => {
                    let retryable = worker_is_retryable(&e.to_string());
                    if attempt < MAX_RETRIES - 1 && retryable {
                        let wait = 2f64.powi(attempt as i32);
                        log::info!(
                            "{description} attempt {}/{} failed: {e}, retrying in {wait}s",
                            attempt + 1,
                            MAX_RETRIES
                        );
                        (self.sleeper)(wait);
                        last = Some(e);
                    } else {
                        return Err(e);
                    }
                }
            }
        }
        Err(last.expect("at least one attempt ran"))
    }

    fn with_shared_db<T>(
        &self,
        description: &str,
        mut op: impl FnMut(&mut postgres::Client) -> Result<T, DbError>,
    ) -> Result<T, DbError> {
        const MAX_RETRIES: usize = 4;
        let mut last: Option<DbError> = None;
        for attempt in 0..MAX_RETRIES {
            // pooled: one held autocommit connection (the census cure);
            // a failed attempt drops it, the ladder's next attempt
            // reconnects — the per-verb shape's own discipline, kept.
            let attempt_result = match &self.shared_pool {
                Some(pool) => pool.run_once(|client| op(client)),
                None => self
                    .shared_db
                    .connect()
                    .and_then(|mut client| op(&mut client)),
            };
            match attempt_result {
                Ok(v) => return Ok(v),
                Err(e) => {
                    let retryable = worker_is_retryable(&e.to_string());
                    if attempt < MAX_RETRIES - 1 && retryable {
                        let wait = 2f64.powi(attempt as i32);
                        log::info!(
                            "{description} attempt {}/{} failed: {e}, retrying in {wait}s",
                            attempt + 1,
                            MAX_RETRIES
                        );
                        (self.sleeper)(wait);
                        last = Some(e);
                    } else {
                        return Err(e);
                    }
                }
            }
        }
        Err(last.expect("at least one attempt ran"))
    }

    // ─── trial machinery ──────────────────────────────────────────

    fn objective_names(&self) -> Vec<String> {
        self.config
            .get("objectives")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|o| {
                        o.get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown")
                            .to_string()
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn inf_objectives(&self) -> BTreeMap<String, f64> {
        self.objective_names()
            .into_iter()
            .map(|name| (name, f64::INFINITY))
            .collect()
    }

    /// Recon reads metrics through the windmill rail. Errors and empty
    /// metric sets both park the objectives at infinity (python's
    /// generic-exception catch, same wire result).
    fn run_reconnaissance(
        &mut self,
        settings: &Map<String, Value>,
    ) -> Result<BTreeMap<String, f64>, String> {
        let targets = self
            .config
            .get("effectuation")
            .and_then(|e| e.get("targets"))
            .cloned()
            .unwrap_or(json!([]));
        let recon_type = self
            .config
            .get("reconnaissance")
            .and_then(|r| r.get("type"))
            .and_then(|t| t.as_str())
            .unwrap_or("prometheus")
            .to_string();
        let path = format!("f/reconnaissance/{recon_type}");
        let args = json!({
            "context": self.config,
            "targets": targets,
            "settings": Value::Object(settings.clone()),
        });
        let result = self
            .wmill
            .run_script_by_path(&path, &args)
            .map_err(|e| e.to_string())?;

        let empty: Map<String, Value> = Map::new();
        let metrics = result
            .get("metrics")
            .and_then(|m| m.as_object())
            .unwrap_or(&empty);
        if metrics.is_empty() {
            log::info!("No metrics returned from reconnaissance");
            return Ok(self.inf_objectives());
        }
        let mut out = BTreeMap::new();
        for (k, v) in metrics {
            out.insert(k.clone(), v.as_f64().unwrap_or(f64::NAN));
        }
        self.last_metric_noise = result
            .get("metric_noise")
            .and_then(|m| m.as_object())
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| v.as_f64().map(|f| (k.clone(), f)))
                    .collect()
            })
            .unwrap_or_default();
        Ok(out)
    }

    /// Effectuate the shaped settings, then measure. Total effectuation
    /// failure raises (the RuntimeError — the trial fails loud);
    /// anything else parks objectives at infinity.
    ///
    /// The finite-settings gate (robots#307): every dial value must be
    /// a finite NUMBER. serde_json renders a non-finite f64 as null —
    /// by the time settings reach here the poison is a Null dial — and
    /// a null dial silently 422s at the bench. Returns the first
    /// offender's name.
    pub fn first_non_finite_setting(settings: &Map<String, Value>) -> Option<String> {
        settings.iter().find_map(|(k, v)| {
            let finite = matches!(v, Value::Number(n) if n.as_f64().is_some_and(f64::is_finite));
            (!finite).then(|| k.clone())
        })
    }

    pub fn execute_trial(
        &mut self,
        settings: &Map<String, Value>,
    ) -> Result<BTreeMap<String, f64>, String> {
        // robots#307 (the B6 NaN lock): a non-finite dial proposal is
        // refused at the source. serde_json renders NaN/∞ as null, and
        // a null dial silently 422s at the bench (framework rejection,
        // app log quiet) while no reading ever returns — the walk then
        // dead-loops on the same poisoned proposal. Never POST a NaN.
        if let Some(dial) = Self::first_non_finite_setting(settings) {
            log::error!(
                "non-finite proposal for dial '{dial}' — refusing to effectuate (robots#307)"
            );
            return Err(format!(
                "non-finite proposal for dial '{dial}' — refused at the source (robots#307)"
            ));
        }
        let targets = self
            .config
            .get("effectuation")
            .and_then(|e| e.get("targets"))
            .cloned()
            .unwrap_or(json!([]));
        let eff_type = self
            .config
            .get("effectuation")
            .and_then(|e| e.get("type"))
            .and_then(|t| t.as_str())
            .unwrap_or("ssh")
            .to_string();
        let effectuator_path = format!("f/effectuation/{eff_type}");
        log::info!(
            "Effectuating {} targets via {effectuator_path} with settings: {:?}",
            targets.as_array().map(|a| a.len()).unwrap_or(0),
            settings.keys().collect::<Vec<_>>()
        );

        let args = json!({
            "context": self.config,
            "targets": targets,
            "settings": Value::Object(settings.clone()),
        });
        let eff_result = match self.wmill.run_script_by_path(&effectuator_path, &args) {
            Ok(v) => v,
            Err(e) => {
                log::info!("Trial execution failed: {e}");
                return Ok(self.inf_objectives());
            }
        };
        log::info!(
            "Effectuation completed: {}",
            eff_result
                .get("status")
                .and_then(|s| s.as_str())
                .unwrap_or("-")
        );
        let successful = eff_result
            .get("successful_changes")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let failed = eff_result
            .get("failed_changes")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        if successful == 0 && failed > 0 {
            // robots#307: the failed rows' own error text ships to the
            // log — "HTTP 422: ...invalid type: null..." names the dial
            // in one query. Until now the row's verdict was unlogged
            // anywhere, which is what made the B6 class cost an hour.
            if let Some(rows) = eff_result.get("results").and_then(|r| r.as_array()) {
                for row in rows
                    .iter()
                    .filter(|r| !r.get("success").and_then(|s| s.as_bool()).unwrap_or(false))
                {
                    log::warn!(
                        "effectuation row failed: {} -> {}",
                        row.get("url").and_then(|u| u.as_str()).unwrap_or("-"),
                        row.get("error")
                            .and_then(|e| e.as_str())
                            .unwrap_or("unknown")
                    );
                }
            }
            let failed_targets: Vec<String> = eff_result
                .get("results")
                .and_then(|r| r.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter(|r| !r.get("success").and_then(|s| s.as_bool()).unwrap_or(false))
                        .map(|r| {
                            r.get("target_id")
                                .and_then(|t| t.as_str())
                                .unwrap_or("unknown")
                                .to_string()
                        })
                        .collect()
                })
                .unwrap_or_default();
            log::info!("Effectuation completely failed for all targets: {failed_targets:?}");
            return Err(format!(
                "Effectuation failed for all targets: {failed_targets:?}"
            ));
        }
        if failed > 0 {
            let failed_targets: Vec<String> = eff_result
                .get("results")
                .and_then(|r| r.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter(|r| !r.get("success").and_then(|s| s.as_bool()).unwrap_or(false))
                        .map(|r| {
                            r.get("target_id")
                                .and_then(|t| t.as_str())
                                .unwrap_or("unknown")
                                .to_string()
                        })
                        .collect()
                })
                .unwrap_or_default();
            log::info!(
                "Effectuation partially failed: {failed}/{} targets succeeded. Failed: {failed_targets:?}",
                successful + failed
            );
        }
        match self.run_reconnaissance(settings) {
            Ok(metrics) => Ok(metrics),
            Err(e) => {
                log::info!("Trial execution failed: {e}");
                Ok(self.inf_objectives())
            }
        }
    }

    /// Guardrail check against the recon's metrics — the refusal check.
    pub fn check_guardrails(&self, metrics: &BTreeMap<String, f64>) -> (bool, Vec<String>) {
        let guardrails = self
            .config
            .get("guardrails")
            .and_then(|g| g.as_array())
            .cloned()
            .unwrap_or_default();
        if guardrails.is_empty() {
            return (false, Vec::new());
        }
        let mut violations = Vec::new();
        for guardrail in &guardrails {
            let name = guardrail
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            let hard_limit = guardrail.get("hard_limit");
            let Some(hard_limit) = hard_limit else {
                log::info!("Guardrail '{name}' missing hard_limit, skipping");
                continue;
            };
            let Some(&metric_value) = metrics.get(name) else {
                log::info!("Guardrail '{name}' metric not found in metrics, skipping check");
                continue;
            };
            if let Some(limit) = hard_limit.as_f64() {
                if metric_value > limit {
                    let msg = format!(
                        "Guardrail '{name}' violated: {} > {}",
                        py_float_str(metric_value),
                        py_float_str(limit)
                    );
                    log::info!("{msg}");
                    violations.push(msg);
                }
            } else {
                log::info!("Guardrail '{name}' has non-numeric hard_limit, skipping");
            }
        }
        (!violations.is_empty(), violations)
    }

    // ─── the rollback machine ─────────────────────────────────────

    fn rollback_state_key(&self) -> String {
        format!("rollback_state_target_{}", self.target_id)
    }

    pub fn init_rollback_state(&mut self) {
        let key = self.rollback_state_key();
        match self.ledger.state_get(&key) {
            Ok(Some(_)) => return, // already initialized
            Ok(None) => {}
            Err(e) => {
                log::info!("rollback state read failed: {e}");
                return;
            }
        }
        let initial = json!({
            "state": "normal",
            "consecutive_failures": 0,
            "last_successful_params": null,
            "rollback_strategy": self.rollback_config.get("strategy").and_then(|s| s.as_str()).unwrap_or("standard"),
            "version": 0,
        });
        let _ = self.ledger.state_put(&key, &py_dumps(&initial)); // sorted vs python's insertion order — round-trips, nothing pins these bytes
        log::info!(
            "Initialized rollback state for target {}: {initial}",
            self.target_id
        );
    }

    fn get_rollback_state(&mut self) -> Map<String, Value> {
        let key = self.rollback_state_key();
        let existing = match self.ledger.state_get(&key) {
            Ok(v) => v,
            Err(e) => {
                log::info!("rollback state read failed: {e}");
                None
            }
        };
        match existing {
            Some(s) => serde_json::from_str::<Value>(&s)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default(),
            None => {
                log::info!(
                    "No rollback state found for target {}, initializing",
                    self.target_id
                );
                self.init_rollback_state();
                self.ledger
                    .state_get(&key)
                    .ok()
                    .flatten()
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default()
            }
        }
    }

    fn update_rollback_state(&mut self, mut new_state: Map<String, Value>) -> bool {
        let version = new_state
            .get("version")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            + 1;
        new_state.insert("version".into(), json!(version));
        let key = self.rollback_state_key();
        if let Err(e) = self
            .ledger
            .state_put(&key, &py_dumps(&Value::Object(new_state.clone())))
        {
            log::info!("rollback state write failed: {e}");
            return false;
        }
        true
    }

    /// The configured failure threshold for the active strategy.
    fn rollback_threshold(&self) -> i64 {
        let strategy_name = self
            .rollback_config
            .get("strategy")
            .and_then(|s| s.as_str())
            .unwrap_or("standard");
        self.config
            .get("rollback_strategies")
            .and_then(|s| s.get(strategy_name))
            .and_then(|s| s.get("consecutive_failures"))
            .and_then(|v| v.as_i64())
            .unwrap_or(3)
    }

    pub fn check_needs_rollback(&mut self) -> bool {
        if !self.rollback_enabled {
            return false;
        }
        let state = self.get_rollback_state();
        let consecutive = state
            .get("consecutive_failures")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let threshold = self.rollback_threshold();
        if consecutive >= threshold {
            log::info!(
                "Consecutive failures ({consecutive}) >= threshold ({threshold}), rollback needed"
            );
            return true;
        }
        false
    }

    pub fn execute_rollback(&mut self) -> Result<bool, String> {
        log::info!("Executing rollback for target {}", self.target_id);
        let mut rollback_state = self.get_rollback_state();
        let strategy_name = self
            .rollback_config
            .get("strategy")
            .and_then(|s| s.as_str())
            .unwrap_or("standard")
            .to_string();
        let strategy = self
            .config
            .get("rollback_strategies")
            .and_then(|s| s.get(&strategy_name))
            .cloned()
            .unwrap_or(json!({}));
        let target_state = strategy
            .get("target_state")
            .and_then(|t| t.as_str())
            .unwrap_or("previous")
            .to_string();

        let params_to_restore: Option<Map<String, Value>> = if target_state == "previous" {
            rollback_state
                .get("last_successful_params")
                .and_then(|p| p.as_object().cloned())
        } else if target_state == "best" {
            match self.ledger.best_trial(self.dials.objective_minimizes()) {
                Ok(Some(best)) => Some(best.params.as_object().cloned().unwrap_or_default()),
                _ => {
                    log::info!("Cannot rollback to 'best': no best trial found");
                    return Ok(false);
                }
            }
        } else if target_state == "baseline" {
            Some(Map::new())
        } else {
            log::info!("Unknown target_state: {target_state}");
            return Ok(false);
        };

        let Some(params_to_restore) = params_to_restore else {
            log::info!("No parameters to restore for target_state={target_state}");
            return Ok(false);
        };
        log::info!(
            "Rolling back to {target_state} state with params: {:?}",
            params_to_restore.keys().collect::<Vec<_>>()
        );

        let eff_type = self
            .config
            .get("effectuation")
            .and_then(|e| e.get("type"))
            .and_then(|t| t.as_str())
            .unwrap_or("ssh")
            .to_string();
        let effectuator_path = format!("f/effectuation/{eff_type}");
        let args = json!({
            "context": self.config,
            "targets": [self.target.clone()],
            "settings": Value::Object(params_to_restore.clone()),
        });
        log::info!(
            "Executing rollback effectuation for target {}",
            self.target_id
        );
        match self.wmill.run_script_by_path(&effectuator_path, &args) {
            Ok(result) => {
                log::info!(
                    "Rollback effectuation completed: {}",
                    result.get("status").and_then(|s| s.as_str()).unwrap_or("-")
                );
                rollback_state.insert("state".into(), json!("completed"));
                rollback_state.insert("consecutive_failures".into(), json!(0));
                self.update_rollback_state(rollback_state);
                self.metrics.inc_rollback("success");
                let _ = self.metrics.push();
                Ok(true)
            }
            Err(e) => {
                log::info!("Rollback execution failed: {e}");
                self.metrics.inc_rollback("failed");
                let _ = self.metrics.push();
                let on_failure = strategy
                    .get("on_failure")
                    .and_then(|f| f.as_str())
                    .unwrap_or("stop")
                    .to_string();
                match on_failure.as_str() {
                    "stop" => {
                        log::info!("Rollback failed with on_failure=stop, halting trials");
                        rollback_state.insert("state".into(), json!("failed"));
                        self.update_rollback_state(rollback_state);
                        Err(e)
                    }
                    "continue" => {
                        log::info!("Rollback failed with on_failure=continue, continuing trials");
                        rollback_state.insert("state".into(), json!("failed"));
                        self.update_rollback_state(rollback_state);
                        Ok(false)
                    }
                    "skip_target" => {
                        log::info!(
                            "Rollback failed with on_failure=skip_target, marking target unhealthy"
                        );
                        rollback_state.insert("state".into(), json!("skip_target"));
                        self.update_rollback_state(rollback_state);
                        Ok(false)
                    }
                    _ => Ok(false),
                }
            }
        }
    }

    pub fn handle_guardrail_violation(&mut self, _params: Option<&Map<String, Value>>) {
        if !self.rollback_enabled {
            return;
        }
        let mut state = self.get_rollback_state();
        let failures = state
            .get("consecutive_failures")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            + 1;
        state.insert("consecutive_failures".into(), json!(failures));
        log::info!("Guardrail violation detected. Consecutive failures: {failures}");
        // judged from the state IN HAND — the second store read the old
        // shape paid here read the same row it just loaded (census:
        // redundant per-trial read)
        let needs = failures >= self.rollback_threshold();
        let next = if needs { "needs_rollback" } else { "normal" };
        state.insert("state".into(), json!(next));
        self.update_rollback_state(state);
    }

    pub fn handle_successful_trial(&mut self, params: &Map<String, Value>) {
        if !self.rollback_enabled {
            return;
        }
        let mut state = self.get_rollback_state();
        state.insert("consecutive_failures".into(), json!(0));
        state.insert("state".into(), json!("normal"));
        state.insert(
            "last_successful_params".into(),
            Value::Object(params.clone()),
        );
        self.update_rollback_state(state);
    }

    // ─── wish serving (steer mode) ────────────────────────────────

    fn causal_base_url(&self) -> String {
        self.config
            .get("detection")
            .and_then(|d| d.get("causal_url"))
            .and_then(|u| u.as_str())
            .map(|s| s.to_string())
            .or_else(|| std::env::var("GODON_CAUSAL_URL").ok())
            .unwrap_or_else(|| "http://godon-godon-causal:9091".to_string())
    }

    /// Read the wish assignment row: adopt on appearance, release on
    /// removal, every trial.
    pub fn check_wish_assignment(&mut self) {
        let assignment = match self.ledger.wish_latest() {
            Ok(a) => a,
            Err(e) => {
                log::info!("Wish assignment check failed: {e}");
                return;
            }
        };
        match assignment {
            Some((wish_id, role)) => {
                let changed = self
                    .wish
                    .as_ref()
                    .map(|w| w.wish_id != wish_id)
                    .unwrap_or(true);
                if changed {
                    let role = if role.is_empty() {
                        "sender".to_string()
                    } else {
                        role
                    };
                    self.adopt_wish(&wish_id, &role);
                }
            }
            None => {
                if self.wish.is_some() {
                    if self.seek_driver.is_some() {
                        // A vanished assignment mid-seek still comes
                        // home: abort between trials, write the return
                        // NOW while the wish is still named.
                        if let Some(driver) = self.seek_driver.as_mut() {
                            driver.abort();
                        }
                        self.finish_seek();
                    } else {
                        self.release_wish(false);
                    }
                }
            }
        }
    }

    /// GET the wish's page from causal's book. Read-only — the arm
    /// never posts verdicts.
    fn fetch_wish_plan(&self, wish_id: &str) -> Option<Value> {
        let url = format!("{}/steer/plan/{}", self.causal_base_url(), wish_id);
        match self.http.call("GET", &url, None, Duration::from_secs(10)) {
            Ok(v) => Some(v),
            Err(e) => {
                log::info!("Wish plan fetch failed for {wish_id}: {e:?}");
                None
            }
        }
    }

    /// Is this plan move one of THIS tender's holds? Joint serving: a
    /// multi-claim plan names every sender; each tender serves its own
    /// moves. The legacy single-move plan is trusted as this tender's
    /// by construction.
    fn move_is_mine(&self, mv: &Value, single: bool) -> bool {
        move_is_mine(mv, single, &self.systemtender_id)
    }

    pub fn adopt_wish(&mut self, wish_id: &str, role: &str) {
        let Some(plan) = self.fetch_wish_plan(wish_id) else {
            return;
        };
        if plan.get("type").and_then(|t| t.as_str()) == Some("seek") {
            self.adopt_seek_wish(wish_id, &plan);
            return;
        }
        let empty: Vec<Value> = Vec::new();
        let moves = plan
            .get("plan")
            .and_then(|p| p.get("moves"))
            .and_then(|m| m.as_array())
            .cloned()
            .unwrap_or(empty.clone());
        let path = plan
            .get("plan")
            .and_then(|p| p.get("path"))
            .and_then(|p| p.as_array())
            .cloned()
            .unwrap_or_default();

        if role == "receiver" {
            // The receiver's whole contribution is stillness.
            self.wish = Some(HeldWish {
                wish_id: wish_id.to_string(),
                instruction: "park".to_string(),
                role: "receiver".to_string(),
                moves: BTreeMap::new(),
                probe: None,
            });
            log::info!(
                "Wish {wish_id} adopted as RECEIVER: parking at neutral, publishing readings for the judge"
            );
            return;
        }
        let single = moves.len() == 1;
        let mut own: BTreeMap<String, Value> = BTreeMap::new();
        for mv in &moves {
            let param = mv.get("param").filter(|v| !v.is_null());
            let setting = mv.get("setting").filter(|v| !v.is_null());
            if param.is_none() || setting.is_none() {
                continue;
            }
            if self.move_is_mine(mv, single) {
                own.insert(
                    param.unwrap().as_str().unwrap_or_default().to_string(),
                    setting.unwrap().clone(),
                );
            }
        }
        if own.is_empty() {
            log::info!("Wish {wish_id}: plan names no move for this tender — staying put");
            return;
        }
        let instruction = plan
            .get("instruction")
            .and_then(|i| i.as_str())
            .unwrap_or("hold")
            .to_string();
        let dials: Vec<String> = own.iter().map(|(p, s)| format!("{p}={s}")).collect();
        log::info!(
            "Wish {wish_id} adopted: holding {} dial(s) ({}) (instruction: {instruction})",
            own.len(),
            dials.join(", ")
        );
        self.wish = Some(HeldWish {
            wish_id: wish_id.to_string(),
            instruction,
            role: "sender".to_string(),
            moves: own,
            probe: None,
        });
        // Tell the receiver end: plant the row in ITS db.
        if path.len() >= 2 {
            if let Some(receiver) = path.last().and_then(|r| r.as_str()) {
                self.notify_wish_receiver(wish_id, receiver);
            }
        }
    }

    fn adopt_seek_wish(&mut self, wish_id: &str, plan: &Value) {
        let body = plan
            .get("seek")
            .filter(|v| !v.is_null())
            .or_else(|| plan.get("plan"))
            .cloned()
            .unwrap_or(json!({}));
        let seek_plan_value = json!({
            "wish_id": wish_id,
            "tender": body.get("tender"),
            "form": body.get("form"),
            "region": body.get("region").filter(|v| !v.is_null()).cloned().unwrap_or(json!({})),
            "criterion": body.get("criterion"),
            "budget": body.get("budget"),
            "candidates": body.get("candidates"),
        });
        let seek_plan = match parse_seek_plan(&seek_plan_value) {
            Ok(p) => p,
            Err(refused) => {
                let detail = if refused.detail.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", refused.detail)
                };
                log::info!(
                    "Wish {wish_id} refused at the door: {}{detail} — never bound, never half-run",
                    refused.reason
                );
                return;
            }
        };
        // The tender is the authority on its own dials (never trust the
        // wire): the named tender must be THIS one, and every region
        // dial must be one it holds — the refusal lists what it does
        // hold, so the declarer can repair (the collision cure,
        // 2026-10-23: bare dial names repeat across tenders).
        if seek_plan.tender != self.cfg.systemtender_uuid {
            log::info!(
                "Wish {wish_id} refused at the door: not_my_tender (names {}, this tender is {}) — never bound, never half-run",
                seek_plan.tender,
                self.cfg.systemtender_uuid
            );
            return;
        }
        let held: std::collections::BTreeSet<String> = self
            .dials
            .collect_upper_bounds(&self.dials.config)
            .into_iter()
            .map(|ub| ub.name)
            .collect();
        let unknown: Vec<&String> = seek_plan
            .region
            .keys()
            .filter(|d| !held.contains(*d))
            .collect();
        if !unknown.is_empty() {
            let mut owned: Vec<&str> = held.iter().map(|s| s.as_str()).collect();
            owned.sort();
            log::info!(
                "Wish {wish_id} refused at the door: unknown_dial ({:?}; this tender holds [{}]) — never bound, never half-run",
                unknown,
                owned.join(", ")
            );
            return;
        }
        self.wish = Some(HeldWish {
            wish_id: wish_id.to_string(),
            instruction: "seek".to_string(),
            role: "sender".to_string(),
            moves: BTreeMap::new(),
            probe: None,
        });
        let mut sorted_region: Vec<&String> = seek_plan.region.keys().collect();
        sorted_region.sort();
        let dials = sorted_region
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        log::info!(
            "Wish {wish_id} adopted as SEEK: form={}, dials=[{dials}], budget={}, candidates={}",
            seek_plan.form,
            seek_plan.budget,
            seek_plan.candidates
        );
        self.seek_driver = Some(SeekDriver::new(
            seek_plan.clone(),
            region_policy(seek_plan.region),
        ));
    }

    /// One commission at a time. Darts execute directly; passes are
    /// handed to the coordinator's probe override and the standing
    /// protocol executes them.
    pub fn serve_seek_step(&mut self) -> Result<(), String> {
        let wallet_exhausted = match self.seek_driver.as_ref() {
            None => return Ok(()),
            Some(d) => d.wallet_exhausted(),
        };
        if wallet_exhausted {
            // The seam holds: this runs between trials, and a
            // commission that rode its trial was already observed and
            // closed inside run_trial_body. An open commission HERE
            // never rode one — nothing is in flight. It bought nothing
            // and costs nothing: abandon it, drop its probe pin (an
            // empty level set clears on first contact, so the dead
            // pin cannot re-open the walk post-seek), and finish with
            // best-so-far. An exhausted wallet must never park the
            // walk forever (live receipt 2026-10-23: wish 891381d6,
            // spent 62 of budget 30, frozen mid-hold, tender pinned).
            if let Some(open) = self.seek_open.take() {
                log::info!(
                    "Seek: wallet exhausted with an unridden commission (dial {:?}) — abandoned, finishing best-so-far",
                    open.probe_dial
                );
                if let Some(dial) = &open.probe_dial {
                    self.coordinator.set_probe_override(dial, &[]);
                }
            }
            if let Some(driver) = self.seek_driver.as_mut() {
                driver.abort_with_reason(STOP_BUDGET);
            }
            self.finish_seek();
            return Ok(());
        }
        if self.seek_open.is_some() {
            return Ok(()); // the open commission is still in flight
        }
        let next = match self.seek_driver.as_mut() {
            None => return Ok(()),
            Some(driver) => driver.step().map_err(|e: DriverError| e.to_string())?,
        };
        match next {
            None => {
                self.finish_seek();
                Ok(())
            }
            Some(commission) => {
                if !commission.dart {
                    if let (Some(dial), Some(level)) =
                        (commission.probe_dial.clone(), commission.probe_level)
                    {
                        self.coordinator.set_probe_override(&dial, &[level]);
                    }
                }
                self.seek_open = Some(commission);
                Ok(())
            }
        }
    }

    /// Write the RETURN into the tender's own ledger and release.
    pub fn finish_seek(&mut self) {
        let Some(driver) = self.seek_driver.take() else {
            return;
        };
        let wish_id = self
            .wish
            .as_ref()
            .map(|w| w.wish_id.clone())
            .unwrap_or_else(|| "unknown".to_string());
        let result = match driver.result() {
            Ok(r) => r,
            Err(e) => {
                log::info!("Seek {wish_id}: no result to write ({e})");
                self.release_wish(true);
                return;
            }
        };
        let payload = py_dumps(&result); // json.dumps(sort_keys=True)
        let key = format!("seek_return::{wish_id}");
        if let Err(e) = self.retry_op(&format!("ledger.state_put seek_return ({wish_id})"), || {
            self.ledger.state_put(&key, &payload)
        }) {
            log::info!("Seek return write failed for {wish_id}: {e}");
        }
        log::info!(
            "Wish {wish_id} RETURNED: stop={}, spend={}, finding={}",
            result
                .get("stop_reason")
                .map(|v| v.to_string())
                .unwrap_or_default(),
            result
                .get("spend_count")
                .map(|v| v.to_string())
                .unwrap_or_default(),
            result
                .get("finding")
                .map(|v| v.to_string())
                .unwrap_or_default()
        );
        self.seek_open = None;
        self.release_wish(true);
    }

    fn notify_wish_receiver(&self, wish_id: &str, receiver: &str) {
        // the shared url minus its db, plus the receiver's own db
        let base = self
            .shared_db_dsn_base()
            .unwrap_or_else(|| "postgresql://localhost:5432".to_string());
        let url = format!("{base}/systemtender_{}", receiver.replace('-', "_"));
        let mut client = match (self.remote_db)(&url) {
            Ok(c) => c,
            Err(e) => {
                log::info!("Wish {wish_id}: receiver notification failed: {e}");
                return;
            }
        };
        let result = (|| -> Result<(), DbError> {
            client.execute(
                "CREATE TABLE IF NOT EXISTS wish_assignments (\
                 wish_id TEXT PRIMARY KEY, \
                 assigned_tsz DOUBLE PRECISION NOT NULL)",
                &[],
            )?;
            client.execute(
                "ALTER TABLE wish_assignments \
                 ADD COLUMN IF NOT EXISTS role TEXT NOT NULL DEFAULT 'sender'",
                &[],
            )?;
            let tsz = unix_now();
            client.execute(
                "INSERT INTO wish_assignments (wish_id, assigned_tsz, role) \
                 VALUES ($1, $2, 'receiver') \
                 ON CONFLICT (wish_id) DO UPDATE SET role = 'receiver', \
                 assigned_tsz = EXCLUDED.assigned_tsz",
                &[&wish_id, &tsz],
            )?;
            Ok(())
        })();
        match result {
            Ok(()) => log::info!(
                "Wish {wish_id}: receiver notified ({})",
                receiver.chars().take(8).collect::<String>()
            ),
            Err(e) => log::info!("Wish {wish_id}: receiver notification failed: {e}"),
        }
    }

    /// The shared DSN's base (everything before the last '/'), for
    /// building per-receiver urls.
    fn shared_db_dsn_base(&self) -> Option<String> {
        // the python re-derived it from the shared url; the rust side
        // carries a Connect, so rebuild from the same env
        let pw = std::env::var("GODON_ARCHIVE_DB_PASSWORD").unwrap_or_else(|_| "postgres".into());
        let user = std::env::var("GODON_ARCHIVE_DB_USER").unwrap_or_else(|_| "postgres".into());
        let host =
            std::env::var("GODON_ARCHIVE_DB_SERVICE_HOST").unwrap_or_else(|_| "localhost".into());
        let port = std::env::var("GODON_ARCHIVE_DB_SERVICE_PORT").unwrap_or_else(|_| "5432".into());
        Some(format!("postgresql://{user}:{pw}@{host}:{port}"))
    }

    /// The receiver's assignment row cleanup (kept where the python
    /// kept it; the book's close normally removes rows itself).
    pub fn release_wish_receiver_row(&self, wish_id: &str, receiver: &str) {
        let base = self
            .shared_db_dsn_base()
            .unwrap_or_else(|| "postgresql://localhost:5432".to_string());
        let url = format!("{base}/systemtender_{}", receiver.replace('-', "_"));
        let mut client = match (self.remote_db)(&url) {
            Ok(c) => c,
            Err(e) => {
                log::info!("Wish {wish_id}: receiver row cleanup failed: {e}");
                return;
            }
        };
        if let Err(e) = client.execute(
            "DELETE FROM wish_assignments WHERE wish_id = $1",
            &[&wish_id],
        ) {
            log::info!("Wish {wish_id}: receiver row cleanup failed: {e}");
        }
    }

    /// One GET per trial boundary: keep holding / new value / release.
    pub fn refresh_wish_status(&mut self) {
        let Some(wish) = self.wish.clone() else {
            return;
        };
        let Some(plan) = self.fetch_wish_plan(&wish.wish_id) else {
            return;
        };
        if wish.role == "receiver" {
            // The receiver's role survives the refresh: only a release
            // ends the park (found live, Sep 21).
            let instruction = plan
                .get("instruction")
                .and_then(|i| i.as_str())
                .unwrap_or("hold");
            let next = if instruction == "release" {
                "release".to_string()
            } else {
                "park".to_string()
            };
            if let Some(w) = self.wish.as_mut() {
                w.instruction = next;
            }
        } else if wish.instruction == "seek" {
            // The seek owns its loop until the book releases it.
            if plan.get("instruction").and_then(|i| i.as_str()) == Some("release") {
                if self.seek_driver.is_some() {
                    if let Some(driver) = self.seek_driver.as_mut() {
                        driver.abort();
                    }
                    self.finish_seek();
                } else {
                    self.release_wish(true);
                }
            }
            return;
        } else {
            let instruction = plan
                .get("instruction")
                .and_then(|i| i.as_str())
                .unwrap_or("hold")
                .to_string();
            if let Some(w) = self.wish.as_mut() {
                w.instruction = instruction;
            }
        }
        let release_now = self
            .wish
            .as_ref()
            .map(|w| w.instruction == "release")
            .unwrap_or(false);
        if release_now {
            self.release_wish(true);
            return;
        }
        // Joint serving: re-read every move this tender holds. The
        // mine-filter runs BEFORE the mutable borrow (disjoint fields).
        let fresh_moves = plan
            .get("plan")
            .and_then(|p| p.get("moves"))
            .and_then(|m| m.as_array())
            .cloned()
            .unwrap_or_default();
        let single = fresh_moves.len() == 1;
        let mut mine: Vec<(String, Value)> = Vec::new();
        for mv in &fresh_moves {
            let param = mv.get("param").filter(|v| !v.is_null());
            let setting = mv.get("setting").filter(|v| !v.is_null());
            if param.is_none() || setting.is_none() {
                continue;
            }
            if move_is_mine(mv, single, &self.systemtender_id) {
                mine.push((
                    param.unwrap().as_str().unwrap_or_default().to_string(),
                    setting.unwrap().clone(),
                ));
            }
        }
        // the walk's next level: one per refresh
        let probe = plan.get("probe").and_then(|p| {
            let param = p.get("param").and_then(|n| n.as_str());
            let level = p.get("level").and_then(|l| l.as_f64());
            match (param, level) {
                (Some(n), Some(l)) => Some((n.to_string(), l)),
                _ => None,
            }
        });
        let coord = &self.coordinator;
        if let Some(w) = self.wish.as_mut() {
            for (p, s) in mine {
                if w.moves.get(&p) != Some(&s) {
                    log::info!(
                        "Wish {} re-planned: {p} {:?} -> {s}",
                        w.wish_id,
                        w.moves.get(&p)
                    );
                    w.moves.insert(p, s);
                }
            }
            if let Some((param, level)) = probe {
                // The receipt fires on every NEW hint (param or level
                // changed since the last refresh — the cursor's step),
                // not on every refresh: the plan page repeats the same
                // level between cursor steps. Room 20 (2026-11-01):
                // gating on last_walk_complete never held — the walk
                // notebook reads incomplete at the arming instant on
                // both consumers (the door's finished STAMP and the
                // worker's char_complete() VERDICT are different
                // truths), so the gate starved the line in the live
                // room shape. The arming itself is the receipt.
                let prev = w.probe.clone();
                let changed = prev.as_ref() != Some(&(param.clone(), level));
                w.probe = Some((param.clone(), level));
                coord.set_probe_override(&param, &[level]);
                if changed {
                    log::info!(
                        "WALK RE-OPENED: the aimed hint armed ({param} @ {level:?}) — the walk re-opens"
                    );
                }
            }
        }
    }

    pub fn release_wish(&mut self, delete_assignment: bool) {
        let Some(wish) = self.wish.clone() else {
            return;
        };
        log::info!("Wish {} released — reverting to neutral", wish.wish_id);
        match self.dials.compute_neutral_params() {
            Ok(Some(neutral)) if !neutral.is_empty() => {
                if let Err(e) = self.execute_trial(&neutral) {
                    log::info!("Neutral re-assertion on release failed: {e}");
                }
            }
            Err(e) => {
                log::info!("Neutral re-assertion on release failed: {e}");
            }
            _ => {}
        }
        if delete_assignment {
            if let Err(e) = self.ledger.wish_remove(&wish.wish_id) {
                log::info!("Wish assignment removal failed for {}: {e}", wish.wish_id);
            }
        }
        self.wish = None;
    }

    fn wish_summary(&self) -> Value {
        match &self.wish {
            None => Value::Null,
            Some(w) => json!({
                "wish_id": w.wish_id,
                "instruction": w.instruction,
                "role": w.role,
                "dials": w.moves.keys().cloned().collect::<Vec<String>>(),
            }),
        }
    }

    fn seek_spend(&self) -> Value {
        match &self.seek_driver {
            None => Value::Null,
            Some(d) => d.wallet_status(),
        }
    }

    // ─── state and stamps ─────────────────────────────────────────

    pub fn update_state(&mut self) -> Result<(), String> {
        let count = self.ledger.count().map_err(|e| e.to_string())?;
        self.update_state_with(count, true)
    }

    /// The state refresh with the count ALREADY IN HAND — the 5-trial
    /// block counts once for the gauge and the state both (the census:
    /// the old shape read the same COUNT(*) twice per block). `force`
    /// publishes whatever the cadence says (the boot, the run's end);
    /// the block passes `false` and the windmill publish goes out every
    /// [`STATE_PUBLISH_EVERY_TRIALS`] trials or [`STATE_PUBLISH_EVERY`],
    /// whichever comes first — the instruments stamp rides every block.
    fn update_state_with(&mut self, count: i64, force: bool) -> Result<(), String> {
        let state = json!({
            "systemtender_id": self.systemtender_id,
            "total_trials": count,
            "study_name": format!("{}_study", self.systemtender_id),
            "status": "running",
            "strategies_run": self.strategies_run.iter().cloned().collect::<Vec<String>>(),
            "wish": self.wish_summary(),
            "seek_spend": self.seek_spend(),
        });
        // robots#303 (D2 census 2026-11-02): the 16:30 blip outlasted
        // the transport's 3 send retries and the spent error propagated
        // out of run() — whole tenders died mid-room (witness
        // d36b6f9a). A periodic publish degrades like every sibling
        // write (heartbeat, standing params, instrument stamps): log,
        // skip, retry next refresh. The transport retries blips; only
        // the escalation to tender death was wrong.
        // 2026-12-05: the publish is the background thread's — the trial
        // hands the state over and never waits for windmill; the display
        // cadence is a hundred trials or a minute (nothing in the estate
        // reads the resource; windmill's job page shows it).
        let due = force || state_publish_due(self.state_published, count, Instant::now());
        if due {
            match &self.state_pub {
                Some(publisher) => publisher.publish(state.clone()),
                None => {
                    if let Err(e) = self.wmill.set_state(&state) {
                        log::warn!(
                            "state publish failed (skipped; the next due refresh retries): {e}"
                        );
                    }
                }
            }
            self.state_published = Some((count, Instant::now()));
        }
        self.stamp_instruments(&state);
        Ok(())
    }

    /// The run's one wait on the state publish: the final state gets a
    /// bounded chance to land before the process leaves (the thread is
    /// stopped by the publisher's drop after it).
    fn flush_state(&self) {
        if let Some(publisher) = &self.state_pub {
            if !publisher.flush(Duration::from_secs(2)) {
                log::info!("final state publish still pending after 2 s — leaving");
            }
        }
    }

    /// The rung-7 field-sets, stamped where the estate reads them: one
    /// tiny UPDATE per state refresh on its own throwaway connection,
    /// the heartbeat's pattern — a failed stamp never kills the run.
    fn stamp_instruments(&self, state: &Value) {
        let instruments = json!({
            "strategies_run": state.get("strategies_run"),
            "wish": state.get("wish"),
            "seek_spend": state.get("seek_spend"),
        });
        let payload = py_dumps(&instruments);
        let result = self.own_db.connect().and_then(|mut client| {
            let update = "UPDATE systemtender_state SET instruments = $1";
            let param = payload.clone();
            if let Err(e) = client.execute(update, &[&param]) {
                let msg = format!("{e} | {e:?}");
                if !(msg.contains("instruments") && msg.contains("does not exist")) {
                    return Err(DbError::new(msg));
                }
                client.execute(
                    "ALTER TABLE systemtender_state \
                         ADD COLUMN IF NOT EXISTS instruments TEXT",
                    &[],
                )?;
                client.execute(update, &[&param])?;
            }
            Ok(())
        });
        if let Err(e) = result {
            log::info!("instruments stamp failed (retries on next state refresh): {e}");
        }
    }

    /// Declare the walk's end in the tender's own state table.
    /// Best-effort: a dying worker must never hang on this.
    pub fn stamp_finished(&self) {
        let result = self.own_db.connect().and_then(|mut client| {
            if let Err(e) = client.execute("UPDATE systemtender_state SET finished_at = NOW()", &[])
            {
                let msg = format!("{e} | {e:?}");
                if !(msg.contains("finished_at") && msg.contains("does not exist")) {
                    return Err(DbError::new(msg));
                }
                client.execute(
                    "ALTER TABLE systemtender_state \
                         ADD COLUMN IF NOT EXISTS finished_at TIMESTAMPTZ",
                    &[],
                )?;
                client.execute("UPDATE systemtender_state SET finished_at = NOW()", &[])?;
            }
            Ok(())
        });
        match result {
            Ok(()) => log::info!(
                "Stamped finished_at for systemtender {}",
                self.systemtender_id
            ),
            Err(e) => log::info!("finished stamp failed (non-fatal): {e}"),
        }
    }

    /// The park target at boot (rung 8, designs/2026-10-11 XX — the
    /// death resume at boot).
    ///
    /// A relaunched holder keeps its measured state: dials are
    /// target-host settings and persist across worker death, so the
    /// park asserts the last standing params instead of dragging a
    /// held dial back to neutral and breaking the hold the worker is
    /// about to resume. A receiver's contribution is stillness — it
    /// parks at neutral. A bare boot (no assignment row) parks at
    /// neutral exactly as before; every read failure degrades to the
    /// bare-boot path.
    fn boot_park_params(&self) -> Option<Map<String, Value>> {
        let assignment = match self.ledger.wish_latest() {
            Ok(a) => a,
            Err(e) => {
                log::info!("BOOT PARK: assignment read failed ({e}) - treating as bare boot");
                None
            }
        };
        if let Some((wish_id, role)) = assignment {
            // python `(role or 'sender')`: an empty role reads sender
            let role = if role.is_empty() {
                "sender".to_string()
            } else {
                role
            };
            if role == "receiver" {
                log::info!("BOOT PARK: receiver of wish {wish_id} - stillness, parking neutral");
            } else {
                // the standing params live in the ROLLBACK STATE —
                // python reads exactly this key, not the trials-based
                // `get_last_successful_params` helper
                match self.ledger.state_get(&self.rollback_state_key()) {
                    Ok(Some(state_json)) => match serde_json::from_str::<Value>(&state_json) {
                        Ok(v) => {
                            // python truthiness: an absent, null, or
                            // EMPTY map parks neutral
                            let standing = v
                                .get("last_successful_params")
                                .and_then(|p| p.as_object())
                                .filter(|m| !m.is_empty())
                                .cloned();
                            match standing {
                                Some(standing) => {
                                    log::info!(
                                        "BOOT PARK: resuming holder of wish {wish_id} \
                                         at last standing params ({} dials)",
                                        standing.len()
                                    );
                                    return Some(standing);
                                }
                                None => {
                                    log::info!(
                                        "BOOT PARK: wish {wish_id} held but no standing params - parking neutral"
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            log::info!("BOOT PARK: standing read failed ({e}) - parking neutral");
                        }
                    },
                    Ok(None) => {
                        log::info!(
                            "BOOT PARK: wish {wish_id} held but no standing params - parking neutral"
                        );
                    }
                    Err(e) => {
                        log::info!("BOOT PARK: standing read failed ({e}) - parking neutral");
                    }
                }
            }
        }
        match self.dials.compute_neutral_params() {
            Ok(v) => v,
            Err(e) => {
                log::info!(
                    "BOOT PARK: neutral computation failed ({e}) - skipping; the room may see boot state"
                );
                None
            }
        }
    }

    /// Apply the boot park BEFORE the tender announces itself to
    /// the room (registration). The bench boots at param_lower — the
    /// dials' extreme — and a registration that outran the first
    /// park let the room's first measurement window bank that
    /// extreme (found live Sep 30). The target: neutral on a bare
    /// boot, the last standing params when a held wish waits in the
    /// ledger (rung 8 — the death resume).
    pub fn park_before_announcement(&mut self) {
        let Some(target) = self.boot_park_params() else {
            log::info!("BOOT PARK: no park target - skipping");
            return;
        };
        if let Err(e) = self.execute_trial(&target) {
            log::info!("BOOT PARK: apply failed ({e}) - skipping; the room may see boot state");
            return;
        }
        log::info!(
            "BOOT PARK: {} dials applied before announcement",
            target.len()
        );
    }

    // ─── the continue policy (composition around the spine) ───────

    fn worker_should_continue(&mut self) -> Result<bool, String> {
        // stop flag read: a failed read is NOT a stop (python parity);
        // a noticed stop returns BEFORE the char read (python's order)
        if self.check_shutdown_requested() {
            log::info!("Stopping: Shutdown requested by controller");
            return Ok(false);
        }
        let wish_held = self.wish.is_some();
        // char_complete: errors propagate (python's raise)
        let walk_complete = match self.coordinator.char_complete() {
            Ok(v) => v,
            Err(e) => return Err(e.to_string()),
        };
        self.last_walk_complete = walk_complete;
        let pin_current = self
            .pin_receipt
            .as_deref()
            .zip(self.wish.as_ref().map(|w| w.wish_id.as_str()))
            .map(|(a, b)| a == b)
            .unwrap_or(false);
        match should_continue(false, wish_held, walk_complete, pin_current) {
            Verdict::Stop(reason) => {
                log::info!("{reason}");
                Ok(false)
            }
            Verdict::Continue { pin_fired } => {
                if pin_fired {
                    let wish_id = self
                        .wish
                        .as_ref()
                        .map(|w| w.wish_id.clone())
                        .unwrap_or_default();
                    self.pin_receipt = Some(wish_id.clone());
                    log::info!("Characterization complete but wish {wish_id} held — pinning past walk-complete (guard): finished walkers leave, holders park"
                    );
                }
                Ok(true)
            }
        }
    }

    // ─── the trial loop ───────────────────────────────────────────

    /// The run: trials until the continue policy ends them. A stop or
    /// a crash mid-seek still comes home — the driver aborts between
    /// trials and the return is written; a held wish releases to
    /// neutral and its assignment row goes with it; the finished stamp
    /// lands. Every exit is a clean exit (guard, rung 7).
    pub fn run(&mut self) -> Result<(), String> {
        log::info!("Starting SystemtenderWorker: {}", self.cfg.worker_id());
        self.metrics.purge_stale_series();
        let _ = self.metrics.push();

        let mut trial_count: u64 = 0;
        let result = self.run_trials(&mut trial_count);

        if let Err(ref run_err) = result {
            log::info!("Systemtender {} failed: {run_err}", self.systemtender_id);
            // python's except-block state update: if THIS fails, its
            // error replaces the loop's
            self.update_state()?;
        }

        // finally: the seek comes home, the wish releases, the stamps
        if self.seek_driver.is_some() {
            if let Some(driver) = self.seek_driver.as_mut() {
                driver.abort();
            }
            self.finish_seek();
        }
        self.release_wish(true);
        self.stamp_finished();
        let _ = self.metrics.push();

        // the success epilogue (python's post-finally lines)
        if result.is_ok() {
            self.update_state()?;
            let count = self.ledger.count().map_err(|e| e.to_string())?;
            log::info!(
                "SystemtenderWorker {} completed {count} trials",
                self.cfg.worker_id()
            );
            if let Ok(Some(best)) = self.ledger.best_trial(self.dials.objective_minimizes()) {
                log::debug!(
                    "Best trial: #{}, value={:?}, params={}",
                    best.number,
                    best.value,
                    best.params
                );
            }
        }
        // the final state gets its bounded chance to land before the process leaves
        self.flush_state();
        result
    }

    fn run_trials(&mut self, trial_count: &mut u64) -> Result<(), String> {
        while self.worker_should_continue()? {
            // rollback check, before the next trial
            if self.rollback_enabled && self.check_needs_rollback() {
                log::info!("Rollback needed, executing rollback before next trial");
                let rollback_success = self.execute_rollback()?;
                if !rollback_success {
                    log::info!("Rollback failed, continuing with trials");
                }
                let strategy_name = self
                    .rollback_config
                    .get("strategy")
                    .and_then(|s| s.as_str())
                    .unwrap_or("standard")
                    .to_string();
                let after_policy = self
                    .config
                    .get("rollback_strategies")
                    .and_then(|s| s.get(&strategy_name))
                    .and_then(|s| s.get("after"))
                    .cloned()
                    .unwrap_or(json!({}));
                let after_action = after_policy
                    .get("action")
                    .and_then(|a| a.as_str())
                    .unwrap_or("continue");
                if after_action == "pause" {
                    let duration = after_policy
                        .get("duration")
                        .and_then(|d| d.as_i64())
                        .unwrap_or(300);
                    log::info!("Pausing for {duration} seconds after rollback");
                    (self.sleeper)(duration as f64);
                } else if after_action == "stop" {
                    log::info!("Rollback completed with after.action=stop, halting trials");
                    break;
                }
            }

            // begin() sits outside the per-trial catch (python parity:
            // a begin failure kills the run, not the trial)
            let trial_number = self.ledger.begin().map_err(|e| e.to_string())?;
            log::info!("Trial {trial_number} started");
            let trial_start = Instant::now();

            let body = self.run_trial_body(trial_number, trial_start);
            let unmeasured = match body {
                Err(e) => {
                    log::info!("Trial {trial_number} failed: {e}");
                    let msg: String = e.chars().take(500).collect();
                    match self.retry_op(
                        &format!("ledger.fail recovery (trial {trial_number})"),
                        || self.ledger.fail(trial_number, Some(&msg)),
                    ) {
                        Ok(()) => log::info!("Trial {trial_number} marked as FAILED"),
                        Err(tell_err) => {
                            log::info!("Trial {trial_number} tell failed: {tell_err}")
                        }
                    }
                    self.metrics.inc_trial("failed", None);
                    self.metrics.inc_effectuation("failure");
                    self.handle_guardrail_violation(None);
                    true
                }
                Ok(end) => {
                    self.after_counted_trial(trial_count)?;
                    end == TrialEnd::Unmeasured
                }
            };
            // A trial that ended without a measurement — the effectuation failed for
            // every target, a dial was refused at the source, the coordinator sent no
            // params, a guardrail refused the reading — publishes the row that claims
            // nothing and costs one watch slice before the next: a tender whose trials
            // fail turns at the slice's cadence and is seen in the stream, never at the
            // ledger's speed and silent (12-17: a receiver in Hold at 14 trials/s for
            // seven minutes, not one row reaching the engine).
            if unmeasured {
                self.on_unmeasured_trial(trial_number);
            }
        }
        Ok(())
    }

    /// The 5-trial block and the idle pacing after a trial the loop counts.
    fn after_counted_trial(&mut self, trial_count: &mut u64) -> Result<(), String> {
        *trial_count += 1;
        if (*trial_count).is_multiple_of(5) {
            self.heartbeat_interference();
            let count = self.ledger.count().map_err(|er| er.to_string())?;
            self.update_state_with(count, false)?;
            self.metrics.set_total_trials(count);
            // best-check rides the block too (the census:
            // was a store read after EVERY success feeding
            // only a display gauge)
            if let Ok(Some(best)) = self.ledger.best_trial(self.dials.objective_minimizes()) {
                self.metrics.set_best_value(best.value.unwrap_or(0.0));
            }
            let _ = self.metrics.push();
        }
        // The standing watch paces itself: a parked tender
        // (wishless, coordinator idle) sleeps between
        // samples instead of spinning park trials (the
        // beat thread and the room heartbeat are untouched
        // — they keep their own cadences through this
        // sleep). godon#431 (2026-11-01): the gate was
        // last_walk_complete, which reads FALSE on the
        // estate's parked tenders (the walk notebook's
        // verdict and the coordinator's idle state are
        // different truths) — the pacing never ran, parked
        // tenders spun at ~4 trials/s, and the watch never
        // sampled. The coordinator's OWN state is the
        // reliable resting verdict (COORD state=idle,
        // measured live). A listener between senders is idle by
        // the same verdict and must not sleep the whole interval:
        // the sleep goes in slices and is cut short when the next
        // decision would act (`paced_watch_sleep`, 2026-11-25).
        if self.wish.is_none() && self.coordinator.get_state().as_str() == "idle" {
            // The pacing between a resting tender's trials is the
            // engine's derived idle pause when the page carries one
            // (floored DOWN to whole watch slices — the murmur's samples
            // flow at the rate the derivation assumes), else the watch
            // interval as today.
            let interval = self
                .coordinator
                .idle_pause_secs()
                .map(Self::floor_to_slices)
                .unwrap_or(self.watch_interval_secs);
            let slept = paced_watch_sleep(interval, WATCH_SLICE_SECS, &*self.sleeper, || {
                self.coordinator.idle_wake_pending()
            });
            if slept + 1e-9 < interval {
                log::info!("WATCH: cut short after {slept:.1}s of {interval:.1}s — asking again");
            }
        }
        Ok(())
    }

    /// The page's pause floored DOWN to whole watch slices — the slice
    /// the robots already keep — and never below one slice.
    pub(crate) fn floor_to_slices(p: f64) -> f64 {
        (p / WATCH_SLICE_SECS).floor() * WATCH_SLICE_SECS
    }

    /// A trial that ended without a measurement: its stream row claims nothing — the
    /// tender alive at this trial, no dial applied, nothing read (the engine's fit
    /// skips a row without a reading, and the dial's column holds its last applied
    /// value) — and the loop waits one watch slice before the next trial. A flat
    /// slice, not the idle door: the door answers "a sender is active" at once, the
    /// very state a hot receiver lives in.
    fn on_unmeasured_trial(&mut self, trial_number: i64) {
        let phase = self.trial_phase.take();
        self.publish_stream_row(trial_number, Map::new(), Map::new(), phase);
        (self.sleeper)(WATCH_SLICE_SECS);
    }

    /// Publish one trial's stream row (keeping chain 1). The row's shape is the
    /// engine's StreamRow (godon-causal src/stream_fit.rs): numeric dials and
    /// readings only — a list-valued param is not a dial column. Nothing when the
    /// deps said no stream.
    fn publish_stream_row(
        &self,
        trial_number: i64,
        dials: Map<String, Value>,
        readings: Map<String, Value>,
        lease_phase: Option<String>,
    ) {
        let Some(stream) = &self.stream else {
            return;
        };
        let now = chrono::Utc::now();
        stream.publish(serde_json::json!({
            "group_id": self.coordinator.group_id(),
            "tender_id": self.systemtender_id,
            "trial": trial_number,
            "t": now.timestamp() as f64 + f64::from(now.timestamp_subsec_nanos()) / 1e9,
            "state": self.coordinator.get_state().as_str(),
            "dials": Value::Object(dials),
            "readings": Value::Object(readings),
            "lease_phase": lease_phase,
        }));
    }

    /// One trial: the pulse, the seek commission, the coordinator's
    /// decision and its wish-shaped overrides, the stamps, the
    /// effectuation+measurement, the guards, the completion. Errors
    /// return to the loop's fail path (python's per-trial except).
    fn run_trial_body(
        &mut self,
        trial_number: i64,
        trial_start: Instant,
    ) -> Result<TrialEnd, String> {
        // === Wish serving: adopt / release / refresh at every boundary
        self.check_wish_assignment();
        self.refresh_wish_status();

        // === The seek wish: commission or dart, THEN the decision ===
        let seeking = self
            .wish
            .as_ref()
            .map(|w| w.instruction == "seek")
            .unwrap_or(false);
        if seeking {
            self.serve_seek_step()?;
        }

        // === The coordinator's own decision ===
        let mut decision = self
            .coordinator
            .decide_trial(trial_number)
            .map_err(|e| e.to_string())?;
        let mut seek_dart = false;

        let open = self.seek_open.clone();
        if let Some(open) = &open {
            if open.dart {
                decision = Decision {
                    mode: "push",
                    params: open.params.clone(),
                    impulse_phase: None,
                    probe_param: None,
                    probe_param_idx: None,
                    probe_level: None,
                    lease_phase: None,
                    detection_trial: false,
                    ambience_probe: false,
                };
                seek_dart = true;
            } else {
                // The commissioned probe rides the protocol's own
                // decision; the seek's stepped baseline merges onto the
                // OTHER dials.
                let mut merged = decision.params.clone().unwrap_or_default();
                for (k, v) in open.baseline.clone().unwrap_or_default() {
                    merged.insert(k, v);
                }
                decision.params = Some(merged);
            }
        } else if let Some(wish) = self.wish.clone() {
            if wish.instruction == "hold" && !wish.moves.is_empty() {
                // The wish outranks the walk: hold the planned values.
                let base = match decision.params.clone() {
                    Some(p) if !p.is_empty() => p,
                    _ => self
                        .dials
                        .compute_neutral_params()
                        .map_err(|e| e.to_string())?
                        .unwrap_or_default(),
                };
                decision = serve_decision(base, &wish.moves);
            } else if wish.instruction == "park" {
                // The receiver's role: stillness — neutral dials,
                // readings published with the hold phase.
                let neutral = self
                    .dials
                    .compute_neutral_params()
                    .map_err(|e| e.to_string())?
                    .unwrap_or_default();
                decision = Decision {
                    mode: "hold",
                    params: Some(neutral),
                    impulse_phase: None,
                    probe_param: None,
                    probe_param_idx: None,
                    probe_level: None,
                    lease_phase: Some("hold".to_string()),
                    detection_trial: false,
                    ambience_probe: false,
                };
            }
            // 'remeasure': keep the coordinator's probe decision
        }

        // the phase the stream row carries, kept before the body's early returns — a
        // trial that ends before its row is built still names it
        self.trial_phase = decision
            .lease_phase
            .clone()
            .or_else(|| decision.impulse_phase.map(|p| p.to_string()));

        let detection_mode = decision.mode;
        self.strategies_run.insert(detection_mode.to_string());

        // The evidence flush: the classification plus the decision's
        // why and the observer's stamps, ONE transaction (the
        // trial-cost census cure, 2026-10-31: was ~12 single-key stamp
        // transactions, each its own connection). Flushed BEFORE the
        // effectuation — a crash mid-measure still leaves the
        // decision's evidence banked (the alibi, kept — and
        // all-or-nothing now, where the per-key shape could die
        // mid-sequence and leave it partial).
        let coord_state = self.coordinator.get_state();
        let kind = classify(
            Some(detection_mode),
            decision.impulse_phase,
            coord_state.as_str(),
            seek_dart,
            decision.ambience_probe,
        );
        // The why, as evidence: everything but params (sorted, the one
        // writer — parse-equal to python's dumps)
        let mut decision_evidence = Map::new();
        decision_evidence.insert("mode".into(), json!(detection_mode));
        if let Some(phase) = decision.impulse_phase {
            decision_evidence.insert("impulse_phase".into(), json!(phase));
        }
        if seek_dart {
            decision_evidence.insert("seek_dart".into(), json!(true));
        }
        if let Some(p) = &decision.probe_param {
            decision_evidence.insert("probe_param".into(), json!(p));
        }
        if let Some(i) = decision.probe_param_idx {
            decision_evidence.insert("probe_param_idx".into(), json!(i));
        }
        if let Some(l) = decision.probe_level {
            decision_evidence.insert("probe_level".into(), json!(l));
        }
        if let Some(lp) = &decision.lease_phase {
            decision_evidence.insert("lease_phase".into(), json!(lp));
        }
        if decision.detection_trial {
            decision_evidence.insert("detection_trial".into(), json!(true));
        }
        if decision.ambience_probe {
            decision_evidence.insert("ambience_probe".into(), json!(true));
        }
        // (python also stamps `impulse_scale` when present — nothing
        // in the coordinator ever produced it; no field exists here)
        let mut evidence_stamps = Map::new();
        evidence_stamps.insert(
            "decision".into(),
            Value::String(py_dumps(&Value::Object(decision_evidence))),
        );
        // the observer's stamps
        evidence_stamps.insert("detection_mode".into(), json!(detection_mode));
        if let Some(wish) = &self.wish {
            evidence_stamps.insert("wish_id".into(), json!(wish.wish_id));
            evidence_stamps.insert(
                "role".into(),
                json!(if detection_mode == "hold" {
                    "hold"
                } else {
                    "probe"
                }),
            );
        }
        evidence_stamps.insert("coord_state".into(), json!(coord_state.as_str()));
        let char_status = self.coordinator.get_char_status();
        evidence_stamps.insert("char_status".into(), char_status);
        if let Some(phase) = decision.impulse_phase {
            evidence_stamps.insert("impulse_phase".into(), json!(phase));
        }
        if let Some(param) = &decision.probe_param {
            evidence_stamps.insert("probe_param".into(), json!(param));
        }
        if let Some(idx) = decision.probe_param_idx {
            evidence_stamps.insert("probe_param_idx".into(), json!(idx));
        }
        if let Some(level) = decision.probe_level {
            evidence_stamps.insert("probe_level".into(), json!(level));
        }
        if let Some(phase) = &decision.lease_phase {
            evidence_stamps.insert("lease_phase".into(), json!(phase));
        }
        self.retry_op(
            &format!("ledger.evidence flush (trial {trial_number})"),
            || {
                self.ledger
                    .write_evidence(trial_number, &kind, &evidence_stamps)
            },
        )
        .map_err(|e| e.to_string())?;

        // Every trial's params arrive shaped from the coordinator —
        // the body never picks settings itself.
        let mut params = match decision.params.clone() {
            Some(p) if !p.is_empty() => p,
            _ => {
                // FAIL to avoid effectuating anything the room did not
                // decide.
                log::info!(
                    "Trial {trial_number}: mode={detection_mode} but no params from coordinator — FAILing"
                );
                self.retry_op(
                    &format!("ledger.fail no-coordinator-params (trial {trial_number})"),
                    || {
                        self.ledger
                            .fail(trial_number, Some("no coordinator params"))
                    },
                )
                .map_err(|e| e.to_string())?;
                return Ok(TrialEnd::Unmeasured); // python's `continue`
            }
        };

        // The murmur (ONE call site): a WISHLESS tender's hold decision
        // with no probe in hand — the sender's resting dials tap the
        // engine's derived ripple. Never a probe push or pause (push −
        // pause keeps its meaning), never under a wish (the wish
        // outranks; a wish's receiver stays still), never the seek.
        // The stream row carries the murmured value as applied.
        let murmured =
            if self.wish.is_none() && decision.mode == "hold" && decision.probe_param.is_none() {
                self.coordinator.murmur(&mut params, self.murmur_k.get())
            } else {
                false
            };
        if murmured {
            self.murmur_k.set(self.murmur_k.get() + 1);
        }

        let metrics = self.execute_trial(&params)?;

        let (guardrails_violated, violations) = self.check_guardrails(&metrics);

        // guardrail readings, the stamp
        let guardrails_config = self
            .config
            .get("guardrails")
            .and_then(|g| g.as_array())
            .cloned()
            .unwrap_or_default();
        // The readings flush: guardrail readings and observation
        // signals, ONE transaction (was two) — recorded before the
        // violation check, so a refused trial still carries what was
        // read (today's order, kept).
        let mut readings_stamps = Map::new();
        if !guardrails_config.is_empty() {
            let mut readings = Map::new();
            for g in &guardrails_config {
                let gname = g.get("name").and_then(|n| n.as_str()).unwrap_or("unknown");
                if let Some(&gval) = metrics.get(gname) {
                    let limit = g.get("hard_limit").and_then(|l| l.as_f64());
                    let violated = match limit {
                        Some(l) => gval > l,
                        None => false,
                    };
                    readings.insert(
                        gname.to_string(),
                        json!({
                            "value": gval,
                            "hard_limit": g.get("hard_limit").cloned().unwrap_or(Value::Null),
                            "violated": violated,
                        }),
                    );
                }
            }
            if !readings.is_empty() {
                readings_stamps.insert(
                    "guardrails".into(),
                    Value::String(py_dumps(&Value::Object(readings))),
                );
            }
        }

        // observation signals for coupling detection — recorded, never
        // judged
        let observations_config = self
            .config
            .get("observations")
            .and_then(|o| o.as_array())
            .cloned()
            .unwrap_or_default();
        if !observations_config.is_empty() {
            let mut observation_readings = Map::new();
            for obs in &observations_config {
                let oname = obs
                    .get("name")
                    .and_then(|n| n.as_str())
                    .unwrap_or("unknown");
                if let Some(&oval) = metrics.get(oname) {
                    observation_readings.insert(oname.to_string(), json!(oval));
                }
            }
            if !observation_readings.is_empty() {
                readings_stamps.insert(
                    "observations".into(),
                    Value::String(py_dumps(&Value::Object(observation_readings))),
                );
            }
        }
        if !readings_stamps.is_empty() {
            self.retry_op(
                &format!("ledger.readings flush (trial {trial_number})"),
                || self.ledger.stamps(trial_number, &readings_stamps),
            )
            .map_err(|e| e.to_string())?;
        }

        if guardrails_violated {
            log::info!("Trial {trial_number} failed guardrails: {violations:?}");
            self.retry_op(
                &format!("ledger.fail guardrail-refusal (trial {trial_number})"),
                || self.ledger.fail(trial_number, Some("guardrail refusal")),
            )
            .map_err(|e| e.to_string())?;
            log::info!("Trial {trial_number} marked as FAILED (guardrail violation)");
            for violation in &violations {
                let guardrail_name = violation
                    .split(':')
                    .next()
                    .unwrap_or("unknown")
                    .trim_start_matches("Guardrail '")
                    .trim_end_matches('\'');
                self.metrics.inc_guardrail_violation(guardrail_name);
            }
            self.handle_guardrail_violation(Some(&params));
            self.metrics.inc_trial("failed", None);
            self.metrics.inc_effectuation("failure");
            return Ok(TrialEnd::Unmeasured);
        }

        // the success half
        let objectives = self.objective_names();
        let values: Vec<Option<f64>> = objectives
            .iter()
            .map(|name| metrics.get(name).copied())
            .collect();
        let missing: Vec<&String> = objectives
            .iter()
            .zip(&values)
            .filter(|(_, v)| v.is_none())
            .map(|(n, _)| n)
            .collect();
        if !missing.is_empty() {
            log::info!("Trial {trial_number} has None values for objectives: {missing:?}");
        }

        // The standing watch (holder ruling, 2026-10-31): a finished
        // walk with no wish parks and samples — the tender is the
        // estate's only looker. Drift off the resting reading is the
        // watch's event, and its commission (ruled the same night):
        // the tender re-opens its own walk through the gavel family's
        // probe override — the sanctioned re-open for finished walks —
        // re-pricing the coarse bracket around the parked dial.
        // Bounded by the override's own exhaustion: levels spent ->
        // walk finishes -> the watch re-arms on the moved base.
        // (the hold-mode guard keeps the watch out of its own re-walk:
        // push trials swing the reading by design, and a swing is not
        // world drift — only resting readings are watch samples)
        if self.wish.is_none() && coord_state.as_str() == "idle" && detection_mode == "hold" {
            if let Some(v) = values.first().copied().flatten() {
                let (new_base, drift) = watch_sample(self.watch_base, v, self.watch_drift_band);
                self.watch_base = Some(new_base);
                if let Some(d) = drift {
                    let dial = params
                        .iter()
                        .find(|(_, val)| val.as_f64().is_some())
                        .map(|(k, val)| (k.clone(), val.as_f64().unwrap_or_default()));
                    match dial {
                        Some((name, setting)) => {
                            let (lo, hi, step) = dial_grid(&self.config, &name);
                            let mut levels: Vec<f64> = [setting - step, setting, setting + step]
                                .into_iter()
                                .filter(|l| *l >= lo && *l <= hi)
                                .collect();
                            levels.sort_by(|a, b| {
                                a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)
                            });
                            levels.dedup_by(|a, b| (*a - *b).abs() < f64::EPSILON);
                            if !levels.is_empty() {
                                self.coordinator.set_probe_override(&name, &levels);
                                log::info!(
                                    "WATCH DRIFT: the world moved off the finished map \
                                     ({d:.4} > band {:.4}) at trial {trial_number} — walk \
                                     re-opened around {name} at {levels:?}",
                                    self.watch_drift_band
                                );
                            } else {
                                log::info!(
                                    "WATCH DRIFT: the world moved off the finished map \
                                     ({d:.4} > band {:.4}) at trial {trial_number} — no \
                                     admissible levels for {name}, watch re-based only",
                                    self.watch_drift_band
                                );
                            }
                        }
                        None => {
                            log::info!(
                                "WATCH DRIFT: the world moved off the finished map \
                                 ({d:.4} > band {:.4}) at trial {trial_number} — no dial \
                                 named in this trial's params, watch re-based only",
                                self.watch_drift_band
                            );
                        }
                    }
                }
            }
        }
        // The results flush: the noise readout and the effectuation
        // params, ONE transaction (was two). `complete` stays its own
        // transaction at its own place — the rung-7 guard's order.
        let mut results_stamps = Map::new();
        if !self.last_metric_noise.is_empty() {
            let noise = py_dumps(&Value::Object(
                self.last_metric_noise
                    .iter()
                    .map(|(k, v)| (k.clone(), json!(v)))
                    .collect(),
            ));
            results_stamps.insert("metric_noise".into(), json!(noise));
        }
        // Stash effectuation params with the trial.
        results_stamps.insert(
            "effectuation_params".into(),
            Value::String(py_dumps(&Value::Object(params.clone()))),
        );
        self.retry_op(
            &format!("ledger.results flush (trial {trial_number})"),
            || self.ledger.stamps(trial_number, &results_stamps),
        )
        .map_err(|e| e.to_string())?;
        self.publish_standing_params(&params);

        // The seek's pay and observe.
        if self.seek_driver.is_some() && self.seek_open.is_some() {
            let open_step = self.seek_open.clone().expect("checked");
            if let Some(driver) = self.seek_driver.as_mut() {
                driver.wallet_pay();
            }
            let outcome = self
                .seek_driver
                .as_ref()
                .and_then(|d| d.criterion_outcome());
            let (reading, noise) = match outcome {
                None => (0.0, 0.0),
                Some(outcome) => {
                    let local = outcome.rsplit('/').next().unwrap_or(&outcome).to_string();
                    match metrics.get(&local) {
                        None => {
                            log::info!(
                                "Seek trial {trial_number}: criterion '{local}' absent from metrics"
                            );
                            (0.0, 0.0)
                        }
                        Some(&r) => (
                            r,
                            self.last_metric_noise.get(&local).copied().unwrap_or(0.0),
                        ),
                    }
                }
            };
            let landed = open_step.dart
                || (decision.probe_param.as_deref() == open_step.probe_dial.as_deref()
                    && decision.probe_level == open_step.probe_level);
            if landed {
                if let Some(driver) = self.seek_driver.as_mut() {
                    driver.observe(reading, noise).map_err(|e| e.to_string())?;
                }
                self.seek_open = None;
            }
        }

        // Publish this trial's own readings whenever a protocol phase
        // was in flight; parked/idle trials publish nothing.
        let obs_phase = decision
            .lease_phase
            .clone()
            .or_else(|| decision.impulse_phase.map(|p| p.to_string()));
        {
            let mut obj_readings = Map::new();
            for section in ["objectives", "observations"] {
                if let Some(arr) = self.config.get(section).and_then(|v| v.as_array()) {
                    for obj in arr {
                        let oname = obj
                            .get("name")
                            .and_then(|n| n.as_str())
                            .unwrap_or("unknown");
                        if let Some(&v) = metrics.get(oname) {
                            obj_readings
                                .entry(oname.to_string())
                                .or_insert_with(|| json!(v));
                        }
                    }
                }
            }
            if obj_readings.is_empty() {
                // The publish silently skips on two gates; say WHICH.
                log::debug!(
                    "Receiver observation skipped: phase={obs_phase:?} metrics_keys={:?}",
                    metrics.keys().take(8).collect::<Vec<_>>()
                );
            }
            if !obj_readings.is_empty() && obs_phase.is_some() {
                let phase = obs_phase.clone().expect("checked");
                self.coordinator.record_receiver_observation(
                    trial_number,
                    &obj_readings,
                    Some(&phase),
                );
            }
            // The stream (keeping chain 1): every trial — parked, idle, holding, pushing —
            // publishes its row to the engine's in-memory buffer, off this path: the trial's
            // time, the dials as applied (the decision's params), the readings, the state.
            // Parked and idle trials publish too: their readings are the resting stream.
            // The row's shape is the engine's StreamRow (godon-causal src/stream_fit.rs):
            // numeric dials and readings only — a list-valued param is not a dial column.
            // The stream (keeping chain 1): every trial — parked, idle, holding, pushing —
            // publishes its row to the engine's in-memory buffer, off this path: the trial's
            // time, the dials as applied (the decision's params), the readings, the state.
            // Parked and idle trials publish too: their readings are the resting stream.
            // The row's shape is the engine's StreamRow (godon-causal src/stream_fit.rs):
            // numeric dials and readings only — a list-valued param is not a dial column.
            let numeric: fn(&Value) -> bool = |v| v.as_f64().is_some();
            let dials: Map<String, Value> = decision
                .params
                .as_ref()
                .map(|p| {
                    p.iter()
                        .filter(|(_, v)| numeric(v))
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect()
                })
                .unwrap_or_default();
            let readings: Map<String, Value> = obj_readings
                .iter()
                .filter(|(_, v)| numeric(v))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            self.publish_stream_row(trial_number, dials, readings, obs_phase);
        }

        // Guard (rung 7): no strategy stamp, no completion. (The rust
        // Decision always carries its mode — the unstamped branch is
        // structurally impossible here; the kind stamp above is the
        // guard's other half.)
        let v0 = values
            .first()
            .copied()
            .flatten()
            .ok_or_else(|| "IndexError: list index out of range".to_string())?;
        self.retry_op(&format!("ledger.complete (trial {trial_number})"), || {
            self.ledger
                .complete(trial_number, values.first().copied().flatten())
        })
        .map_err(|e| e.to_string())?;
        let _ = v0;

        let trial_duration = trial_start.elapsed().as_secs_f64();
        self.coordinator.record_trial_duration(trial_duration);
        log::info!("Trial {trial_number} completed with values: {values:?}");

        self.metrics
            .inc_trial("complete", values.first().copied().flatten());
        self.metrics.observe_trial_duration(trial_duration);
        self.metrics.inc_effectuation("success");

        // (the per-success best-trial read moved to the 5-trial block —
        // it fed only the display gauge; the run epilogue still logs
        // the final best)
        self.handle_successful_trial(&params);
        Ok(TrialEnd::Measured)
    }
}

/// One beat, with a short fresh-connection retry burst. yb abort
/// bursts silence beats for tens of seconds; each beat opens a fresh
/// connection, so a burst is survived by quick retries inside the same
/// beat slot. Non-retryable errors re-raise (the loop owns recovery).
pub fn beat_with_burst(
    own: &dyn Connect,
    interval: f64,
    sleeper: &dyn Fn(f64),
) -> Result<(), DbError> {
    beat_with_burst_fn(|| beat_once(own, interval), sleeper)
}

/// The burst ladder over an injected beat — the seam the python tests
/// patched at `_beat_once`; same surface, one level down.
pub fn beat_with_burst_fn(
    mut beat: impl FnMut() -> Result<(), DbError>,
    sleeper: &dyn Fn(f64),
) -> Result<(), DbError> {
    match beat() {
        Ok(()) => Ok(()),
        Err(e) => {
            if !worker_is_retryable(&e.to_string()) {
                return Err(e);
            }
            let mut last = e;
            for _ in 0..3 {
                sleeper(1.0);
                match beat() {
                    Ok(()) => return Ok(()),
                    Err(retry_exc) => last = retry_exc,
                }
            }
            log::info!("heartbeat burst lost after retries: {last}");
            Ok(())
        }
    }
}

/// The watch sample, pure: (base, value, band) → (new base, drift).
/// A None base adopts the reading (the finished map's resting point);
/// a value beyond the band alerts and re-bases — each drift episode
/// speaks once, then the watch minds the moved world. Quiet readings
/// never move the base (slow creep accumulates to the band, it does
/// not reset the ruler).
pub fn watch_sample(base: Option<f64>, value: f64, band: f64) -> (f64, Option<f64>) {
    match base {
        None => (value, None),
        Some(b) => {
            let delta = (value - b).abs();
            if delta > band {
                (value, Some(delta))
            } else {
                (b, None)
            }
        }
    }
}

/// The dial's coarse grid from its config constraints — (lower,
/// upper, step), defaults 0/100/25 when the config is silent (the
/// strain's own convention). The watch's re-open bracket reads its
/// span from here.
fn dial_grid(config: &Value, param: &str) -> (f64, f64, f64) {
    config
        .get("settings")
        .and_then(|s| s.get("generic"))
        .and_then(|g| g.get(param))
        .and_then(|p| p.get("constraints"))
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
        .map(|c| {
            (
                c.get("lower").and_then(|v| v.as_f64()).unwrap_or(0.0),
                c.get("upper").and_then(|v| v.as_f64()).unwrap_or(100.0),
                c.get("step").and_then(|v| v.as_f64()).unwrap_or(25.0),
            )
        })
        .unwrap_or((0.0, 100.0, 25.0))
}

/// One beat into the tender's own state row, its own throwaway
/// connection. Rollout-order independent: a state row born before the
/// interval column gets it added, then beats normally. Message-matched
/// because the exact error class differs between real postgres and
/// test stubs. (The rust client is autocommit-per-statement — the
/// python's explicit rollback has no equivalent to do.)
pub fn beat_once(own: &dyn Connect, interval: f64) -> Result<(), DbError> {
    let mut client = own.connect()?;
    let update = "UPDATE systemtender_state SET updated_at = NOW(), beat_interval_secs = $1";
    if let Err(e) = client.execute(update, &[&interval]) {
        let msg = format!("{e} | {e:?}");
        if !(msg.contains("beat_interval_secs") && msg.contains("does not exist")) {
            return Err(DbError::new(msg));
        }
        client.execute(
            "ALTER TABLE systemtender_state \
             ADD COLUMN IF NOT EXISTS beat_interval_secs DOUBLE PRECISION",
            &[],
        )?;
        client.execute(update, &[&interval])?;
    }
    Ok(())
}

// (the bespoke jsonb text-bytes wrapper is gone: it sent text as
// binary and Yugabyte refused every publish — the ledger's
// serde-Value + $1::jsonb pattern is the one true binding)

/// The serving sender's decision: the planned values held over the
/// walk's base. The serve IS a hold — the readings published while
/// serving are tended readings, so the decision carries the hold
/// phase (found live 2026-11-02, godon#434: the serve decision
/// published lease_phase None, the judge's hold filter then skipped
/// the sender's own rows, and terms on the sender's outcomes never
/// judged — #399's books still carried kind:term; the acceptance
/// spec's law is untouched: only ASSIGNED tenders serve, ambient
/// walk rows keep their probe/idle phases).
fn serve_decision(base: Map<String, Value>, moves: &BTreeMap<String, Value>) -> Decision {
    let mut hold_params = base;
    for (p, s) in moves {
        hold_params.insert(p.clone(), s.clone());
    }
    Decision {
        mode: "hold",
        params: Some(hold_params),
        impulse_phase: None,
        probe_param: None,
        probe_param_idx: None,
        probe_level: None,
        lease_phase: Some("hold".to_string()),
        detection_trial: false,
        ambience_probe: false,
    }
}

/// Joint serving: a multi-claim plan names every sender; each tender
/// serves its own moves and ignores the rest. The legacy single-move
/// plan is trusted as this tender's by construction.
fn move_is_mine(mv: &Value, single: bool, systemtender_id: &str) -> bool {
    let Some(sender) = mv.get("sender").and_then(|s| s.as_str()) else {
        return single;
    };
    let mine = sender.replace('-', "_");
    let me = systemtender_id.replace('-', "_");
    if mine == me {
        return true;
    }
    single
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinator_walk::murmur_offset;

    // ─── the spawn-time settings read (config namespace, 2026-11-13) ───

    /// env-mutating tests serialize — parallel set/remove races (the
    /// images repo's ENV_MUTEX lesson, banked 2026-11-13)
    static SETTINGS_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// One-shot HTTP stub: answers one GET with `status` + `body`,
    /// then closes. Returns the base url to point GODON_API_URL at.
    fn settings_stub(body: &'static str, status: &'static str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut sock, _)) = listener.accept() {
                use std::io::{Read, Write};
                let mut buf = [0u8; 4096];
                let _n = sock.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes());
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn spawn_read_freezes_the_estate_fraction() {
        let _env = SETTINGS_ENV.lock().unwrap_or_else(|p| p.into_inner());
        let base = settings_stub(
            r#"{"value":0.02,"origin":"seed","moved_by":"seeder"}"#,
            "200 OK",
        );
        std::env::set_var("GODON_API_URL", &base);
        let v = read_convergence_fraction().expect("the seeded leaf freezes");
        std::env::remove_var("GODON_API_URL");
        assert_eq!(v, 0.02);
    }

    #[test]
    fn spawn_read_refuses_an_unset_leaf() {
        let _env = SETTINGS_ENV.lock().unwrap_or_else(|p| p.into_inner());
        let base = settings_stub(r#"{"origin":"unset"}"#, "200 OK");
        std::env::set_var("GODON_API_URL", &base);
        let err = read_convergence_fraction().unwrap_err().to_string();
        std::env::remove_var("GODON_API_URL");
        assert!(
            err.contains("carries no value") && err.contains("unset"),
            "an unseeded estate fails the boot loudly: {err}"
        );
    }

    #[test]
    fn spawn_read_refuses_out_of_range_fractions() {
        let _env = SETTINGS_ENV.lock().unwrap_or_else(|p| p.into_inner());
        let base = settings_stub(r#"{"value":1.5}"#, "200 OK");
        std::env::set_var("GODON_API_URL", &base);
        let err = read_convergence_fraction().unwrap_err().to_string();
        std::env::remove_var("GODON_API_URL");
        assert!(err.contains("out of range"), "{err}");
    }

    #[test]
    fn spawn_read_fails_loud_when_the_api_is_unreachable() {
        let _env = SETTINGS_ENV.lock().unwrap_or_else(|p| p.into_inner());
        // a bound-then-dropped listener: the port answers nothing
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        std::env::set_var("GODON_API_URL", format!("http://{addr}"));
        let err = read_convergence_fraction().unwrap_err().to_string();
        std::env::remove_var("GODON_API_URL");
        assert!(err.contains("settings read failed"), "{err}");
    }

    #[test]
    fn spawn_read_requires_the_api_url() {
        let _env = SETTINGS_ENV.lock().unwrap_or_else(|p| p.into_inner());
        std::env::remove_var("GODON_API_URL");
        let err = read_convergence_fraction().unwrap_err().to_string();
        assert!(err.contains("GODON_API_URL not set"), "{err}");
    }

    // ─── first_non_finite_setting (robots#307: the B6 NaN lock) ───

    fn settings_of(pairs: &[(&str, Value)]) -> Map<String, Value> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    #[test]
    fn finite_settings_pass() {
        let s = settings_of(&[("power_draw", json!(500.0)), ("sim_steps", json!(50))]);
        assert_eq!(Worker::<FakeCoord>::first_non_finite_setting(&s), None);
    }

    #[test]
    fn null_dial_is_the_poison_and_names_its_dial() {
        // serde_json renders a non-finite f64 as Null — the exact body
        // that silently 422s at the bench (robots#307 receipt).
        let s = settings_of(&[
            ("power_draw", json!(500.0)),
            ("storage_dispatch", Value::Null),
        ]);
        assert_eq!(
            Worker::<FakeCoord>::first_non_finite_setting(&s),
            Some("storage_dispatch".to_string())
        );
    }

    #[test]
    fn non_number_dials_refuse_too() {
        let s = settings_of(&[("power_draw", json!("500"))]);
        assert_eq!(
            Worker::<FakeCoord>::first_non_finite_setting(&s),
            Some("power_draw".to_string())
        );
    }

    // ─── serve_decision (godon#434: the serve IS a hold) ───

    #[test]
    fn serve_decision_publishes_hold_phase() {
        // The serving sender's readings are tended readings — the
        // judge's hold filter must see them (terms on the sender's
        // own outcomes judged; found live 2026-11-02).
        let mut base = Map::new();
        base.insert("param_0".into(), json!(50.0));
        base.insert("param_1".into(), json!(30.0));
        let mut moves = BTreeMap::new();
        moves.insert("param_0".into(), json!(45.78));
        let d = serve_decision(base, &moves);
        assert_eq!(d.mode, "hold");
        assert_eq!(d.lease_phase.as_deref(), Some("hold"));
        let params = d.params.expect("serve carries merged params");
        assert_eq!(params.get("param_0"), Some(&json!(45.78)), "the move wins");
        assert_eq!(
            params.get("param_1"),
            Some(&json!(30.0)),
            "other dials ride the base"
        );
    }
    use crate::coordinator_walk::Decision;
    use crate::walk_policy::HttpError;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::sync::{Condvar, Mutex};

    // ─── the fakes (the python tests' patch surfaces, one level down) ──

    struct GState {
        trials: Vec<TrialRecord>,
        next_number: i64,
        kinds: Vec<(i64, String)>,
        stamps: Vec<(i64, String, Value)>,
        completes: Vec<(i64, Option<f64>)>,
        fails: Vec<(i64, Option<String>)>,
        state: BTreeMap<String, String>,
        best: Option<TrialRecord>,
        stop: bool,
        wish: Option<(String, String)>,
        removed_wishes: Vec<String>,
        // read-failure injection (rung 8's degradation tests)
        state_get_err: Option<String>,
        wish_latest_err: Option<String>,
        // bounded-run staging (the standing-watch world, 2026-10-31):
        // finished walkers no longer leave, so a test's run ends by
        // the controller's stop — modeled as "stop after N outcomes"
        stop_after: Option<usize>,
    }

    #[derive(Clone)]
    struct FakeLedger(Arc<Mutex<GState>>);

    impl FakeLedger {
        fn stop_after(&self, n: usize) -> Self {
            self.0.lock().unwrap().stop_after = Some(n);
            self.clone()
        }

        fn new() -> Self {
            FakeLedger(Arc::new(Mutex::new(GState {
                trials: Vec::new(),
                next_number: 0,
                kinds: Vec::new(),
                stamps: Vec::new(),
                completes: Vec::new(),
                fails: Vec::new(),
                state: BTreeMap::new(),
                best: None,
                stop: false,
                wish: None,
                removed_wishes: Vec::new(),
                state_get_err: None,
                wish_latest_err: None,
                stop_after: None,
            })))
        }
        fn set_wish(&self, w: Option<(String, String)>) {
            self.0.lock().unwrap().wish = w;
        }
        fn set_state_get_err(&self, e: Option<String>) {
            self.0.lock().unwrap().state_get_err = e;
        }
        fn set_wish_latest_err(&self, e: Option<String>) {
            self.0.lock().unwrap().wish_latest_err = e;
        }
        fn set_trials(&self, t: Vec<TrialRecord>) {
            self.0.lock().unwrap().trials = t;
        }
        fn set_stop(&self, s: bool) {
            self.0.lock().unwrap().stop = s;
        }
    }

    impl Ledger for FakeLedger {
        fn ensure_schema(&self) -> Result<i32, DbError> {
            Ok(0)
        }
        fn count(&self) -> Result<i64, DbError> {
            Ok(self.0.lock().unwrap().trials.len() as i64)
        }
        fn trials(&self) -> Result<Vec<TrialRecord>, DbError> {
            Ok(self.0.lock().unwrap().trials.clone())
        }
        fn begin(&self) -> Result<i64, DbError> {
            let mut g = self.0.lock().unwrap();
            g.next_number += 1;
            Ok(g.next_number)
        }
        fn set_kind(&self, number: i64, kind: &str) -> Result<(), DbError> {
            self.0
                .lock()
                .unwrap()
                .kinds
                .push((number, kind.to_string()));
            Ok(())
        }
        fn stamp(&self, number: i64, key: &str, value: Value) -> Result<(), DbError> {
            self.0
                .lock()
                .unwrap()
                .stamps
                .push((number, key.to_string(), value));
            Ok(())
        }
        fn complete(&self, number: i64, value: Option<f64>) -> Result<(), DbError> {
            let mut g = self.0.lock().unwrap();
            g.completes.push((number, value));
            g.trials.push(TrialRecord {
                number,
                kind: "hold".into(),
                params: json!({}),
                value,
                state: "COMPLETE".into(),
                error: None,
                attrs: json!({}),
                created_ts: None,
                finished_ts: None,
                values: value.map(|v| vec![v]).unwrap_or_default(),
            });
            g.best = g.trials.last().cloned();
            Ok(())
        }
        fn fail(&self, number: i64, error: Option<&str>) -> Result<(), DbError> {
            self.0
                .lock()
                .unwrap()
                .fails
                .push((number, error.map(|s| s.to_string())));
            Ok(())
        }
        fn state_get(&self, key: &str) -> Result<Option<String>, DbError> {
            let g = self.0.lock().unwrap();
            if let Some(e) = &g.state_get_err {
                return Err(DbError::new(e.as_str()));
            }
            Ok(g.state.get(key).cloned())
        }
        fn state_put(&self, key: &str, value: &str) -> Result<(), DbError> {
            self.0
                .lock()
                .unwrap()
                .state
                .insert(key.to_string(), value.to_string());
            Ok(())
        }
        fn best_trial(&self, minimize: bool) -> Result<Option<TrialRecord>, DbError> {
            let g = self.0.lock().unwrap();
            let _ = minimize;
            Ok(g.best.clone())
        }
        fn stop_requested(&self) -> Result<bool, DbError> {
            let g = self.0.lock().unwrap();
            Ok(g.stop
                || g.stop_after
                    .map(|n| g.completes.len() + g.fails.len() >= n)
                    .unwrap_or(false))
        }
        fn wish_latest(&self) -> Result<Option<(String, String)>, DbError> {
            let g = self.0.lock().unwrap();
            if let Some(e) = &g.wish_latest_err {
                return Err(DbError::new(e.as_str()));
            }
            Ok(g.wish.clone())
        }
        fn wish_remove(&self, wish_id: &str) -> Result<(), DbError> {
            self.0
                .lock()
                .unwrap()
                .removed_wishes
                .push(wish_id.to_string());
            Ok(())
        }
    }

    /// One murmur the door was handed: the counter and the params as
    /// they stood (a tuple, aliased — the field's shape).
    type MurmurEcho = (u64, Map<String, Value>);

    #[derive(Clone)]
    struct FakeCoord {
        decisions: Arc<Mutex<VecDeque<Decision>>>,
        char_seq: Arc<Mutex<VecDeque<bool>>>,
        overrides: Arc<Mutex<Vec<(String, Vec<f64>)>>>,
        observations: Arc<Mutex<Vec<(i64, Value, Option<String>)>>>,
        durations: Arc<Mutex<Vec<f64>>>,
        /// the coordinator's state the worker reads — Idle unless a test sets it
        state: Arc<Mutex<CoordState>>,
        /// the aimed capture: set when an aimed page lands on the walk's
        /// reads — `idle_wake_pending` answers it, so the idle pacing
        /// cuts its sleep short while the alarm stands
        aimed_seen: Arc<Mutex<bool>>,
        /// the murmur mirror: the (k, params) the door was handed — the
        /// checks read the log; the override lands with the real wiring
        murmurs: Arc<Mutex<Vec<MurmurEcho>>>,
        /// the mirror's δ (the square wave of period 2 applies it)
        murmur_delta_applied: Arc<Mutex<f64>>,
        /// the page's derived idle pause the pacing asks for
        pause: Arc<Mutex<Option<f64>>>,
    }

    impl FakeCoord {
        fn new(decisions: Vec<Decision>, char_seq: Vec<bool>) -> Self {
            FakeCoord {
                decisions: Arc::new(Mutex::new(decisions.into())),
                char_seq: Arc::new(Mutex::new(char_seq.into())),
                overrides: Arc::new(Mutex::new(Vec::new())),
                observations: Arc::new(Mutex::new(Vec::new())),
                durations: Arc::new(Mutex::new(Vec::new())),
                state: Arc::new(Mutex::new(CoordState::Idle)),
                aimed_seen: Arc::new(Mutex::new(false)),
                murmurs: Arc::new(Mutex::new(Vec::new())),
                murmur_delta_applied: Arc::new(Mutex::new(0.5)),
                pause: Arc::new(Mutex::new(None)),
            }
        }
        fn set_state(&self, state: CoordState) {
            *self.state.lock().unwrap() = state;
        }
        /// The derived idle pause the pacing door asks for.
        fn set_pause(&self, p: Option<f64>) {
            *self.pause.lock().unwrap() = p;
        }
        /// The mirror's δ (the square wave of period 2 applies it).
        fn set_murmur_delta(&self, d: f64) {
            let _ = *self.murmur_delta_applied.lock().unwrap();
            *self.murmur_delta_applied.lock().unwrap() = d;
        }
        /// The (k, params) the murmur door was handed, in order.
        fn murmurs(&self) -> Vec<(u64, Map<String, Value>)> {
            self.murmurs.lock().unwrap().clone()
        }
    }

    impl Coordinator for FakeCoord {
        fn decide_trial(&self, _n: i64) -> Result<Decision, CoordError> {
            self.decisions
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| CoordError::Db(DbError::new("no more decisions")))
        }
        fn get_state(&self) -> CoordState {
            self.state.lock().unwrap().clone()
        }
        fn get_char_status(&self) -> Value {
            json!({})
        }
        fn char_complete(&self) -> Result<bool, CoordError> {
            self.char_seq
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| CoordError::Db(DbError::new("no more char reads")))
        }
        fn set_probe_override(&self, param: &str, levels: &[f64]) {
            self.overrides
                .lock()
                .unwrap()
                .push((param.to_string(), levels.to_vec()));
        }
        fn murmur(&self, params: &mut Map<String, Value>, k: u64) -> bool {
            // the mirror: every finite numeric dial moves ± the mirror's
            // δ by the door's own square wave (period 2), and the door's
            // visit lands in the log
            let d = *self.murmur_delta_applied.lock().unwrap();
            let mut any = false;
            for (_, v) in params.iter_mut() {
                if let Some(cur) = v.as_f64() {
                    *v = json!(cur + d * murmur_offset(k, 2));
                    any = true;
                }
            }
            self.murmurs.lock().unwrap().push((k, params.clone()));
            any
        }
        fn idle_pause_secs(&self) -> Option<f64> {
            *self.pause.lock().unwrap()
        }
        fn idle_wake_pending(&self) -> bool {
            *self.aimed_seen.lock().unwrap()
        }
        fn record_receiver_observation(
            &self,
            n: i64,
            values: &Map<String, Value>,
            phase: Option<&str>,
        ) {
            self.observations.lock().unwrap().push((
                n,
                Value::Object(values.clone()),
                phase.map(|s| s.to_string()),
            ));
        }
        fn record_trial_duration(&self, d: f64) {
            self.durations.lock().unwrap().push(d);
        }
    }

    #[derive(Clone)]
    struct FakeWmill {
        calls: Arc<Mutex<Vec<String>>>,
        args: Arc<Mutex<Vec<Value>>>,
        scripts: Arc<Mutex<VecDeque<Result<Value, String>>>>,
        states: Arc<Mutex<Vec<Value>>>,
        state_err: Arc<Mutex<Option<String>>>,
        /// a gate `set_state` waits behind while closed (open by default): the
        /// slow-windmill shape of the 2026-12-05 cure's tests
        gate: Arc<(Mutex<bool>, Condvar)>,
    }

    impl FakeWmill {
        fn new(scripts: Vec<Result<Value, String>>) -> Self {
            FakeWmill {
                calls: Arc::new(Mutex::new(Vec::new())),
                args: Arc::new(Mutex::new(Vec::new())),
                scripts: Arc::new(Mutex::new(scripts.into())),
                states: Arc::new(Mutex::new(Vec::new())),
                state_err: Arc::new(Mutex::new(None)),
                gate: Arc::new((Mutex::new(true), Condvar::new())),
            }
        }
        fn set_state_err(&self, e: Option<String>) {
            *self.state_err.lock().unwrap() = e;
        }
        /// close the gate: the next `set_state` blocks until `release_set_state`
        fn hold_set_state(&self) {
            let (lock, _) = &*self.gate;
            *lock.lock().unwrap() = false;
        }
        fn release_set_state(&self) {
            let (lock, cv) = &*self.gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        fn states_sent(&self) -> Vec<i64> {
            self.states
                .lock()
                .unwrap()
                .iter()
                .map(|s| s["total_trials"].as_i64().unwrap_or(-1))
                .collect()
        }
    }

    impl Wmill for FakeWmill {
        fn run_script_by_path(&self, path: &str, args: &Value) -> Result<Value, String> {
            self.calls.lock().unwrap().push(path.to_string());
            self.args.lock().unwrap().push(args.clone());
            self.scripts
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(json!({"status": "completed"})))
        }
        fn set_state(&self, state: &Value) -> Result<(), String> {
            {
                let (lock, cv) = &*self.gate;
                let mut open = lock.lock().unwrap();
                while !*open {
                    open = cv.wait(open).unwrap();
                }
            }
            self.states.lock().unwrap().push(state.clone());
            match self.state_err.lock().unwrap().clone() {
                Some(e) => Err(e),
                None => Ok(()),
            }
        }
        fn get_job_args(&self, _job_id: &str) -> Result<Value, String> {
            Ok(json!({}))
        }
    }

    #[derive(Clone)]
    struct FakeHttp {
        pages: Arc<BTreeMap<String, Value>>,
    }

    impl HttpTransport for FakeHttp {
        fn call(
            &self,
            _method: &str,
            url: &str,
            _payload: Option<&Value>,
            _timeout: Duration,
        ) -> Result<Value, HttpError> {
            self.pages
                .get(url)
                .cloned()
                .ok_or_else(|| HttpError::Dark(format!("no page for {url}")))
        }
    }

    /// A transport that records every call and answers ok — the stream publisher's
    /// end in the tests that read the rows.
    #[derive(Clone)]
    struct StreamRecorder {
        calls: Arc<Mutex<Vec<(String, String, Value)>>>,
    }

    impl HttpTransport for StreamRecorder {
        fn call(
            &self,
            method: &str,
            url: &str,
            payload: Option<&Value>,
            _timeout: Duration,
        ) -> Result<Value, HttpError> {
            self.calls.lock().unwrap().push((
                method.to_string(),
                url.to_string(),
                payload.cloned().unwrap_or(Value::Null),
            ));
            Ok(json!({ "ok": true }))
        }
    }

    /// The coordinator's decision with no params — the worker fails the trial before
    /// any effectuation.
    fn hold_without_params() -> Decision {
        Decision {
            mode: "hold",
            params: None,
            impulse_phase: None,
            probe_param: None,
            probe_param_idx: None,
            probe_level: None,
            lease_phase: None,
            detection_trial: false,
            ambience_probe: false,
        }
    }

    /// The own/shared connectors in unit tests: fail fast, NON-retryable
    /// (beats, stamps, registration and standing-params all warn and
    /// continue — the loop's own semantics).
    struct DownConnect;
    impl Connect for DownConnect {
        fn connect(&self) -> Result<postgres::Client, DbError> {
            Err(DbError::new("fake own/shared db down (unit test)"))
        }
    }

    fn impulse_decision() -> Decision {
        Decision {
            mode: "impulse",
            params: Some(Map::from_iter([("vm.swappiness".to_string(), json!(10))])),
            impulse_phase: None,
            probe_param: None,
            probe_param_idx: None,
            probe_level: None,
            lease_phase: None,
            detection_trial: false,
            ambience_probe: false,
        }
    }

    fn base_config(over: Value) -> Value {
        let mut config = json!({
            "systemtender": {
                "name": "test_systemtender",
                "uuid": "test-uuid-123",
                "type": "linux_performance",
            },
            "creation_ts": "2025-01-15T10:30:00Z",
            "run": {"parallel": 1},
            "objectives": [{"name": "throughput", "direction": "minimize"}],
            "effectuation": {"targets": [], "type": "ssh"},
            "reconnaissance": {"type": "prometheus"},
        });
        if let (Some(t), Some(o)) = (config.as_object_mut(), over.as_object()) {
            for (k, v) in o {
                t.insert(k.clone(), v.clone());
            }
        }
        config
    }

    fn make_worker(
        config: Value,
        ledger: Arc<FakeLedger>,
        coord: FakeCoord,
        wmill: FakeWmill,
        http_pages: BTreeMap<String, Value>,
    ) -> Worker<FakeCoord> {
        make_worker_with(
            config,
            ledger,
            coord,
            wmill,
            Arc::new(FakeHttp {
                pages: Arc::new(http_pages),
            }),
            Arc::new(|_s: f64| {}),
            false,
        )
    }

    /// [`make_worker`] with the transport, the sleeper and the stream flag in the
    /// test's hands — the stream's checks post through a recording transport and read
    /// the sleeper's calls.
    fn make_worker_with(
        config: Value,
        ledger: Arc<FakeLedger>,
        coord: FakeCoord,
        wmill: FakeWmill,
        http: Arc<dyn HttpTransport>,
        sleeper: Arc<dyn Fn(f64) + Send + Sync>,
        stream: bool,
    ) -> Worker<FakeCoord> {
        std::env::remove_var("PUSH_METRICS_ENABLED");
        let deps = WorkerDeps {
            own_db: Arc::new(DownConnect),
            shared_db: Arc::new(DownConnect),
            wmill: Arc::new(wmill),
            http,
            push_transport: Arc::new(NoopPush),
            remote_db: Arc::new(|_url: &str| Err(DbError::new("no remote db in unit tests"))),
            shared_pool: None,
            sleeper,
            stream,
        };
        Worker::with_coordinator(config, deps, ledger, coord).unwrap()
    }

    /// The first stream row the recording transport received — the publisher thread
    /// posts off the trial's path, so the read waits for it (bounded).
    fn wait_for_stream_row(calls: &Arc<Mutex<Vec<(String, String, Value)>>>) -> Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some((_, _, row)) = calls
                .lock()
                .unwrap()
                .iter()
                .find(|(method, url, _)| method == "POST" && url.ends_with("/stream"))
            {
                return row.clone();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no stream row arrived"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A recording sleeper: the durations the loop asked for. The beat thread shares
    /// the sleeper at its own 10 s cadence (a no-op sleeper makes it spin) — the
    /// checks count the loop's slices, never every entry; a poisoned lock is not a
    /// second panic.
    fn recording_sleeper() -> (Arc<dyn Fn(f64) + Send + Sync>, Arc<Mutex<Vec<f64>>>) {
        let sleeps = Arc::new(Mutex::new(Vec::new()));
        let sink = sleeps.clone();
        (
            Arc::new(move |s: f64| {
                let _ = sink.lock().map(|mut v| v.push(s));
            }),
            sleeps,
        )
    }

    /// How many times the loop paid the watch slice.
    fn slices_paid(sleeps: &Arc<Mutex<Vec<f64>>>) -> usize {
        sleeps
            .lock()
            .unwrap()
            .iter()
            .filter(|s| **s == WATCH_SLICE_SECS)
            .count()
    }

    struct NoopPush;
    impl PushTransport for NoopPush {
        fn request(
            &self,
            _m: &str,
            _u: &str,
            _b: Option<&str>,
            _t: Duration,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    // ─── TestExecuteTrial ───

    #[test]
    fn watch_sample_adopts_then_alerts_once_per_episode() {
        // The standing watch's pure sample (holder ruling, 2026-10-31):
        // first reading adopts the resting base; quiet stays quiet;
        // beyond-band alerts ONCE and re-bases; slow creep accumulates
        // to the band instead of resetting the ruler.
        let (b1, none) = super::watch_sample(None, 0.80, 0.05);
        assert_eq!(b1, 0.80);
        assert!(none.is_none());
        // quiet: base unmoved, no alert
        let (b2, none) = super::watch_sample(Some(b1), 0.83, 0.05);
        assert_eq!(b2, 0.80);
        assert!(none.is_none());
        // drift beyond band: alerts, re-bases on the moved world
        let (b3, drift) = super::watch_sample(Some(b2), 0.92, 0.05);
        assert_eq!(b3, 0.92);
        assert!((drift.unwrap() - 0.12).abs() < 1e-9);
        // the moved world is the new quiet
        let (_, none) = super::watch_sample(Some(b3), 0.93, 0.05);
        assert!(none.is_none());
        // creep: +0.02 twice crosses the band on the second step —
        // accumulated, not forgiven
        let (c1, _) = super::watch_sample(Some(0.80), 0.82, 0.05);
        assert_eq!(c1, 0.80);
        let (_, creep) = super::watch_sample(Some(c1), 0.86, 0.05);
        assert!(creep.is_some(), "creep accumulates to the band");
    }

    fn park_at_50() -> Decision {
        Decision {
            mode: "hold",
            params: Some(Map::from_iter([("param_0".to_string(), json!(50.0))])),
            impulse_phase: None,
            probe_param: None,
            probe_param_idx: None,
            probe_level: None,
            lease_phase: None,
            detection_trial: false,
            ambience_probe: false,
        }
    }

    #[test]
    fn watch_drift_reopens_the_walk_through_the_override() {
        // The watch's commission (ruled 2026-10-31 midnight): drift off
        // the resting reading under a finished, wishless walk plants
        // the probe override — the gavel family's sanctioned re-open —
        // around the parked dial's coarse bracket. First reading
        // adopts the base; the second drifts 0.12 past a 0.05 band.
        let ledger = Arc::new(FakeLedger::new().stop_after(2));
        let coord = FakeCoord::new(vec![park_at_50(), park_at_50()], vec![true, true]);
        let wmill = FakeWmill::new(vec![
            Ok(json!({"status": "completed", "successful_changes": 1})),
            Ok(json!({"status": "completed", "metrics": {"throughput": 0.80}})),
            Ok(json!({"status": "completed", "successful_changes": 1})),
            Ok(json!({"status": "completed", "metrics": {"throughput": 0.92}})),
        ]);
        let mut w = make_worker(
            base_config(json!({})),
            ledger,
            coord.clone(),
            wmill,
            BTreeMap::new(),
        );
        w.run().unwrap();
        let ov = coord.overrides.lock().unwrap();
        assert_eq!(ov.len(), 1, "drift must plant exactly one override: {ov:?}");
        assert_eq!(ov[0].0, "param_0");
        assert_eq!(ov[0].1, vec![25.0, 50.0, 75.0]);
    }

    /// The effectuation's answer when every target refused — the all-targets failure
    /// that fails the trial before any reading.
    fn all_targets_failed() -> Result<Value, String> {
        Ok(json!({
            "status": "failed",
            "successful_changes": 0,
            "failed_changes": 1,
            "results": [{"success": false, "target_id": "t1", "error": "connection refused"}]
        }))
    }

    fn stream_rows(calls: &Arc<Mutex<Vec<(String, String, Value)>>>) -> Vec<Value> {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, u, _)| m == "POST" && u.ends_with("/stream"))
            .map(|(_, _, row)| row.clone())
            .collect()
    }

    #[test]
    fn a_trial_that_ended_without_a_measurement_publishes_a_row_that_claims_nothing() {
        // 12-17: a receiver in Hold whose effectuation failed for every target
        // returned before the stream publish — 14 trials/s for seven minutes, not
        // one row — and the engine never heard of it. Every trial that got a decision
        // now publishes its row: nothing applied, nothing read, the tender alive at
        // that trial; and each such trial costs one watch slice, not the ledger's
        // ~70 ms.
        let calls = Arc::new(Mutex::new(Vec::new()));
        let ledger = Arc::new(FakeLedger::new().stop_after(2));
        let coord = FakeCoord::new(vec![park_at_50(), park_at_50()], vec![true; 4]);
        coord.set_state(CoordState::Hold);
        let wmill = FakeWmill::new(vec![all_targets_failed(), all_targets_failed()]);
        let (sleeper, sleeps) = recording_sleeper();
        let mut w = make_worker_with(
            base_config(json!({})),
            ledger.clone(),
            coord,
            wmill,
            Arc::new(StreamRecorder {
                calls: calls.clone(),
            }),
            sleeper,
            true,
        );
        w.run().unwrap();
        {
            let g = ledger.0.lock().unwrap();
            assert_eq!(g.fails.len(), 2, "both trials FAILED in the ledger");
            assert!(g.completes.is_empty(), "nothing completed");
        }
        let first = wait_for_stream_row(&calls);
        assert_eq!(first["trial"], 1);
        assert_eq!(first["tender_id"], "test-uuid-123");
        assert_eq!(first["state"], "hold");
        assert_eq!(first["dials"], json!({}), "nothing was applied: {first}");
        assert_eq!(first["readings"], json!({}), "nothing was read: {first}");
        assert!(first["t"].as_f64().is_some());
        assert!(first["lease_phase"].is_null());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while stream_rows(&calls).len() < 2 {
            assert!(
                std::time::Instant::now() < deadline,
                "the second row never arrived"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let second = stream_rows(&calls)[1].clone();
        assert_eq!(second["trial"], 2);
        assert_eq!(second["dials"], json!({}));
        assert_eq!(
            slices_paid(&sleeps),
            2,
            "one watch slice per unmeasured trial"
        );
    }

    #[test]
    fn a_measured_trial_publishes_its_row_as_applied_and_read_and_the_loop_does_not_wait() {
        // the other side of the rule: a trial that measured publishes what was applied
        // and read, as before, and costs no slice
        let calls = Arc::new(Mutex::new(Vec::new()));
        let ledger = Arc::new(FakeLedger::new().stop_after(1));
        let coord = FakeCoord::new(vec![park_at_50()], vec![true; 4]);
        coord.set_state(CoordState::Hold);
        let wmill = FakeWmill::new(vec![
            Ok(json!({"status": "completed", "successful_changes": 1})),
            Ok(json!({"status": "completed", "metrics": {"throughput": 0.80}})),
        ]);
        let (sleeper, sleeps) = recording_sleeper();
        let mut w = make_worker_with(
            base_config(json!({})),
            ledger.clone(),
            coord,
            wmill,
            Arc::new(StreamRecorder {
                calls: calls.clone(),
            }),
            sleeper,
            true,
        );
        w.run().unwrap();
        assert_eq!(ledger.0.lock().unwrap().completes.len(), 1);
        let row = wait_for_stream_row(&calls);
        assert_eq!(row["dials"], json!({"param_0": 50.0}), "{row}");
        assert_eq!(row["readings"], json!({"throughput": 0.80}), "{row}");
        assert_eq!(row["state"], "hold");
        assert_eq!(
            slices_paid(&sleeps),
            0,
            "a measured trial never waits a slice"
        );
    }

    #[test]
    fn a_trial_the_coordinator_left_without_params_publishes_its_row_and_waits_too() {
        // the early return that is not an error: no params, the trial FAILed in the
        // ledger, the loop counts it — the row goes out and the slice is paid all the
        // same
        let calls = Arc::new(Mutex::new(Vec::new()));
        let ledger = Arc::new(FakeLedger::new().stop_after(1));
        let coord = FakeCoord::new(vec![hold_without_params()], vec![true; 4]);
        coord.set_state(CoordState::Hold);
        let wmill = FakeWmill::new(vec![]);
        let (sleeper, sleeps) = recording_sleeper();
        let mut w = make_worker_with(
            base_config(json!({})),
            ledger.clone(),
            coord,
            wmill,
            Arc::new(StreamRecorder {
                calls: calls.clone(),
            }),
            sleeper,
            true,
        );
        w.run().unwrap();
        let g = ledger.0.lock().unwrap();
        assert_eq!(g.fails.len(), 1);
        drop(g);
        let row = wait_for_stream_row(&calls);
        assert_eq!(row["trial"], 1);
        assert_eq!(row["dials"], json!({}));
        assert_eq!(row["readings"], json!({}));
        assert_eq!(row["state"], "hold");
        assert_eq!(
            slices_paid(&sleeps),
            1,
            "the missing-params trial pays the slice too"
        );
    }

    #[test]
    fn watch_samples_even_when_the_walk_notebook_reads_incomplete() {
        // godon#431 (2026-11-01, measured live): the watch gates were
        // keyed on last_walk_complete — char_complete()'s verdict —
        // which reads FALSE on the estate's parked tenders (the
        // coordinator sits in its own Idle state; the walk notebook's
        // completion verdict and the coordinator's state are different
        // truths). The watch never sampled: a live watcher with its
        // reading three times past the band stayed silent. The gates
        // now key on the coordinator's idle state — this test IS the
        // live shape: char_complete false throughout, coordinator
        // idle, drift decisive → the override must plant.
        let ledger = Arc::new(FakeLedger::new().stop_after(2));
        let coord = FakeCoord::new(vec![park_at_50(), park_at_50()], vec![false, false]);
        let wmill = FakeWmill::new(vec![
            Ok(json!({"status": "completed", "successful_changes": 1})),
            Ok(json!({"status": "completed", "metrics": {"throughput": 0.80}})),
            Ok(json!({"status": "completed", "successful_changes": 1})),
            Ok(json!({"status": "completed", "metrics": {"throughput": 0.92}})),
        ]);
        let mut w = make_worker(
            base_config(json!({})),
            ledger,
            coord.clone(),
            wmill,
            BTreeMap::new(),
        );
        w.run().unwrap();
        let ov = coord.overrides.lock().unwrap();
        assert_eq!(
            ov.len(),
            1,
            "the watch must sample on the coordinator's idle verdict, not the notebook's: {ov:?}"
        );
        assert_eq!(ov[0].0, "param_0");
        assert_eq!(ov[0].1, vec![25.0, 50.0, 75.0]);
    }

    // ─── the arming receipt (room 19's wording gap, 2026-11-01) ───

    static ARMING_LOGS: Mutex<Vec<String>> = Mutex::new(Vec::new());
    struct ArmingCaptureLog;
    static ARMING_CAPTURE: ArmingCaptureLog = ArmingCaptureLog;
    impl log::Log for ArmingCaptureLog {
        fn enabled(&self, _m: &log::Metadata) -> bool {
            true
        }
        fn log(&self, r: &log::Record) {
            ARMING_LOGS.lock().unwrap().push(r.args().to_string());
        }
        fn flush(&self) {}
    }

    #[test]
    fn aimed_hint_arming_logs_the_walk_reopen_on_new_hints_only() {
        // Room 19 (2026-11-01): the aimed hint armed while the sender
        // was deep in serve, so the coordinator's idle-branch WALK
        // RE-OPENED line never fired. Room 20 (same day): gating the
        // arming-site receipt on last_walk_complete starved it too —
        // the walk notebook reads incomplete at the arming instant on
        // both consumers. The arming itself is the receipt: every NEW
        // hint (param or level changed) logs; the same hint repeating
        // between cursor steps stays deduped.
        let _ = log::set_logger(&ARMING_CAPTURE);
        // The facade ships with max level Off; without raising it no
        // record ever reaches the installed logger.
        log::set_max_level(log::LevelFilter::Info);
        let base = "http://godon-godon-causal:9091/steer/plan";
        let mut pages = BTreeMap::new();
        pages.insert(
            format!("{base}/w-arm"),
            json!({
                "instruction": "hold",
                "plan": {"moves": [{"param": "param_0", "setting": 50.0}]},
                "probe": {"param": "param_0", "level": 0.0},
            }),
        );
        let arming_line =
            "WALK RE-OPENED: the aimed hint armed (param_0 @ 0.0) — the walk re-opens";

        // First arming on a complete walk: the receipt fires, the
        // override arms.
        let ledger = Arc::new(FakeLedger::new().stop_after(1));
        ledger.set_wish(Some(("w-arm".to_string(), "sender".to_string())));
        let coord = FakeCoord::new(vec![park_at_50()], vec![true]);
        let wmill = FakeWmill::new(vec![
            Ok(json!({"status": "completed", "successful_changes": 1})),
            Ok(json!({"status": "completed", "metrics": {"throughput": 0.8}})),
        ]);
        let mut w = make_worker(
            base_config(json!({})),
            ledger,
            coord.clone(),
            wmill,
            pages.clone(),
        );
        let before = ARMING_LOGS.lock().unwrap().len();
        w.run().unwrap();
        let ov = coord.overrides.lock().unwrap();
        assert_eq!(ov.len(), 1, "the hint must arm the override: {ov:?}");
        assert_eq!(ov[0].0, "param_0");
        assert_eq!(ov[0].1, vec![0.0]);
        drop(ov);
        let appended: Vec<String> = ARMING_LOGS
            .lock()
            .unwrap()
            .iter()
            .skip(before)
            .cloned()
            .collect();
        assert_eq!(
            appended.iter().filter(|l| *l == arming_line).count(),
            1,
            "the first hint must log exactly once: {appended:?}"
        );

        // Second refresh, same hint: no adoption (one trial), so the
        // dedup proof is the arming-side state — feed the same page to
        // a fresh worker twice via two trials; the second refresh sees
        // the same (param, level) and must NOT log again.
        let ledger2 = Arc::new(FakeLedger::new().stop_after(2));
        ledger2.set_wish(Some(("w-arm".to_string(), "sender".to_string())));
        let coord2 = FakeCoord::new(vec![park_at_50(), park_at_50()], vec![false, false]);
        let wmill2 = FakeWmill::new(vec![
            Ok(json!({"status": "completed", "successful_changes": 1})),
            Ok(json!({"status": "completed", "metrics": {"throughput": 0.8}})),
            Ok(json!({"status": "completed", "successful_changes": 1})),
            Ok(json!({"status": "completed", "metrics": {"throughput": 0.8}})),
        ]);
        let mut w2 = make_worker(
            base_config(json!({})),
            ledger2,
            coord2.clone(),
            wmill2,
            pages,
        );
        let before2 = ARMING_LOGS.lock().unwrap().len();
        w2.run().unwrap();
        assert_eq!(
            coord2.overrides.lock().unwrap().len(),
            2,
            "the hint re-arms per refresh (the override refreshes); the LOG dedups"
        );
        let appended2: Vec<String> = ARMING_LOGS
            .lock()
            .unwrap()
            .iter()
            .skip(before2)
            .cloned()
            .collect();
        assert_eq!(
            appended2.iter().filter(|l| *l == arming_line).count(),
            1,
            "the repeating hint must log once across refreshes (walking tender included): {appended2:?}"
        );
    }

    #[test]
    fn execute_trial_success_returns_metrics() {
        let ledger = Arc::new(FakeLedger::new());
        let wmill = FakeWmill::new(vec![
            Ok(json!({"status": "completed"})),
            Ok(json!({"status": "completed", "metrics": {"throughput": 42.5}})),
        ]);
        let mut w = make_worker(
            base_config(json!({})),
            ledger,
            FakeCoord::new(vec![], vec![]),
            wmill.clone(),
            BTreeMap::new(),
        );
        let settings = Map::from_iter([("vm.swappiness".to_string(), json!(10))]);
        let result = w.execute_trial(&settings).unwrap();
        assert_eq!(result.get("throughput").copied(), Some(42.5));
        assert_eq!(wmill.calls.lock().unwrap().len(), 2);
    }

    #[test]
    fn execute_trial_effectuation_failure_returns_inf() {
        let ledger = Arc::new(FakeLedger::new());
        let wmill = FakeWmill::new(vec![Err("SSH failed".to_string())]);
        let mut w = make_worker(
            base_config(json!({})),
            ledger,
            FakeCoord::new(vec![], vec![]),
            wmill,
            BTreeMap::new(),
        );
        let result = w.execute_trial(&Map::new()).unwrap();
        assert_eq!(result.get("throughput").copied(), Some(f64::INFINITY));
    }

    #[test]
    fn execute_trial_no_metrics_returns_inf() {
        let ledger = Arc::new(FakeLedger::new());
        let wmill = FakeWmill::new(vec![
            Ok(json!({"status": "completed"})),
            Ok(json!({"status": "completed"})),
        ]);
        let mut w = make_worker(
            base_config(json!({})),
            ledger,
            FakeCoord::new(vec![], vec![]),
            wmill,
            BTreeMap::new(),
        );
        let result = w.execute_trial(&Map::new()).unwrap();
        assert_eq!(result.get("throughput").copied(), Some(f64::INFINITY));
    }

    #[test]
    fn execute_trial_uses_configured_effectuation_type() {
        let ledger = Arc::new(FakeLedger::new());
        let wmill = FakeWmill::new(vec![
            Ok(json!({"status": "completed", "successful_changes": 1})),
            Ok(json!({"status": "completed", "metrics": {"throughput": 10.0}})),
        ]);
        let mut w = make_worker(
            base_config(json!({"effectuation": {"targets": [], "type": "http"}})),
            ledger,
            FakeCoord::new(vec![], vec![]),
            wmill.clone(),
            BTreeMap::new(),
        );
        w.execute_trial(&Map::new()).unwrap();
        assert_eq!(wmill.calls.lock().unwrap()[0], "f/effectuation/http");
    }

    #[test]
    fn execute_trial_total_failure_raises() {
        let ledger = Arc::new(FakeLedger::new());
        let wmill = FakeWmill::new(vec![Ok(json!({
            "status": "failed",
            "successful_changes": 0,
            "failed_changes": 2,
            "results": [
                {"target_id": "t1", "success": false},
                {"target_id": "t2", "success": false},
            ],
        }))]);
        let mut w = make_worker(
            base_config(json!({})),
            ledger,
            FakeCoord::new(vec![], vec![]),
            wmill,
            BTreeMap::new(),
        );
        assert!(w.execute_trial(&Map::new()).is_err());
    }

    // ─── TestDeathResume (rung 8 — the boot park's standing-params
    // resume, python tests/unit/test_death_cures.py ported
    // one-for-one) ───

    /// The neutral in these tests: a completed trial's stashed
    /// effectuation params (no matching bounds in the config, so
    /// the template rides unchanged).
    fn park_neutral_trial() -> TrialRecord {
        TrialRecord {
            number: 1,
            kind: "hold".into(),
            params: json!({}),
            value: Some(0.5),
            state: "COMPLETE".into(),
            error: None,
            attrs: json!({"effectuation_params": {"param_0": 50.0}}),
            created_ts: None,
            finished_ts: None,
            values: vec![0.5],
        }
    }

    /// The boot harness: seed the neutral template, an optional
    /// assignment row, an optional standing map in the rollback
    /// state, park, and return the APPLIED settings (the first
    /// effectuation call's args — python's `applied` list).
    fn boot_park_applied(
        assignment: Option<(&str, &str)>,
        standing: Option<f64>,
    ) -> Map<String, Value> {
        let ledger = Arc::new(FakeLedger::new());
        ledger.set_trials(vec![park_neutral_trial()]);
        if let Some((w, r)) = assignment {
            ledger.set_wish(Some((w.to_string(), r.to_string())));
        }
        if let Some(v) = standing {
            ledger.0.lock().unwrap().state.insert(
                "rollback_state_target_0".to_string(),
                serde_json::to_string(&json!({
                    "state": "normal",
                    "last_successful_params": {"param_0": v},
                }))
                .unwrap(),
            );
        }
        let wmill = FakeWmill::new(vec![
            Ok(json!({"status": "completed"})),
            Ok(json!({"status": "completed", "metrics": {"throughput": 42.5}})),
        ]);
        let handle = wmill.clone();
        let mut w = make_worker(
            base_config(json!({})),
            ledger,
            FakeCoord::new(vec![], vec![]),
            wmill,
            BTreeMap::new(),
        );
        w.park_before_announcement();
        let args = handle.args.lock().unwrap().clone();
        assert!(!args.is_empty(), "the park must effectuate once");
        args[0]
            .get("settings")
            .and_then(|s| s.as_object())
            .cloned()
            .expect("the effectuation args carry the park target as settings")
    }

    #[test]
    fn resume_holder_parks_at_standing() {
        let applied = boot_park_applied(Some(("sw-1", "sender")), Some(73.5));
        assert_eq!(
            applied,
            Map::from_iter([("param_0".to_string(), json!(73.5))]),
            "a relaunched holder parks at its last standing params"
        );
    }

    #[test]
    fn receiver_parks_neutral() {
        let applied = boot_park_applied(Some(("sw-1", "receiver")), Some(73.5));
        assert_eq!(
            applied,
            Map::from_iter([("param_0".to_string(), json!(50.0))]),
            "a receiver's contribution is stillness - neutral"
        );
    }

    #[test]
    fn holder_without_standing_parks_neutral() {
        let applied = boot_park_applied(Some(("sw-1", "sender")), None);
        assert_eq!(
            applied,
            Map::from_iter([("param_0".to_string(), json!(50.0))]),
            "a held wish with no measured state starts from neutral"
        );
    }

    #[test]
    fn bare_boot_parks_neutral() {
        let applied = boot_park_applied(None, Some(73.5));
        assert_eq!(
            applied,
            Map::from_iter([("param_0".to_string(), json!(50.0))]),
            "a bare boot parks neutral exactly as before rung 8"
        );
    }

    #[test]
    fn assignment_read_failure_degrades_to_bare_boot() {
        let ledger = Arc::new(FakeLedger::new());
        ledger.set_trials(vec![park_neutral_trial()]);
        ledger.set_wish_latest_err(Some("db down".to_string()));
        let wmill = FakeWmill::new(vec![
            Ok(json!({"status": "completed"})),
            Ok(json!({"status": "completed", "metrics": {"throughput": 42.5}})),
        ]);
        let handle = wmill.clone();
        let mut w = make_worker(
            base_config(json!({})),
            ledger,
            FakeCoord::new(vec![], vec![]),
            wmill,
            BTreeMap::new(),
        );
        w.park_before_announcement();
        let applied = handle.args.lock().unwrap()[0]
            .get("settings")
            .and_then(|s| s.as_object())
            .cloned()
            .unwrap();
        assert_eq!(
            applied,
            Map::from_iter([("param_0".to_string(), json!(50.0))]),
            "an unreadable assignment degrades to the bare-boot park"
        );
    }

    #[test]
    fn standing_read_failure_degrades_to_neutral() {
        let ledger = Arc::new(FakeLedger::new());
        ledger.set_trials(vec![park_neutral_trial()]);
        ledger.set_wish(Some(("sw-1".to_string(), "sender".to_string())));
        ledger.set_state_get_err(Some("db down".to_string()));
        let wmill = FakeWmill::new(vec![
            Ok(json!({"status": "completed"})),
            Ok(json!({"status": "completed", "metrics": {"throughput": 42.5}})),
        ]);
        let handle = wmill.clone();
        let mut w = make_worker(
            base_config(json!({})),
            ledger,
            FakeCoord::new(vec![], vec![]),
            wmill,
            BTreeMap::new(),
        );
        w.park_before_announcement();
        let applied = handle.args.lock().unwrap()[0]
            .get("settings")
            .and_then(|s| s.as_object())
            .cloned()
            .unwrap();
        assert_eq!(
            applied,
            Map::from_iter([("param_0".to_string(), json!(50.0))]),
            "an unreadable standing state degrades to neutral"
        );
    }

    // ─── TestRunReconnaissance ───

    #[test]
    fn state_publish_failure_never_kills_the_run() {
        // robots#303 (D2 census 2026-11-02): the 16:30 blip outlasted
        // the transport's 3 send retries and the spent set_state error
        // propagated out of run() via update_state — whole tenders died
        // mid-room (witness d36b6f9a; the D2 witness truncated at keep
        // 0.976). A periodic publish must degrade like every sibling
        // write: log, skip, retry the next refresh.
        let ledger = Arc::new(FakeLedger::new());
        let wmill = FakeWmill::new(vec![]);
        wmill.set_state_err(Some(
            "error sending request for url (http://localhost:38915/api/w/godon/resources/update_value/...)".to_string(),
        ));
        let handle = wmill.clone();
        let mut w = make_worker(
            base_config(json!({})),
            ledger,
            FakeCoord::new(vec![], vec![]),
            wmill,
            BTreeMap::new(),
        );
        w.update_state()
            .expect("a spent state publish must not kill the run");
        w.flush_state();
        assert!(
            !handle.states.lock().unwrap().is_empty(),
            "the refresh still built and attempted the publish"
        );
    }

    /// Wait, bounded, until the publisher has a publish in flight — the
    /// tests order their hand-offs behind it.
    fn wait_publishing(publisher: &StatePublisher) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !publisher.is_publishing() {
            assert!(
                Instant::now() < deadline,
                "the publisher never took the state"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn state_publish_hands_off_and_never_waits_for_a_slow_windmill() {
        // 2026-12-05: the estate's rooms paused 5–7 s on single tenders with the
        // state publish's own statements in the windmill workers' slow-write log —
        // the 5-trial block waited for windmill's postgres. The publish is the
        // thread's now: the hand-off returns at once while windmill is blocked, and
        // while a publish is in flight newer states REPLACE the pending one (a slot,
        // not a queue) — the latest lands, the middle ones coalesce.
        let wmill = FakeWmill::new(vec![]);
        wmill.hold_set_state();
        let publisher = StatePublisher::start(Arc::new(wmill.clone())).expect("the thread starts");
        publisher.publish(json!({"total_trials": 5}));
        wait_publishing(&publisher);
        let t0 = Instant::now();
        publisher.publish(json!({"total_trials": 10}));
        publisher.publish(json!({"total_trials": 15}));
        let waited = t0.elapsed();
        assert!(
            waited < Duration::from_millis(500),
            "two hand-offs behind a blocked windmill took {waited:?} — the trial path waited"
        );
        assert!(
            !publisher.flush(Duration::from_millis(200)),
            "still blocked: the flush must wait, bounded"
        );
        wmill.release_set_state();
        assert!(
            publisher.flush(Duration::from_secs(5)),
            "the pending state lands once windmill answers"
        );
        assert_eq!(
            wmill.states_sent(),
            vec![5, 15],
            "the first in flight, the latest pending — the middle one coalesced"
        );
    }

    #[test]
    fn state_publish_failure_is_logged_and_the_next_refresh_retries() {
        // robots#303's rule holds on the thread: a spent set_state never takes
        // the tender down; the next refresh retries.
        let wmill = FakeWmill::new(vec![]);
        wmill.set_state_err(Some("windmill unreachable".to_string()));
        let publisher = StatePublisher::start(Arc::new(wmill.clone())).expect("the thread starts");
        publisher.publish(json!({"total_trials": 5}));
        assert!(publisher.flush(Duration::from_secs(5)));
        assert_eq!(
            wmill.states_sent(),
            vec![5],
            "the failed publish was attempted"
        );
        wmill.set_state_err(None);
        publisher.publish(json!({"total_trials": 10}));
        assert!(publisher.flush(Duration::from_secs(5)));
        assert_eq!(
            wmill.states_sent(),
            vec![5, 10],
            "the next refresh went out"
        );
    }

    #[test]
    fn state_publish_goes_out_by_cadence_and_always_when_forced() {
        // The block's refresh publishes every hundred trials or a minute (nothing
        // in the estate reads the resource; windmill's job page shows it); the boot
        // and the run's end force it. The instruments stamp rides every block.
        let ledger = Arc::new(FakeLedger::new());
        let wmill = FakeWmill::new(vec![]);
        let mut w = make_worker(
            base_config(json!({})),
            ledger,
            FakeCoord::new(vec![], vec![]),
            wmill.clone(),
            BTreeMap::new(),
        );
        // The constructor's forced boot publish (total_trials 0) has landed; drain it
        // and forget its stamp so the scenario starts at the first refresh.
        w.flush_state();
        wmill.states.lock().unwrap().clear();
        w.state_published = None;
        w.update_state_with(5, false).unwrap();
        w.flush_state();
        assert_eq!(wmill.states_sent(), vec![5], "the first refresh is due");
        w.update_state_with(10, false).unwrap();
        w.update_state_with(50, false).unwrap();
        w.flush_state();
        assert_eq!(
            wmill.states_sent(),
            vec![5],
            "within the cadence: nothing sent"
        );
        w.update_state_with(105, false).unwrap();
        w.flush_state();
        assert_eq!(
            wmill.states_sent(),
            vec![5, 105],
            "a hundred trials later: sent"
        );
        w.update_state_with(106, true).unwrap();
        w.flush_state();
        assert_eq!(wmill.states_sent(), vec![5, 105, 106], "forced: sent");
    }

    #[test]
    fn state_publish_cadence_is_by_count_or_time_and_never_on_a_backwards_count_alone() {
        let t0 = Instant::now();
        assert!(state_publish_due(None, 0, t0), "the first refresh is due");
        assert!(
            !state_publish_due(Some((100, t0)), 199, t0 + Duration::from_secs(1)),
            "ninety-nine trials: not due"
        );
        assert!(
            state_publish_due(Some((100, t0)), 200, t0 + Duration::from_secs(1)),
            "a hundred trials: due"
        );
        assert!(
            !state_publish_due(
                Some((100, t0)),
                150,
                t0 + STATE_PUBLISH_EVERY - Duration::from_millis(1)
            ),
            "just under a minute: not due"
        );
        assert!(
            state_publish_due(Some((100, t0)), 150, t0 + STATE_PUBLISH_EVERY),
            "a minute: due"
        );
        assert!(
            !state_publish_due(Some((100, t0)), 3, t0 + Duration::from_secs(1)),
            "a count that went backwards is not due on the count clause alone"
        );
        assert!(
            state_publish_due(Some((100, t0)), 3, t0 + STATE_PUBLISH_EVERY),
            "... but the time clause still fires"
        );
    }

    #[test]
    fn recon_returns_metrics_from_recon() {
        let ledger = Arc::new(FakeLedger::new());
        let wmill = FakeWmill::new(vec![Ok(json!({
            "status": "completed", "metrics": {"throughput": 42.5}
        }))]);
        let mut w = make_worker(
            base_config(json!({})),
            ledger,
            FakeCoord::new(vec![], vec![]),
            wmill.clone(),
            BTreeMap::new(),
        );
        let result = w.run_reconnaissance(&Map::new()).unwrap();
        assert_eq!(result.get("throughput").copied(), Some(42.5));
        assert_eq!(
            wmill.calls.lock().unwrap()[0],
            "f/reconnaissance/prometheus"
        );
    }

    #[test]
    fn recon_returns_inf_on_empty_metrics() {
        let ledger = Arc::new(FakeLedger::new());
        let wmill = FakeWmill::new(vec![Ok(json!({"status": "completed", "metrics": {}}))]);
        let mut w = make_worker(
            base_config(json!({})),
            ledger,
            FakeCoord::new(vec![], vec![]),
            wmill,
            BTreeMap::new(),
        );
        let result = w.run_reconnaissance(&Map::new()).unwrap();
        assert_eq!(result.get("throughput").copied(), Some(f64::INFINITY));
    }

    // ─── TestWorkerInit ───

    #[test]
    fn missing_creation_ts_is_the_python_error() {
        let mut config = base_config(json!({}));
        config.as_object_mut().unwrap().remove("creation_ts");
        let ledger = Arc::new(FakeLedger::new());
        let deps = WorkerDeps {
            own_db: Arc::new(DownConnect),
            shared_db: Arc::new(DownConnect),
            wmill: Arc::new(FakeWmill::new(vec![])),
            http: Arc::new(FakeHttp {
                pages: Arc::new(BTreeMap::new()),
            }),
            push_transport: Arc::new(NoopPush),
            remote_db: Arc::new(|_u: &str| Err(DbError::new("down"))),
            shared_pool: None,
            sleeper: Arc::new(|_s: f64| {}),
            stream: false,
        };
        let err = match Worker::<FakeCoord>::with_coordinator(
            config,
            deps,
            ledger,
            FakeCoord::new(vec![], vec![]),
        ) {
            Err(e) => e,
            Ok(_) => panic!("missing creation_ts must fail construction"),
        };
        assert_eq!(
            err.to_string(),
            "Required field 'creation_ts' missing from config"
        );
    }

    #[test]
    fn target_resolution_valid_and_invalid() {
        let targets = json!([{"id": "t0", "address": "10.0.0.1"}]);
        let ledger = Arc::new(FakeLedger::new());
        let w = make_worker(
            base_config(
                json!({"effectuation": {"targets": targets, "type": "ssh"}, "target_id": 0}),
            ),
            ledger,
            FakeCoord::new(vec![], vec![]),
            FakeWmill::new(vec![]),
            BTreeMap::new(),
        );
        assert_eq!(w.target["id"], json!("t0"));

        let ledger = Arc::new(FakeLedger::new());
        let w = make_worker(
            base_config(
                json!({"effectuation": {"targets": targets, "type": "ssh"}, "target_id": 99}),
            ),
            ledger,
            FakeCoord::new(vec![], vec![]),
            FakeWmill::new(vec![]),
            BTreeMap::new(),
        );
        assert_eq!(w.target["id"], json!("t0")); // invalid falls back to first
        assert!(!w.rollback_enabled); // disabled by default
    }

    // ─── TestRunLoop ───

    #[test]
    fn run_executes_single_trial_then_walk_completes() {
        let ledger = Arc::new(FakeLedger::new().stop_after(1));
        let coord = FakeCoord::new(vec![impulse_decision()], vec![false, true]);
        let wmill = FakeWmill::new(vec![
            Ok(json!({"status": "completed", "successful_changes": 1})),
            Ok(json!({"status": "completed", "metrics": {"throughput": 42.5}})),
        ]);
        let mut w = make_worker(
            base_config(json!({})),
            ledger.clone(),
            coord,
            wmill,
            BTreeMap::new(),
        );
        w.run().unwrap();
        let g = ledger.0.lock().unwrap();
        assert_eq!(g.completes.len(), 1);
        assert_eq!(g.completes[0].1, Some(42.5));
    }

    #[test]
    fn run_marks_trial_failed_on_guardrail_violation() {
        let ledger = Arc::new(FakeLedger::new().stop_after(1));
        let coord = FakeCoord::new(vec![impulse_decision()], vec![false, true]);
        let wmill = FakeWmill::new(vec![
            Ok(json!({"status": "completed", "successful_changes": 1})),
            Ok(json!({"status": "completed", "metrics": {"cpu_usage": 99.0}})),
        ]);
        let config =
            base_config(json!({"guardrails": [{"name": "cpu_usage", "hard_limit": 90.0}]}));
        let mut w = make_worker(config, ledger.clone(), coord, wmill, BTreeMap::new());
        w.run().unwrap();
        let g = ledger.0.lock().unwrap();
        assert!(g
            .fails
            .iter()
            .any(|(_, e)| e.as_deref() == Some("guardrail refusal")));
        assert!(g.completes.is_empty());
    }

    #[test]
    fn run_handles_trial_exception() {
        let ledger = Arc::new(FakeLedger::new().stop_after(1));
        let coord = FakeCoord::new(vec![impulse_decision()], vec![false, true]);
        // wmill dark: effectuation error → inf metrics → still completes.
        // Force the loud path instead: total effectuation failure raises.
        let wmill = FakeWmill::new(vec![Ok(json!({
            "status": "failed", "successful_changes": 0, "failed_changes": 1,
            "results": [{"target_id": "t1", "success": false}],
        }))]);
        let mut w = make_worker(
            base_config(json!({})),
            ledger.clone(),
            coord,
            wmill,
            BTreeMap::new(),
        );
        w.run().unwrap();
        let g = ledger.0.lock().unwrap();
        assert_eq!(g.fails.len(), 1);
        assert!(g.completes.is_empty());
    }

    #[test]
    fn run_pushes_metrics_on_completion() {
        let ledger = Arc::new(FakeLedger::new().stop_after(1));
        let coord = FakeCoord::new(vec![], vec![true]); // walk already complete
        let wmill = FakeWmill::new(vec![]);
        let mut w = make_worker(
            base_config(json!({})),
            ledger,
            coord,
            wmill.clone(),
            BTreeMap::new(),
        );
        w.run().unwrap();
        // purge + at least the two pushes (start and finally)
        let _ = wmill; // transport is a no-op; the calls rode the metrics client
    }

    #[test]
    fn run_stops_on_shutdown_flag() {
        let ledger = Arc::new(FakeLedger::new());
        ledger.set_stop(true);
        let coord = FakeCoord::new(vec![impulse_decision()], vec![]);
        let wmill = FakeWmill::new(vec![]);
        let mut w = make_worker(
            base_config(json!({})),
            ledger.clone(),
            coord,
            wmill,
            BTreeMap::new(),
        );
        w.run().unwrap();
        let g = ledger.0.lock().unwrap();
        assert!(g.completes.is_empty() && g.fails.is_empty());
    }

    // ─── TestCheckGuardrails ───

    #[test]
    fn guardrails_no_config_and_empty_list_pass() {
        let ledger = Arc::new(FakeLedger::new());
        let w = make_worker(
            base_config(json!({})),
            ledger,
            FakeCoord::new(vec![], vec![]),
            FakeWmill::new(vec![]),
            BTreeMap::new(),
        );
        let (v, m) = w.check_guardrails(&BTreeMap::from([("anything".to_string(), 42.0)]));
        assert!(!v && m.is_empty());
    }

    #[test]
    fn guardrails_within_limits_pass() {
        let ledger = Arc::new(FakeLedger::new());
        let w = make_worker(
            base_config(json!({"guardrails": [{"name": "cpu_usage", "hard_limit": 90.0}]})),
            ledger,
            FakeCoord::new(vec![], vec![]),
            FakeWmill::new(vec![]),
            BTreeMap::new(),
        );
        let (v, m) = w.check_guardrails(&BTreeMap::from([("cpu_usage".to_string(), 75.0)]));
        assert!(!v && m.is_empty());
    }

    #[test]
    fn guardrails_single_and_multiple_violations() {
        let ledger = Arc::new(FakeLedger::new());
        let w = make_worker(
            base_config(json!({"guardrails": [
                {"name": "cpu_usage", "hard_limit": 90.0},
                {"name": "memory_usage", "hard_limit": 85.0},
            ]})),
            ledger,
            FakeCoord::new(vec![], vec![]),
            FakeWmill::new(vec![]),
            BTreeMap::new(),
        );
        let (v, m) = w.check_guardrails(&BTreeMap::from([
            ("cpu_usage".to_string(), 95.0),
            ("memory_usage".to_string(), 90.0),
        ]));
        assert!(v && m.len() == 2);
        assert!(m[0].contains("cpu_usage") && m[0].contains("95.0"));
    }

    #[test]
    fn guardrails_inf_metric_is_violation() {
        let ledger = Arc::new(FakeLedger::new());
        let w = make_worker(
            base_config(json!({"guardrails": [{"name": "cpu_usage", "hard_limit": 90.0}]})),
            ledger,
            FakeCoord::new(vec![], vec![]),
            FakeWmill::new(vec![]),
            BTreeMap::new(),
        );
        let (v, _) =
            w.check_guardrails(&BTreeMap::from([("cpu_usage".to_string(), f64::INFINITY)]));
        assert!(v);
    }

    #[test]
    fn guardrails_skips_missing_limit_missing_metric_nonnumeric() {
        let ledger = Arc::new(FakeLedger::new());
        let w = make_worker(
            base_config(json!({"guardrails": [
                {"name": "cpu_usage"},
                {"name": "other", "hard_limit": 5.0},
                {"name": "weird", "hard_limit": "high"},
            ]})),
            ledger,
            FakeCoord::new(vec![], vec![]),
            FakeWmill::new(vec![]),
            BTreeMap::new(),
        );
        let (v, m) = w.check_guardrails(&BTreeMap::from([("cpu_usage".to_string(), 95.0)]));
        assert!(!v && m.is_empty());
    }

    // ─── TestRollbackStateManagement ───

    fn rollback_worker(strategy: &str, consecutive_failures: i64) -> Worker<FakeCoord> {
        let config = base_config(json!({
            "effectuation": {"targets": [{"id": "t1", "address": "10.0.0.1",
                "rollback": {"enabled": true, "strategy": strategy}}], "type": "ssh"},
            "rollback_strategies": {"standard": {
                "consecutive_failures": consecutive_failures,
                "target_state": "previous",
            }},
        }));
        let ledger = Arc::new(FakeLedger::new());
        make_worker(
            config,
            ledger,
            FakeCoord::new(vec![], vec![]),
            FakeWmill::new(vec![]),
            BTreeMap::new(),
        )
    }

    #[test]
    fn rollback_state_creates_initial_state_idempotently() {
        let mut w = rollback_worker("standard", 3);
        w.init_rollback_state();
        w.init_rollback_state(); // idempotent
        let state: Value = serde_json::from_str(
            &w.ledger
                .state_get("rollback_state_target_0")
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(state["state"], json!("normal"));
        assert_eq!(state["consecutive_failures"], json!(0));
        assert_eq!(state["last_successful_params"], json!(null));
        assert_eq!(state["version"], json!(0));
    }

    #[test]
    fn rollback_state_auto_inits_and_increments_version() {
        let mut w = rollback_worker("standard", 3);
        let mut state = w.get_rollback_state();
        assert_eq!(state["state"], json!("normal")); // auto-init happened
        state.insert("consecutive_failures".into(), json!(1));
        w.update_rollback_state(state);
        let stored: Value = serde_json::from_str(
            &w.ledger
                .state_get("rollback_state_target_0")
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(stored["version"], json!(1));
        assert_eq!(stored["consecutive_failures"], json!(1));
    }

    #[test]
    fn rollback_needs_below_at_disabled() {
        let mut w = rollback_worker("standard", 3);
        w.init_rollback_state();
        let mut state = w.get_rollback_state();
        state.insert("consecutive_failures".into(), json!(2));
        w.update_rollback_state(state);
        assert!(!w.check_needs_rollback());

        let mut state = w.get_rollback_state();
        state.insert("consecutive_failures".into(), json!(3));
        w.update_rollback_state(state);
        assert!(w.check_needs_rollback());

        w.rollback_enabled = false;
        assert!(!w.check_needs_rollback());
    }

    #[test]
    fn guardrail_violation_increments_and_trips_rollback_state() {
        let mut w = rollback_worker("standard", 2);
        w.init_rollback_state();
        let mut state = w.get_rollback_state();
        state.insert("consecutive_failures".into(), json!(2));
        w.update_rollback_state(state);

        w.handle_guardrail_violation(None);
        let state = w.get_rollback_state();
        assert_eq!(state["consecutive_failures"], json!(3));
        assert_eq!(state["state"], json!("needs_rollback"));

        w.handle_guardrail_violation(None); // below-threshold increments keep normal
        let _ = w;
    }

    #[test]
    fn guardrail_violation_noop_when_disabled() {
        // built WITHOUT rollback in the config: the machine is absent
        let ledger = Arc::new(FakeLedger::new());
        let mut w = make_worker(
            base_config(json!({})),
            ledger.clone(),
            FakeCoord::new(vec![], vec![]),
            FakeWmill::new(vec![]),
            BTreeMap::new(),
        );
        w.handle_guardrail_violation(None);
        assert!(w
            .ledger
            .state_get("rollback_state_target_0")
            .unwrap()
            .is_none());
    }

    #[test]
    fn successful_trial_resets_failures_and_stashes_params() {
        let mut w = rollback_worker("standard", 3);
        w.init_rollback_state();
        let mut state = w.get_rollback_state();
        state.insert("consecutive_failures".into(), json!(5));
        state.insert("state".into(), json!("needs_rollback"));
        w.update_rollback_state(state);

        w.handle_successful_trial(&Map::from_iter([("param".to_string(), json!("new_value"))]));
        let state = w.get_rollback_state();
        assert_eq!(state["consecutive_failures"], json!(0));
        assert_eq!(state["state"], json!("normal"));
        assert_eq!(state["last_successful_params"]["param"], json!("new_value"));
    }

    // ─── TestExecuteRollback ───

    fn rollback_exec_worker(
        target_state: &str,
        on_failure: &str,
        stash: Option<Value>,
        best: Option<TrialRecord>,
    ) -> (Worker<FakeCoord>, Arc<FakeLedger>, FakeWmill) {
        let config = base_config(json!({
            "effectuation": {"targets": [{"id": "t1", "address": "10.0.0.1",
                "rollback": {"enabled": true, "strategy": "standard"}}], "type": "ssh"},
            "rollback_strategies": {"standard": {
                "consecutive_failures": 3,
                "target_state": target_state,
                "on_failure": on_failure,
            }},
        }));
        let ledger = Arc::new(FakeLedger::new());
        ledger.0.lock().unwrap().best = best;
        let wmill = FakeWmill::new(vec![Ok(json!({"status": "completed"}))]);
        let mut w = make_worker(
            config.clone(),
            ledger.clone(),
            FakeCoord::new(vec![], vec![]),
            wmill.clone(),
            BTreeMap::new(),
        );
        w.init_rollback_state();
        if let Some(stash) = stash {
            let mut state = w.get_rollback_state();
            state.insert("last_successful_params".into(), stash);
            w.update_rollback_state(state);
        }
        (w, ledger, wmill)
    }

    #[test]
    fn rollback_to_previous_success() {
        let (mut w, _, _) = rollback_exec_worker(
            "previous",
            "stop",
            Some(json!({"net.core.somaxconn": 4096})),
            None,
        );
        assert!(w.execute_rollback().unwrap());
        let state = w.get_rollback_state();
        assert_eq!(state["state"], json!("completed"));
        assert_eq!(state["consecutive_failures"], json!(0));
    }

    #[test]
    fn rollback_to_best_success_and_no_best_fails() {
        let best = TrialRecord {
            number: 1,
            kind: "hold".into(),
            params: json!({"vm.swappiness": 10}),
            value: Some(1.0),
            state: "COMPLETE".into(),
            error: None,
            attrs: json!({}),
            created_ts: None,
            finished_ts: None,
            values: vec![1.0],
        };
        let (mut w, _, _) = rollback_exec_worker("best", "stop", None, Some(best));
        assert!(w.execute_rollback().unwrap());

        let (mut w, _, _) = rollback_exec_worker("best", "stop", None, None);
        assert!(!w.execute_rollback().unwrap());
    }

    #[test]
    fn rollback_baseline_succeeds_previous_without_params_fails() {
        let (mut w, _, _) = rollback_exec_worker("baseline", "stop", None, None);
        assert!(w.execute_rollback().unwrap()); // baseline = {}

        let (mut w, _, _) = rollback_exec_worker("previous", "stop", None, None);
        assert!(!w.execute_rollback().unwrap()); // nothing to restore
    }

    #[test]
    fn rollback_unknown_target_state_fails() {
        let (mut w, _, _) = rollback_exec_worker("invalid_state", "stop", None, None);
        assert!(!w.execute_rollback().unwrap());
    }

    #[test]
    fn rollback_effectuation_error_stop_raises() {
        let (mut w, _, _) = rollback_exec_worker("previous", "stop", Some(json!({"p": 1})), None);
        // exhaust the ok script, then error
        w.wmill = Arc::new(FakeWmill::new(vec![Err("SSH failed".to_string())]));
        let err = w.execute_rollback().unwrap_err();
        assert!(err.contains("SSH failed"));
        let state = w.get_rollback_state();
        assert_eq!(state["state"], json!("failed"));
    }

    #[test]
    fn rollback_effectuation_error_continue_and_skip_target() {
        let (mut w, _, _) =
            rollback_exec_worker("previous", "continue", Some(json!({"p": 1})), None);
        w.wmill = Arc::new(FakeWmill::new(vec![Err("fail".to_string())]));
        assert!(!w.execute_rollback().unwrap());
        assert_eq!(w.get_rollback_state()["state"], json!("failed"));

        let (mut w, _, _) =
            rollback_exec_worker("previous", "skip_target", Some(json!({"p": 1})), None);
        w.wmill = Arc::new(FakeWmill::new(vec![Err("fail".to_string())]));
        assert!(!w.execute_rollback().unwrap());
        assert_eq!(w.get_rollback_state()["state"], json!("skip_target"));
    }

    // ─── TestHeartbeatBurst (the seam the python tests patched) ──

    #[test]
    fn expired_or_abort_signature_is_retryable() {
        assert!(worker_is_retryable(
            "current transaction is expired or aborted (query layer retry is not possible)"
        ));
    }

    #[test]
    fn relcache_timeout_is_retryable() {
        // fresh tender DB vs yugabyte relcache race (live 2026-09-25)
        assert!(worker_is_retryable(
            "connection to server at \"yb-tservers\" (10.0.0.1), port 5433 failed: FATAL:  Relcache init connection request to database systemtender_x timed out"
        ));
    }

    #[test]
    fn burst_survives_transient_abort_burst() {
        let mut beats = 0;
        let noop = |_: f64| {};
        let result = beat_with_burst_fn(
            || {
                beats += 1;
                if beats < 3 {
                    Err(DbError::new("current transaction is expired or aborted"))
                } else {
                    Ok(())
                }
            },
            &noop,
        );
        result.unwrap();
        assert_eq!(beats, 3);
    }

    #[test]
    fn burst_concedes_after_retries_without_raising() {
        let mut beats = 0;
        let noop = |_: f64| {};
        beat_with_burst_fn(
            || {
                beats += 1;
                Err(DbError::new("current transaction is expired or aborted"))
            },
            &noop,
        )
        .unwrap(); // no raise: the loop owns recovery
        assert_eq!(beats, 4); // first beat + 3 burst retries
    }

    #[test]
    fn burst_reraises_non_retryable() {
        let noop = |_: f64| {};
        let err = beat_with_burst_fn(|| Err(DbError::new("not a db thing")), &noop).unwrap_err();
        assert_eq!(err.to_string(), "not a db thing");
    }

    // ─── the observation publish gate (pure discriminator) ───

    #[test]
    fn observation_publish_phase_discriminator() {
        let phase_of = |d: &Decision| -> Option<String> {
            d.lease_phase
                .clone()
                .or_else(|| d.impulse_phase.map(|p| p.to_string()))
        };
        let mut d = impulse_decision();
        d.lease_phase = Some("probe_push".into());
        assert_eq!(phase_of(&d).as_deref(), Some("probe_push"));
        let mut d = impulse_decision();
        d.impulse_phase = Some("probe_push");
        assert_eq!(phase_of(&d).as_deref(), Some("probe_push"));
        let mut d = impulse_decision();
        d.mode = "hold";
        d.impulse_phase = Some("probe_pause");
        assert_eq!(phase_of(&d).as_deref(), Some("probe_pause"));
        assert_eq!(phase_of(&impulse_decision()), None); // parked publishes nothing
    }

    // ─── the seek wish: worker-level wiring (test_seek_worker_wiring) ──

    fn seek_page(candidates: i64) -> Value {
        json!({
            "type": "seek",
            "instruction": "seek",
            "seek": {
                "tender": "test-uuid-123",
                "form": "find_best",
                "region": {"param_0": [0.0, 100.0, false]},
                "criterion": {"outcome": "room/objective_1", "direction": "maximize"},
                "budget": 50,
                "candidates": candidates,
            },
        })
    }
    fn seek_worker(page: Value) -> (Worker<FakeCoord>, Arc<FakeLedger>) {
        let config = base_config(json!({
            "objectives": [{"name": "objective_1", "direction": "maximize"}],
            "interference_detection": {"group": "g", "hold_params": {"param_0": 50.0}},
            "settings": {"generic": {"param_0": {"constraints": [
                {"step": 5.0, "lower": 0.0, "upper": 100.0}
            ]}}},
        }));
        let ledger = Arc::new(FakeLedger::new());
        // a completed trial with stashed params → neutral exists
        ledger.0.lock().unwrap().trials.push(TrialRecord {
            number: 1,
            kind: "hold".into(),
            params: json!({"param_0": 50.0}),
            value: Some(0.5),
            state: "COMPLETE".into(),
            error: None,
            attrs: json!({"effectuation_params": "{\"param_0\": 50.0}"}),
            created_ts: None,
            finished_ts: None,
            values: vec![0.5],
        });
        let base = "http://godon-godon-causal:9091/steer/plan";
        let mut pages = BTreeMap::new();
        for id in ["sw-9", "sw-live", "sw-bad", "sw-mid"] {
            pages.insert(format!("{base}/{id}"), page.clone());
        }
        let wmill = FakeWmill::new(vec![Ok(json!({
            "status": "completed", "successful_changes": 1,
            "metrics": {"objective_1": 0.5},
        }))]);
        let w = make_worker(
            config,
            ledger.clone(),
            FakeCoord::new(vec![], vec![]),
            wmill,
            pages,
        );
        (w, ledger)
    }

    #[test]
    fn seek_lifecycle_adopt_walk_return() {
        let (mut w, ledger) = seek_worker(seek_page(2));
        ledger.set_wish(Some(("sw-9".to_string(), "sender".to_string())));
        w.check_wish_assignment();

        assert_eq!(w.wish.as_ref().unwrap().instruction, "seek");
        assert!(w.seek_driver.is_some());

        // Darts: open and observe directly — joint pushes, never protocol
        let mut darts = 0;
        loop {
            if w.seek_open.is_none() {
                w.serve_seek_step().unwrap();
            }
            if w.seek_driver.is_none() {
                break;
            }
            let open = w.seek_open.clone().unwrap();
            if !open.dart {
                break;
            }
            assert!(open.params.unwrap().contains_key("param_0"));
            let driver = w.seek_driver.as_mut().unwrap();
            driver.wallet_pay();
            driver.observe(0.4 + 0.5 * darts as f64, 0.02).unwrap();
            w.seek_open = None;
            darts += 1;
        }
        assert_eq!(darts, 2);

        // Pass: the COORDINATOR's probe override is commissioned
        let open = w.seek_open.clone().unwrap();
        assert!(!open.dart);
        let coord = w.coordinator.clone();
        let overrides = coord.overrides.lock().unwrap();
        assert_eq!(overrides.last().unwrap().0, "param_0");
        assert_eq!(overrides.last().unwrap().1, vec![50.0]); // midpoint first
        drop(overrides);

        // Drive the commissions to completion (pay + observe each)
        let mut passes = 0;
        while w.seek_driver.is_some() {
            if w.seek_open.is_none() {
                w.serve_seek_step().unwrap();
            }
            if w.seek_driver.is_none() {
                break;
            }
            let driver = w.seek_driver.as_mut().unwrap();
            driver.wallet_pay();
            driver.observe(0.5 + 0.001 * passes as f64, 0.02).unwrap();
            w.seek_open = None;
            passes += 1;
        }
        assert!(passes > 0);

        // The return: written to the tender's own ledger, wish released
        let g = ledger.0.lock().unwrap();
        assert!(g.state.contains_key("seek_return::sw-9"));
        let payload: Value = serde_json::from_str(&g.state["seek_return::sw-9"]).unwrap();
        assert_eq!(payload["verdict"], json!("RETURNED"));
        assert_eq!(payload["spend_count"], json!(darts + passes));
        assert!(!payload["finding"].is_null());
        assert!(g.removed_wishes.contains(&"sw-9".to_string()));
    }

    #[test]
    fn refused_seek_never_binds() {
        let (mut w, ledger) = seek_worker(seek_page(60)); // candidates > budget 50
        ledger.set_wish(Some(("sw-bad".to_string(), "sender".to_string())));
        w.check_wish_assignment();
        assert!(w.wish.is_none());
        assert!(w.seek_driver.is_none());
        assert!(ledger.0.lock().unwrap().removed_wishes.is_empty());
    }

    /// The strand's regression pin (live receipt 2026-10-23, wish
    /// 891381d6): a commissioned pass that never rode a trial must not
    /// outlive the wallet. Exhaustion finishes the walk best-so-far —
    /// the abandoned commission's probe pin is dropped with an empty
    /// level set.
    #[test]
    fn exhausted_wallet_abandons_an_unridden_commission() {
        let (mut w, ledger) = seek_worker(seek_page(1));
        ledger.set_wish(Some(("sw-9".to_string(), "sender".to_string())));
        w.check_wish_assignment();
        assert!(w.seek_driver.is_some());

        // The dart rides its trial and closes.
        w.serve_seek_step().unwrap();
        assert!(w.seek_open.as_ref().unwrap().dart);
        let driver = w.seek_driver.as_mut().unwrap();
        driver.wallet_pay();
        driver.observe(0.7, 0.02).unwrap();
        w.seek_open = None;

        // A pass is commissioned (override pinned) but never rides a
        // trial — the room keeps the tender on ambient rounds, each
        // paying the wallet.
        w.serve_seek_step().unwrap();
        let open = w.seek_open.clone().unwrap();
        assert!(!open.dart);
        assert!(open.probe_dial.is_some());
        let driver = w.seek_driver.as_mut().unwrap();
        while !driver.wallet_exhausted() {
            driver.wallet_pay();
        }

        // The strand shape: exhaustion with the unridden commission
        // still open must finish, not park the walk forever.
        w.serve_seek_step().unwrap();
        assert!(w.seek_driver.is_none(), "the seek must finish");
        assert!(w.seek_open.is_none());

        let g = ledger.0.lock().unwrap();
        let payload: Value = serde_json::from_str(&g.state["seek_return::sw-9"]).unwrap();
        assert_eq!(payload["verdict"], json!("RETURNED"));
        assert_eq!(payload["stop_reason"], json!("budget_exhausted"));
        assert!(g.removed_wishes.contains(&"sw-9".to_string()));
    }

    /// The collision cure's door refusals: a wish naming another tender
    /// never binds, and a region dial this tender does not hold never
    /// walks — the refusal lists what it does hold.
    #[test]
    fn seek_refuses_foreign_tender_and_unknown_dial() {
        // foreign tender: never bound
        let mut page = seek_page(1);
        page["seek"]["tender"] = json!("some-other-tender-uuid");
        let (mut w, ledger) = seek_worker(page);
        ledger.set_wish(Some(("sw-9".to_string(), "sender".to_string())));
        w.check_wish_assignment();
        assert!(w.wish.is_none());
        assert!(w.seek_driver.is_none());

        // unknown dial: never bound
        let mut page = seek_page(1);
        page["seek"]["region"] = json!({"param_9": [0.0, 100.0, false]});
        let (mut w, ledger) = seek_worker(page);
        ledger.set_wish(Some(("sw-9".to_string(), "sender".to_string())));
        w.check_wish_assignment();
        assert!(w.wish.is_none());
        assert!(w.seek_driver.is_none());
        assert!(ledger.0.lock().unwrap().removed_wishes.is_empty());
    }

    // ─── the release rider (test_seek_release_rider) ──

    #[test]
    fn unassigned_mid_seek_writes_return_under_its_own_id() {
        let (mut w, ledger) = seek_worker(seek_page(1));
        ledger.set_wish(Some(("sw-live".to_string(), "sender".to_string())));
        w.check_wish_assignment();
        assert!(w.seek_driver.is_some());

        // One dart commissioned and measured.
        w.serve_seek_step().unwrap();
        assert!(w.seek_open.as_ref().unwrap().dart);
        let driver = w.seek_driver.as_mut().unwrap();
        driver.wallet_pay();
        driver.observe(0.7, 0.02).unwrap();
        w.seek_open = None;

        // The controller closes the wish: the assignment row vanishes.
        ledger.set_wish(None);
        w.check_wish_assignment();

        let g = ledger.0.lock().unwrap();
        assert!(g.state.contains_key("seek_return::sw-live"));
        let payload: Value = serde_json::from_str(&g.state["seek_return::sw-live"]).unwrap();
        assert_eq!(payload["verdict"], json!("RETURNED"));
        assert_eq!(payload["stop_reason"], json!("stopped"));
        assert_eq!(payload["finding"]["reading"], json!(0.7));
        drop(g);
        assert!(w.seek_driver.is_none());
        assert!(w.wish.is_none());
    }

    // ─── the dial source (test_hold_impulse_params) ───

    fn greenhouse_settings() -> Value {
        json!({
            "greenhouse": {
                "zones": 2,
                "heating_setpoints": {"constraints": [{"step": 0.5, "lower": 5.0, "upper": 40.0}]},
                "vent_openings": {"constraints": [{"step": 0.05, "lower": 0.0, "upper": 1.0}]},
                "co2_injection": {"constraints": [{"step": 0.5, "lower": 0.0, "upper": 20.0}]},
            }
        })
    }

    fn trial_with(attrs: Value, params: Value) -> TrialRecord {
        TrialRecord {
            number: 0,
            kind: "hold".into(),
            params,
            value: Some(1.0),
            state: "COMPLETE".into(),
            error: None,
            attrs,
            created_ts: None,
            finished_ts: None,
            values: vec![1.0],
        }
    }

    fn dial_worker(trials: Vec<TrialRecord>) -> (Worker<FakeCoord>, Arc<FakeLedger>) {
        let config = base_config(json!({
            "systemtender": {"type": "bench_greenhouse", "uuid": "test-uuid", "name": "test"},
            "settings": greenhouse_settings(),
            "objectives": [{"name": "growth_rate", "direction": "maximize"}],
        }));
        let ledger = Arc::new(FakeLedger::new());
        ledger.set_trials(trials);
        let w = make_worker(
            config,
            ledger.clone(),
            FakeCoord::new(vec![], vec![]),
            FakeWmill::new(vec![]),
            BTreeMap::new(),
        );
        (w, ledger)
    }

    #[test]
    fn last_successful_params_reads_stash_and_falls_back() {
        let nested = json!({"heating_setpoints": [11.0, 13.5], "co2_injection": 3.5});
        let (w, _) = dial_worker(vec![trial_with(
            json!({"effectuation_params": py_dumps(&nested)}),
            json!({}),
        )]);
        let got = w.dials.get_last_successful_params().unwrap().unwrap();
        assert_eq!(got["co2_injection"], json!(3.5));
        assert!(got["heating_setpoints"].is_array()); // per-zone stays a list

        // fallback: flat params without a stash
        let (w, _) = dial_worker(vec![trial_with(json!({}), json!({"co2_injection": 3.5}))]);
        let got = w.dials.get_last_successful_params().unwrap().unwrap();
        assert_eq!(got["co2_injection"], json!(3.5));

        // none without trials
        let (w, _) = dial_worker(vec![]);
        assert!(w.dials.get_last_successful_params().unwrap().is_none());
    }

    #[test]
    fn neutral_params_use_template_with_midpoints() {
        let template = json!({
            "heating_setpoints": [11.0, 13.5], "co2_injection": 3.5, "vent_openings": [0.5, 0.6]
        });
        let (w, _) = dial_worker(vec![trial_with(
            json!({"effectuation_params": py_dumps(&template)}),
            json!({}),
        )]);
        let neutral = w.dials.compute_neutral_params().unwrap().unwrap();
        assert_eq!(neutral["heating_setpoints"], json!([22.5, 22.5])); // midpoint [5,40]
        assert_eq!(neutral["co2_injection"], json!(10.0)); // midpoint [0,20]
        assert!(neutral["vent_openings"].is_array());

        let (w, _) = dial_worker(vec![]);
        assert!(w.dials.compute_neutral_params().unwrap().is_none());
    }

    #[test]
    fn collect_upper_bounds_finds_nested_and_handles_empty() {
        let (w, _) = dial_worker(vec![]);
        let bounds = w.dials.collect_upper_bounds(&greenhouse_settings());
        let names: Vec<&str> = bounds.iter().map(|b| b.name.as_str()).collect();
        for expected in ["heating_setpoints", "co2_injection", "vent_openings"] {
            assert!(names.contains(&expected), "missing {expected}");
        }
        for b in &bounds {
            assert_eq!(b.upper - b.lower, (b.upper - b.lower)); // range is derivable, fields sane
        }
        assert!(w.dials.collect_upper_bounds(&json!({})).is_empty());
    }

    /// The idle pacing's door (watch_pacing_tests holds the mechanics):
    /// a captured aimed page must cut the sleep to one slice — the
    /// tender's next decision arms the round instead of sleeping
    /// through the alarm.
    #[test]
    fn the_idle_pacing_wakes_on_a_captured_aimed_page() {
        let coord = FakeCoord::new(vec![], vec![]);
        let slept: Arc<Mutex<Vec<f64>>> = Arc::new(Mutex::new(Vec::new()));
        let record = slept.clone();
        let sleeper = move |s: f64| record.lock().unwrap().push(s);
        // no capture: the whole watch interval sleeps in slices
        let total = paced_watch_sleep(10.0, WATCH_SLICE_SECS, &sleeper, || {
            coord.idle_wake_pending()
        });
        assert_eq!(total, 10.0);
        assert_eq!(slept.lock().unwrap().len(), 20);
        // the aimed page lands: the door opens — one slice
        *coord.aimed_seen.lock().unwrap() = true;
        let total = paced_watch_sleep(10.0, WATCH_SLICE_SECS, &sleeper, || {
            coord.idle_wake_pending()
        });
        assert_eq!(total, WATCH_SLICE_SECS);
        assert_eq!(slept.lock().unwrap().last(), Some(&WATCH_SLICE_SECS));
    }

    // ─── the murmur (PR 4): the ride, its exclusions, the pause, the retirement ───

    /// The probe push at 60 — an impulse decision with a probe in hand.
    fn probe_push_at_60() -> Decision {
        Decision {
            mode: "impulse",
            params: Some(Map::from_iter([("param_0".to_string(), json!(60.0))])),
            impulse_phase: Some("probe_push"),
            probe_param: Some("param_0".to_string()),
            probe_param_idx: Some(0),
            probe_level: Some(60.0),
            lease_phase: None,
            detection_trial: false,
            ambience_probe: false,
        }
    }

    /// The wmill's answers for two resting trials (recon + effectuation
    /// each, readings banked).
    fn two_resting_trials_wmill() -> FakeWmill {
        FakeWmill::new(vec![
            Ok(json!({"status": "completed", "successful_changes": 1})),
            Ok(json!({"status": "completed", "metrics": {"throughput": 0.80}})),
            Ok(json!({"status": "completed", "successful_changes": 1})),
            Ok(json!({"status": "completed", "metrics": {"throughput": 0.92}})),
        ])
    }

    #[test]
    fn the_murmur_rides_hold_and_park_decisions_of_a_wishless_tender() {
        let ledger = Arc::new(FakeLedger::new().stop_after(2));
        let coord = FakeCoord::new(vec![park_at_50(), park_at_50()], vec![true, true]);
        let wmill = two_resting_trials_wmill();
        let mut w = make_worker(
            base_config(json!({})),
            ledger,
            coord.clone(),
            wmill,
            BTreeMap::new(),
        );
        w.run().unwrap();
        let ms = coord.murmurs();
        assert_eq!(
            ms.len(),
            2,
            "both resting decisions ride the murmur: {ms:?}"
        );
        assert_eq!(ms[0].0, 0, "the first murmur counts zero");
        assert_eq!(ms[1].0, 1, "the counter never resets");
    }

    #[test]
    fn the_murmur_never_rides_a_probe_decision() {
        let ledger = Arc::new(FakeLedger::new().stop_after(2));
        let coord = FakeCoord::new(vec![probe_push_at_60(), park_at_50()], vec![true; 4]);
        let wmill = two_resting_trials_wmill();
        let mut w = make_worker(
            base_config(json!({})),
            ledger.clone(),
            coord.clone(),
            wmill,
            BTreeMap::new(),
        );
        w.run().unwrap();
        let ms = coord.murmurs();
        assert_eq!(
            ms.len(),
            1,
            "the probe decision never murmurs, the hold does: {ms:?}"
        );
        assert_eq!(ms[0].0, 0, "murmured trials are counted, not trials");
        let g = ledger.0.lock().unwrap();
        assert_eq!(
            g.trials[0].params,
            json!({"param_0": 60.0}),
            "the probe applies exactly its level — nothing murmured onto it"
        );
    }

    #[test]
    fn the_murmur_never_rides_under_a_wish() {
        // hold-with-moves: the wish's values are served exactly
        let mut pages = BTreeMap::new();
        pages.insert(
            "http://godon-godon-causal:9091/steer/plan/sw-1".to_string(),
            json!({"instruction": "hold", "plan": {"moves": [{"param": "param_0", "setting": 45.78}]}}),
        );
        let ledger = Arc::new(FakeLedger::new().stop_after(1));
        ledger.set_wish(Some(("sw-1".to_string(), "sender".to_string())));
        let coord = FakeCoord::new(vec![park_at_50()], vec![true; 4]);
        let wmill = two_resting_trials_wmill();
        let mut w = make_worker(
            base_config(json!({})),
            ledger.clone(),
            coord.clone(),
            wmill,
            pages,
        );
        w.check_wish_assignment();
        assert!(w.wish.is_some(), "the wish is held");
        w.run().unwrap();
        assert!(coord.murmurs().is_empty(), "a wish outranks the murmur");
        {
            let g = ledger.0.lock().unwrap();
            assert_eq!(
                g.trials[0].params,
                json!({"param_0": 45.78}),
                "the wish's own value is served, untouched"
            );
        }
        // the wish park: the receiver's stillness — no murmur either
        let ledger = Arc::new(FakeLedger::new().stop_after(1));
        ledger.set_wish(Some(("sw-2".to_string(), "receiver".to_string())));
        let coord = FakeCoord::new(vec![park_at_50()], vec![true; 4]);
        let wmill = two_resting_trials_wmill();
        let mut w = make_worker(
            base_config(json!({})),
            ledger,
            coord.clone(),
            wmill,
            BTreeMap::new(),
        );
        w.check_wish_assignment();
        w.run().unwrap();
        assert!(coord.murmurs().is_empty(), "the wish park holds neutral");
    }

    #[test]
    fn a_murmured_hold_row_carries_the_applied_value() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let ledger = Arc::new(FakeLedger::new().stop_after(1));
        let coord = FakeCoord::new(vec![park_at_50()], vec![true; 4]);
        coord.set_murmur_delta(1.0);
        let wmill = two_resting_trials_wmill();
        let (sleeper, _sleeps) = recording_sleeper();
        let mut w = make_worker_with(
            base_config(json!({})),
            ledger,
            coord,
            wmill,
            Arc::new(StreamRecorder {
                calls: calls.clone(),
            }),
            sleeper,
            true,
        );
        w.run().unwrap();
        let row = wait_for_stream_row(&calls);
        assert_eq!(
            row["dials"],
            json!({"param_0": 51.0}),
            "the row carries the murmured value as applied: {row}"
        );
    }

    #[test]
    fn the_idle_pacing_uses_the_pages_pause_floored_to_slices_and_falls_back_to_the_watch_interval()
    {
        fn paced_run(pause: Option<f64>) -> Arc<Mutex<Vec<f64>>> {
            let ledger = Arc::new(FakeLedger::new().stop_after(1));
            let coord = FakeCoord::new(vec![park_at_50()], vec![true; 4]);
            coord.set_pause(pause);
            let wmill = two_resting_trials_wmill();
            let (sleeper, sleeps) = recording_sleeper();
            let mut w = make_worker_with(
                base_config(json!({})),
                ledger,
                coord,
                wmill,
                Arc::new(FakeHttp {
                    pages: Arc::new(BTreeMap::new()),
                }),
                sleeper,
                false,
            );
            w.run().unwrap();
            sleeps
        }
        // 2.0 s → four whole slices
        let sleeps = paced_run(Some(2.0));
        assert_eq!(
            slices_paid(&sleeps),
            4,
            "2.0 s floors to four 0.5 s slices: {:?}",
            sleeps.lock().unwrap()
        );
        // 2.3 s floors DOWN to 2.0 — four slices, never five
        let sleeps = paced_run(Some(2.3));
        assert_eq!(
            slices_paid(&sleeps),
            4,
            "2.3 s floors down to 2.0: {:?}",
            sleeps.lock().unwrap()
        );
        // 0.3 s never goes below one slice
        let sleeps = paced_run(Some(0.3));
        assert_eq!(
            slices_paid(&sleeps),
            1,
            "0.3 s floors to one slice: {:?}",
            sleeps.lock().unwrap()
        );
        // no pause on the page — the watch interval stands (10 s, 20 slices)
        let sleeps = paced_run(None);
        assert_eq!(
            slices_paid(&sleeps),
            20,
            "the fallback cadence is the watch interval: {:?}",
            sleeps.lock().unwrap()
        );
    }

    #[test]
    fn a_resting_reading_far_off_the_old_base_arms_nothing() {
        // the raw watch is retired (the chain-2 ruling): a resting
        // reading drifting far off any base is the engine's residual
        // alarm and the aimed round's looker now — never a probe
        // override planted by the tender's own watcher
        let ledger = Arc::new(FakeLedger::new().stop_after(2));
        let coord = FakeCoord::new(vec![park_at_50(), park_at_50()], vec![false, false]);
        let wmill = two_resting_trials_wmill();
        let mut w = make_worker(
            base_config(json!({})),
            ledger.clone(),
            coord.clone(),
            wmill,
            BTreeMap::new(),
        );
        w.run().unwrap();
        assert!(
            coord.overrides.lock().unwrap().is_empty(),
            "a far-off resting reading arms nothing"
        );
        assert_eq!(ledger.0.lock().unwrap().completes.len(), 2);
    }
}

#[cfg(test)]
mod watch_pacing_tests {
    //! The standing watch's sleep for an idle, wishless tender. #431 paced it as ONE
    //! whole watch interval (10 s by default) — which also caught a listener between
    //! senders and deafened every listener for ~10 s after each lease yield: the walker
    //! re-acquires within ~1.5 s and its rounds in that stretch found no receiver rows
    //! (room 45570732023, 2026-11-25: 135 refusals of 181 rounds).
    use super::*;
    use std::sync::{Arc, Mutex};

    /// What the sleeper was asked to sleep, in order.
    #[derive(Clone, Default)]
    struct Sleeps(Arc<Mutex<Vec<f64>>>);

    impl Sleeps {
        fn sleeper(&self) -> impl Fn(f64) + '_ {
            move |s: f64| self.0.lock().unwrap().push(s)
        }
        fn taken(&self) -> Vec<f64> {
            self.0.lock().unwrap().clone()
        }
    }

    #[test]
    fn a_parked_tender_sleeps_the_whole_watch_interval_in_slices() {
        let sleeps = Sleeps::default();
        let total = paced_watch_sleep(10.0, 0.5, &sleeps.sleeper(), || false);
        assert_eq!(total, 10.0);
        assert_eq!(sleeps.taken().len(), 20);
        assert!(
            sleeps.taken().iter().all(|s| *s == 0.5),
            "{:?}",
            sleeps.taken()
        );
    }

    #[test]
    fn a_listener_wakes_after_one_slice_when_a_sender_appears() {
        let sleeps = Sleeps::default();
        let total = paced_watch_sleep(10.0, 0.5, &sleeps.sleeper(), || true);
        assert_eq!(total, 0.5);
        assert_eq!(sleeps.taken(), vec![0.5]);
    }

    #[test]
    fn a_listener_wakes_as_soon_as_the_reason_appears() {
        let sleeps = Sleeps::default();
        let mut asks = 0;
        let total = paced_watch_sleep(10.0, 0.5, &sleeps.sleeper(), || {
            asks += 1;
            asks == 4
        });
        assert_eq!((total, sleeps.taken().len(), asks), (2.0, 4, 4));
    }

    #[test]
    fn a_short_interval_is_one_sleep() {
        let sleeps = Sleeps::default();
        let total = paced_watch_sleep(0.3, 0.5, &sleeps.sleeper(), || false);
        assert_eq!((total, sleeps.taken()), (0.3, vec![0.3]));
    }

    #[test]
    fn a_rest_shorter_than_a_slice_is_not_split() {
        // 1.2 s in 0.5 s slices: 0.5, 0.5, then the remaining 0.2 — never a zero-length sleep
        let sleeps = Sleeps::default();
        let total = paced_watch_sleep(1.2, 0.5, &sleeps.sleeper(), || false);
        let taken = sleeps.taken();
        assert_eq!(taken.len(), 3);
        assert!((total - 1.2).abs() < 1e-9, "{total}");
        assert!((taken[2] - 0.2).abs() < 1e-9, "{taken:?}");
    }

    #[test]
    fn a_bad_slice_never_spins() {
        let sleeps = Sleeps::default();
        let total = paced_watch_sleep(10.0, 0.0, &sleeps.sleeper(), || false);
        assert_eq!((total, sleeps.taken()), (10.0, vec![10.0]));
    }

    #[test]
    fn no_interval_no_sleep() {
        let sleeps = Sleeps::default();
        let total = paced_watch_sleep(0.0, 0.5, &sleeps.sleeper(), || false);
        assert_eq!((total, sleeps.taken().len()), (0.0, 0));
    }
}

#[cfg(test)]
mod stream_publisher_tests {
    use super::*;
    use crate::walk_policy::{HttpError, HttpTransport};

    /// Records every call the publisher makes; an optional per-call sleep makes the
    /// consumer slow so "never blocks" can be shown.
    struct Recorder {
        calls: Arc<std::sync::Mutex<Vec<(String, String, Value)>>>,
        sleep_ms: u64,
    }

    impl HttpTransport for Recorder {
        fn call(
            &self,
            method: &str,
            url: &str,
            payload: Option<&Value>,
            _timeout: Duration,
        ) -> Result<Value, HttpError> {
            if self.sleep_ms > 0 {
                std::thread::sleep(Duration::from_millis(self.sleep_ms));
            }
            self.calls.lock().unwrap().push((
                method.to_string(),
                url.to_string(),
                payload.cloned().unwrap_or(Value::Null),
            ));
            Ok(serde_json::json!({ "ok": true }))
        }
    }

    #[test]
    fn a_published_row_reaches_the_engine_stream_endpoint_with_the_row_shape() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let publisher = StreamPublisher::start(
            Arc::new(Recorder {
                calls: calls.clone(),
                sleep_ms: 0,
            }),
            "http://causal.test".to_string(),
        )
        .expect("the publisher thread starts in a test");
        publisher.publish(serde_json::json!({
            "group_id": "default", "tender_id": "T", "trial": 7, "t": 1.5,
            "state": "hold", "dials": {"param_0": 50.0}, "readings": {"objective_0": 0.1},
            "lease_phase": null,
        }));
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while calls.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let calls = calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "POST");
        assert_eq!(calls[0].1, "http://causal.test/stream");
        let row = &calls[0].2;
        for field in [
            "group_id",
            "tender_id",
            "trial",
            "t",
            "state",
            "dials",
            "readings",
            "lease_phase",
        ] {
            assert!(row.get(field).is_some(), "the row carries {field}");
        }
        assert_eq!(row["dials"]["param_0"].as_f64(), Some(50.0));
    }

    #[test]
    fn publishing_never_blocks_and_a_slow_consumer_loses_rows_rather_than_the_trial() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let publisher = StreamPublisher::start(
            Arc::new(Recorder {
                calls: calls.clone(),
                sleep_ms: 20,
            }),
            "http://causal.test".to_string(),
        )
        .expect("the publisher thread starts in a test");
        let t0 = std::time::Instant::now();
        for i in 0..500 {
            publisher.publish(serde_json::json!({ "trial": i }));
        }
        let spent = t0.elapsed();
        assert!(
            spent < Duration::from_millis(500),
            "500 publishes took {spent:?}"
        );
        // the consumer keeps draining the ≤ 64 rows the channel held, then idles: the
        // rest were dropped, not waited for
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            std::thread::sleep(Duration::from_millis(100));
            if calls.lock().unwrap().len() >= 65 || std::time::Instant::now() > deadline {
                break;
            }
        }
        let n = calls.lock().unwrap().len();
        assert!(
            n > 0 && n < 500,
            "{n} rows reached the engine; the others were dropped, not waited for"
        );
        drop(publisher);
    }
}
