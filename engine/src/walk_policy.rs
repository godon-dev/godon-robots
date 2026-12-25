//! Stateless walk policy over causal's notebook page — the port of
//! `engine/walk_policy.py`.
//!
//! The walk is a pure function of the view causal reports — no RAM plan,
//! nothing to lose at invocation boundaries (the seed-48 amnesia defect).
//! Each step: fetch the notebook page for the param; honor the anchor
//! prefix; otherwise steer to the midpoint of the highest-priced unresolved
//! bracket across ALL curves of the param (listeners + self), each price
//! judged against its own bars (jump x width vs the gap's own endpoint
//! fuzz). Nothing priced above its bar -> the param is done at this floor.
//!
//! Deterministic tie-breaks for equal prices: wider bracket, then closer to
//! the range center, then higher level. All-equal prices degrade to a
//! geometric sweep — the safe fallback.
//!
//! The aimed round: while a residual alarm on a dial stands, the notebook
//! page carries `aimed` — the alarm's three re-measure levels — and the
//! policy holds the captures per dial for the coordinator to arm through
//! the override seam (the same door a wish's remeasure uses). LIMIT: the
//! capture rides the reads the walk already makes — no extra page read —
//! so a tender of several dials sees the aimed page when the rota reaches
//! that dial (within N blocks); on the bench (one dial per tender) at the
//! next boundary; and a plain page clears only its own dial's capture.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use serde_json::Value;

use crate::coverage_walk::{round9, Bounds, ParamWalkStatus};

pub type BTreeStatus = std::collections::BTreeMap<String, ParamWalkStatus>;

/// The notebook page could not be read THIS call — transient class
/// only (timeout, connection refused/reset). A wrong page (HTTP error
/// status) stays loud: that is a config break, not a blip.
#[derive(Debug, Clone, PartialEq)]
pub enum WalkError {
    /// transient — the caller retries next trial (park, never die)
    Unavailable(String),
    /// HTTP error status or malformed page — the invocation dies
    /// loudly, exactly like the python's uncaught HTTPError/KeyError
    Loud(String),
}

impl std::fmt::Display for WalkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WalkError::Unavailable(m) => write!(f, "view unavailable: {m}"),
            WalkError::Loud(m) => write!(f, "walk error: {m}"),
        }
    }
}

/// How the notebook is reached. One mechanism behind both users (the
/// walk's fixed 2s view read and the coordinator's adaptive-timeout
/// calls): `call(method, url, payload, timeout)`.
///
/// Error classes mirror urllib's split the python leans on:
/// [`HttpError::Status`] = HTTPError (a wrong page — loud),
/// [`HttpError::Dark`] = timeouts/refused/reset (transient — dark).
#[derive(Debug, Clone, PartialEq)]
pub enum HttpError {
    Status(u16),
    Dark(String),
}

pub trait HttpTransport: Send + Sync {
    fn call(
        &self,
        method: &str,
        url: &str,
        payload: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value, HttpError>;
}

/// The production transport: reqwest blocking, the sequential body's
/// own cadence. A 2 s guard on view reads is the caller's choice (the
/// python `_urllib_transport` receipt, same number); the coordinator's
/// causal calls pass their own adaptive timeout.
///
/// ONE client for the process, held for its life (trial-cost census
/// 2026-10-31: a builder-per-call meant a fresh pool + TCP per consult
/// — 8+ fresh connections per trial). The per-call timeout moves to
/// the request (`RequestBuilder::timeout`), so the callers' own
/// cadence (2 s views, adaptive causal, 10 s wish plans) is unchanged.
#[derive(Default)]
pub struct ReqwestTransport;

impl ReqwestTransport {
    /// The shared client, or the reason it could not be built (a
    /// build failure is DARK, never a panic — the walk parks on a
    /// dark call; a panic would kill the worker).
    fn client() -> Result<&'static reqwest::blocking::Client, String> {
        static CLIENT: std::sync::OnceLock<Result<reqwest::blocking::Client, String>> =
            std::sync::OnceLock::new();
        match CLIENT.get_or_init(|| {
            // No client-level timeout: every call sets its own on the
            // request. No TLS (the estate's causal URL is plain http).
            reqwest::blocking::Client::builder()
                .build()
                .map_err(|e| e.to_string())
        }) {
            Ok(client) => Ok(client),
            Err(msg) => Err(msg.clone()),
        }
    }
}

impl HttpTransport for ReqwestTransport {
    fn call(
        &self,
        method: &str,
        url: &str,
        payload: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value, HttpError> {
        let client = Self::client().map_err(HttpError::Dark)?;
        let mut req = match method {
            "GET" => client.get(url),
            "POST" => client.post(url),
            m => return Err(HttpError::Dark(format!("unsupported method {m}"))),
        };
        req = req.timeout(timeout);
        if let Some(p) = payload {
            req = req.json(p);
        }
        let resp = req.send().map_err(|e| {
            // reqwest folds timeouts and connection failures into one
            // error class — both are the transient/dark family here.
            HttpError::Dark(e.to_string())
        })?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            // urllib raises HTTPError for every non-2xx; the walk
            // treats them as loud (config break, not blip).
            return Err(HttpError::Status(status));
        }
        resp.json::<Value>()
            .map_err(|e| HttpError::Dark(format!("unparseable body: {e}")))
    }
}

/// The alarm's aimed round, parsed off the notebook page's `aimed`
/// field: which dial, the three re-measure levels, which episode
/// (`alarm.at` — the episode's first crossing, unique per episode),
/// who heard it move (the listener) and why (the alarm line).
#[derive(Clone, Debug, PartialEq)]
pub struct Aimed {
    pub dial: String,
    pub levels: Vec<f64>,
    pub episode: f64,
    pub listener: String,
    pub reason: String,
}

/// The aimed page's one contract: `dial` a string, `levels` a NON-EMPTY
/// array of finite numbers, `alarm.at` a finite number — everything else
/// is None. `levels: []` is the alarm standing with no amplitude known:
/// not aimable, the walk goes on.
pub fn aimed_of(view: &Value) -> Option<Aimed> {
    let aimed = view.get("aimed")?;
    let dial = aimed.get("dial")?.as_str()?.to_string();
    let levels_json = aimed.get("levels")?.as_array()?;
    if levels_json.is_empty() {
        return None;
    }
    let mut levels = Vec::with_capacity(levels_json.len());
    for level in levels_json {
        let level = level.as_f64()?;
        if !level.is_finite() {
            return None;
        }
        levels.push(level);
    }
    let alarm = aimed.get("alarm")?;
    let at = alarm.get("at")?.as_f64()?;
    if !at.is_finite() {
        return None;
    }
    Some(Aimed {
        dial,
        levels,
        episode: at,
        listener: alarm
            .get("listener")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        reason: aimed
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
    })
}

/// The murmur page's three words, parsed per DIAL page: `delta` — a
/// finite positive number, the smallest admissible ripple the engine
/// derived for the dial (its ceiling); `ceiling` — the largest ripple
/// that stays tiny on every listener, carried even when the page
/// refuses (the hum's safe amplitude then); `refusal` — the engine's
/// page refusal with its numbers when it cannot offer a delta at all.
/// `murmur` missing or null → None (the dial's cell clears). A delta
/// that is present but not a finite positive number is a malformed
/// block: nothing is captured for the dial (the cell clears — no
/// stale murmur ever rides).
#[derive(Clone, Debug, PartialEq)]
pub struct MurmurCapture {
    pub delta: Option<f64>,
    pub ceiling: Option<f64>,
    pub refusal: Option<String>,
}

pub fn murmur_of(view: &Value) -> Option<MurmurCapture> {
    let murmur = view.get("murmur")?;
    if murmur.is_null() {
        return None;
    }
    let delta = match murmur.get("delta") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_f64() {
            Some(d) if d.is_finite() && d > 0.0 => Some(d),
            _ => return None,
        },
    };
    let ceiling = murmur
        .get("ceiling")
        .and_then(|v| v.as_f64())
        .filter(|c| c.is_finite() && *c > 0.0);
    let refusal = murmur
        .get("refusal")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    if delta.is_none() && refusal.is_none() {
        return None;
    }
    Some(MurmurCapture {
        delta,
        ceiling,
        refusal,
    })
}

/// The page's derived idle pause (the engine's three-term min,
/// floored to whole 0.5 s slices before it is served): a finite
/// positive number, else None — a page without it clears the one
/// cell, and the tender falls back to today's cadence.
pub fn idle_pause_of(view: &Value) -> Option<f64> {
    let p = view.get("idle_pause_secs")?.as_f64()?;
    if p.is_finite() && p > 0.0 {
        Some(p)
    } else {
        None
    }
}

/// Stateless walk policy over causal's notebook page.
pub struct WalkPolicy {
    url: String,
    group: String,
    systemtender: String,
    depth: i64,
    bounds: Bounds,
    transport: std::sync::Arc<dyn HttpTransport>,
    rr: usize,
    /// The aimed captures this walker holds, per dial — a page with
    /// `aimed` lands on its dial's entry, a page without clears ONLY
    /// its own dial's entry (the rota and the status trail read
    /// several pages in a row; the last read must not erase another
    /// dial's standing alarm). `view` takes `&self`, so the capture
    /// lives in a RefCell.
    aimed_cell: RefCell<BTreeMap<String, Aimed>>,
    /// The murmur's δ in force, per dial (the same per-dial shape the
    /// aimed capture keeps — a page without `murmur` clears ONLY its
    /// own dial's entry) beside the page's one derived idle pause.
    /// `view` takes `&self`, so the cells live in RefCells.
    murmur_cell: RefCell<BTreeMap<String, MurmurCapture>>,
    pause_cell: RefCell<Option<f64>>,
}

impl WalkPolicy {
    pub fn new(
        causal_url: &str,
        group_id: &str,
        systemtender_id: &str,
        refinement_depth: i64,
        param_bounds: &Bounds,
        transport: std::sync::Arc<dyn HttpTransport>,
    ) -> Self {
        WalkPolicy {
            url: causal_url.trim_end_matches('/').to_string(),
            group: group_id.to_string(),
            systemtender: systemtender_id.to_string(),
            depth: refinement_depth,
            bounds: param_bounds.clone(),
            transport,
            rr: 0,
            aimed_cell: RefCell::new(BTreeMap::new()),
            murmur_cell: RefCell::new(BTreeMap::new()),
            pause_cell: RefCell::new(None),
        }
    }

    /// Refinement depth (carried for status callers; the floor itself
    /// lives in causal's notebook, not here).
    pub fn depth(&self) -> i64 {
        self.depth
    }

    // ── notebook IO ──────────────────────────────────────────────────

    pub fn view(&self, param: &str) -> Result<Value, WalkError> {
        let url = format!(
            "{}/walk-view/{}?param={}&group={}",
            self.url, self.systemtender, param, self.group
        );
        match self
            .transport
            .call("GET", &url, None, Duration::from_secs(2))
        {
            Ok(v) => {
                // The aimed capture rides the rota's own reads — no extra
                // page read. The cell is a per-dial map: a page with the
                // alarm's aimed block lands on its dial's entry, a page
                // without clears ONLY its own dial's entry.
                match aimed_of(&v) {
                    Some(a) => {
                        self.aimed_cell.borrow_mut().insert(aimed_key(&v, param), a);
                    }
                    None => {
                        self.aimed_cell.borrow_mut().remove(&aimed_key(&v, param));
                    }
                }
                // The murmur's δ and the page's derived idle pause ride
                // the same reads: the δ per dial (its own entry, its own
                // clearing), the pause in the one cell — a page without
                // either clears what it carries nothing for. Nothing
                // stale is ever applied.
                let key = aimed_key(&v, param);
                match murmur_of(&v) {
                    Some(m) => {
                        self.murmur_cell.borrow_mut().insert(key.clone(), m);
                    }
                    None => {
                        self.murmur_cell.borrow_mut().remove(&key);
                    }
                }
                match idle_pause_of(&v) {
                    Some(p) => *self.pause_cell.borrow_mut() = Some(p),
                    None => *self.pause_cell.borrow_mut() = None,
                }
                Ok(v)
            }
            Err(HttpError::Status(code)) => {
                // wrong page — loud (config break, not blip)
                Err(WalkError::Loud(format!("view http {code}")))
            }
            Err(HttpError::Dark(e)) => Err(WalkError::Unavailable(format!("view io: {e}"))),
        }
    }

    /// Whether any aimed capture stands (any dial's alarm stands as of
    /// its last page read).
    pub fn aimed_seen(&self) -> bool {
        !self.aimed_cell.borrow().is_empty()
    }

    /// Hand ONE aimed capture out — the FIRST dial in name order
    /// (deterministic). The capture is consumed; the next page read
    /// re-captures while the alarm still stands.
    pub fn take_aimed(&self) -> Option<Aimed> {
        let mut cell = self.aimed_cell.borrow_mut();
        let first = cell.keys().next()?.clone();
        cell.remove(&first)
    }

    /// The first captured episode in name order — a peek, nothing
    /// taken: the wake asks whether an UNSERVED episode stands (a
    /// served episode's page keeps its `aimed` for the whole hold
    /// window).
    pub fn aimed_episode(&self) -> Option<f64> {
        self.aimed_cell.borrow().values().next().map(|a| a.episode)
    }

    /// The murmur's δ in force for the dial, as of its last page read:
    /// the page's own refusal carries no delta → None; nothing captured
    /// → None — the dial holds neutral exactly as today. A peek, taken
    /// every murmur trial.
    pub fn murmur_delta(&self, param: &str) -> Option<f64> {
        self.murmur_cell.borrow().get(param).and_then(|m| m.delta)
    }

    /// The page's own refusal for the dial, if it stands (the engine
    /// could not offer a delta and said why with its numbers).
    pub fn murmur_refusal(&self, param: &str) -> Option<String> {
        self.murmur_cell
            .borrow()
            .get(param)
            .and_then(|m| m.refusal.clone())
    }

    /// The page's ceiling for the dial — the largest ripple that stays
    /// tiny on every listener; carried even under the page's refusal
    /// (the hum's safe amplitude then).
    pub fn murmur_ceiling(&self, param: &str) -> Option<f64> {
        self.murmur_cell.borrow().get(param).and_then(|m| m.ceiling)
    }

    /// The page's derived idle pause, as of the last page read. None
    /// before the first evaluation or after a page without it — the
    /// fallback cadence stands.
    pub fn idle_pause_secs(&self) -> Option<f64> {
        *self.pause_cell.borrow()
    }

    // ── the policy ───────────────────────────────────────────────────

    /// Midpoint of the fattest unresolved bracket across ALL the
    /// param's curves (listeners + self); None when everything left
    /// is priced out (its own bars say nothing hides there).
    fn fattest_bracket_midpoint(view: &Value, center: f64) -> Result<Option<f64>, WalkError> {
        let mut best_key: Option<(f64, f64, f64, f64)> = None;
        let mut best_mid: Option<f64> = None;
        for curve in curves_of(view) {
            for g in gaps_of(curve) {
                if !g
                    .get("unresolved")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    continue;
                }
                let ignorance = g
                    .get("ignorance")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(f64::INFINITY);
                let bars_sum = g.get("bars_sum").and_then(|v| v.as_f64()).unwrap_or(0.0);
                if ignorance <= bars_sum {
                    continue; // priced out
                }
                // required keys — python KeyErrors (dies loudly) if a
                // gap lacks its levels; same contract here
                let from = g
                    .get("from_level")
                    .and_then(|v| v.as_f64())
                    .ok_or_else(|| WalkError::Loud("gap missing from_level".into()))?;
                let to = g
                    .get("to_level")
                    .and_then(|v| v.as_f64())
                    .ok_or_else(|| WalkError::Loud("gap missing to_level".into()))?;
                let mid = (from + to) / 2.0;
                let width = to - from;
                let key = (ignorance, width, -(mid - center).abs(), mid);
                let better = match &best_key {
                    None => true,
                    Some(bk) => {
                        key.partial_cmp(bk).unwrap_or(std::cmp::Ordering::Equal)
                            == std::cmp::Ordering::Greater
                    }
                };
                if better {
                    best_key = Some(key);
                    best_mid = Some(mid);
                }
            }
        }
        Ok(best_mid)
    }

    fn next_level(&self, name: &str) -> Result<Option<f64>, WalkError> {
        let (lo, hi, is_int) = self.bounds[name];
        // The notebook is authoritative: if it is unreachable the walk
        // FAILS LOUDLY here (the invocation dies, the next one retries)
        // — it never guesses, and never silently freezes at the anchors.
        let view = self.view(name)?;
        let mut measured: HashSet<u64> = HashSet::new();
        for curve in curves_of(&view) {
            for lv in levels_of(curve) {
                let lv = lv
                    .as_f64()
                    .ok_or_else(|| WalkError::Loud("non-numeric level in view".into()))?;
                measured.insert(round9(lv).to_bits());
            }
        }
        let unbanked = |level: f64| !measured.contains(&round9(level).to_bits());

        // Prefix contract: anchors for pricing, derived from the notebook
        // (not from RAM) — a restarted walker never re-walks them.
        let center = (lo + hi) / 2.0;
        for anchor in [(lo + hi) / 2.0, hi, lo] {
            if unbanked(anchor) {
                return Ok(Some(anchor));
            }
        }

        // Compass: midpoint of the fattest unresolved bracket anywhere on
        // this param's curves (listeners + self).
        let mid = Self::fattest_bracket_midpoint(&view, center)?;
        Ok(mid.map(|m| if is_int { m.round() } else { m }))
    }

    /// Next (param, level), or None when every eligible param is done.
    /// `skip` holds retired param names (the two-key verdict's output).
    pub fn next_probe(
        &mut self,
        skip: &HashSet<String>,
    ) -> Result<Option<(String, f64)>, WalkError> {
        let eligible: Vec<&String> = self.bounds.keys().filter(|n| !skip.contains(*n)).collect();
        if eligible.is_empty() {
            return Ok(None);
        }
        for _ in 0..eligible.len() {
            let name = eligible[self.rr % eligible.len()];
            self.rr += 1;
            if let Some(level) = self.next_level(name)? {
                return Ok(Some((name.clone(), level)));
            }
        }
        Ok(None)
    }

    /// NOTE (python parity): this is next_probe in disguise — it
    /// ADVANCES the round-robin exactly like the python
    /// `can_probe = self.next_probe(...) is not None`.
    pub fn can_probe(&mut self, skip: &HashSet<String>) -> Result<bool, WalkError> {
        Ok(self.next_probe(skip)?.is_some())
    }

    /// Descend a floor: one param, or every bounded param when None.
    /// Transport failures propagate raw (the python refine has no
    /// catch — a dark refine kills the invocation; the worker's
    /// per-trial error handling contains it).
    pub fn refine(&self, param: Option<&str>) -> Result<(), WalkError> {
        let params: Vec<String> = match param {
            Some(p) => vec![p.to_string()],
            None => self.bounds.keys().cloned().collect(),
        };
        for p in params {
            let url = format!("{}/walk-view/refine", self.url);
            let payload = serde_json::json!({
                "group_id": self.group,
                "sender_id": self.systemtender,
                "probe_param": p,
            });
            // raw flight — the python refine has no catch, so every
            // transport failure class kills the invocation here
            if let Err(e) =
                self.transport
                    .call("POST", &url, Some(&payload), Duration::from_secs(2))
            {
                return Err(WalkError::Loud(format!("refine transport: {e:?}")));
            }
        }
        Ok(())
    }

    /// Per-param walk state for the CHAR PROGRESS trail. A param whose
    /// view fails (any error) is skipped — the python catches bare
    /// `Exception` per param and continues.
    pub fn status(&self) -> BTreeStatus {
        let mut out = BTreeStatus::new();
        for (name, (lo, hi, is_int)) in &self.bounds {
            let view = match self.view(name) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let mut levelset: Vec<f64> = Vec::new();
            for curve in curves_of(&view) {
                for lv in levels_of(curve) {
                    if let Some(lv) = lv.as_f64() {
                        levelset.push(round9(lv));
                    }
                }
            }
            levelset.sort_by(|a, b| a.partial_cmp(b).unwrap());
            levelset.dedup_by(|a, b| a.to_bits() == b.to_bits());
            let level = view
                .get("refinement_level")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let (step, total) = if *is_int {
                (1.0, hi.round() as i64 - lo.round() as i64 + 1)
            } else {
                let step = (hi - lo) / 2f64.powi((level + 2) as i32);
                let total = ((hi - lo) / step).round() as i64 + 1;
                (step, total)
            };
            out.insert(
                name.clone(),
                ParamWalkStatus {
                    step,
                    levels_total: Some(total),
                    levels_measured: levelset.len(),
                    levels: levelset,
                },
            );
        }
        out
    }
}

/// The capture map's key for a page: the page's own `param` field when
/// it is a string, else the param the caller asked for — one entry per
/// dial, so a plain page never clears another dial's capture.
fn aimed_key(view: &Value, requested: &str) -> String {
    view.get("param")
        .and_then(|v| v.as_str())
        .unwrap_or(requested)
        .to_string()
}

fn curves_of(view: &Value) -> &[Value] {
    view.get("curves")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[])
}

fn gaps_of(curve: &Value) -> &[Value] {
    curve
        .get("gaps")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[])
}

fn levels_of(curve: &Value) -> &[Value] {
    curve
        .get("levels")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    /// Recording stub transport — the python tests' injected callable.
    /// Responses are listed in CALL ORDER (front of the queue first).
    #[derive(Clone)]
    struct StubTransport {
        queue: std::sync::Arc<Mutex<Vec<Result<Value, HttpError>>>>,
        calls: std::sync::Arc<Mutex<Vec<(String, String)>>>,
    }

    impl StubTransport {
        fn new(responses: Vec<Result<Value, HttpError>>) -> Self {
            let mut q = responses;
            q.reverse(); // pop() from the end = call order
            StubTransport {
                queue: std::sync::Arc::new(Mutex::new(q)),
                calls: std::sync::Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl HttpTransport for StubTransport {
        fn call(
            &self,
            method: &str,
            url: &str,
            _payload: Option<&Value>,
            _timeout: Duration,
        ) -> Result<Value, HttpError> {
            self.calls
                .lock()
                .unwrap()
                .push((method.to_string(), url.to_string()));
            self.queue
                .lock()
                .unwrap()
                .pop()
                .expect("stub transport exhausted")
        }
    }

    fn bounds() -> Bounds {
        [("p0".to_string(), (0.0, 100.0, false))]
            .into_iter()
            .collect()
    }

    fn policy(t: StubTransport) -> WalkPolicy {
        WalkPolicy::new(
            "http://causal.test/",
            "g",
            "t-1",
            3,
            &bounds(),
            std::sync::Arc::new(t),
        )
    }

    fn view_with_levels(levels: &[f64]) -> Result<Value, HttpError> {
        Ok(json!({
            "curves": [{"levels": levels}],
            "refinement_level": 0
        }))
    }

    /// A notebook page the alarm stands on: the walk's own work banked
    /// plus the aimed block (the shape causal's walk-view serves).
    fn aimed_page() -> Value {
        aimed_page_for("p0")
    }

    /// The same page for a chosen dial — the multi-dial shapes.
    fn aimed_page_for(dial: &str) -> Value {
        json!({
            "curves": [{"levels": [50.0, 100.0, 0.0]}],
            "refinement_level": 0,
            "aimed": {
                "dial": dial,
                "levels": [46.0, 50.0, 54.0],
                "reason": format!("RESIDUAL ALARM: r-1 ← {dial} moved 3.0σ"),
                "alarm": {
                    "listener": "r-1", "dial_param": dial, "direction": "up",
                    "at": 1234.5, "since": 1204.5, "dz": 3.0,
                    "gain_old": 1.0, "bar": 0.1, "gain_new": 2.0,
                    "sigma": 0.5, "center": 50.0, "excursion": 4.0
                }
            }
        })
    }

    #[test]
    fn aimed_of_accepts_a_page_with_a_dial_levels_and_an_episode_and_refuses_everything_else() {
        let a = aimed_of(&aimed_page()).expect("a well-formed page parses");
        assert_eq!(a.dial, "p0");
        assert_eq!(a.levels, vec![46.0, 50.0, 54.0]);
        assert_eq!(
            a.episode, 1234.5,
            "the episode is the alarm's first crossing"
        );
        assert_eq!(a.listener, "r-1");
        assert!(a.reason.contains("RESIDUAL ALARM"));
        // `aimed: null` → None
        let mut no_aimed = aimed_page();
        no_aimed["aimed"] = Value::Null;
        assert!(aimed_of(&no_aimed).is_none());
        // `levels: []` → None (the alarm stands, no amplitude — not aimable)
        let mut empty = aimed_page();
        empty["aimed"]["levels"] = json!([]);
        assert!(aimed_of(&empty).is_none());
        // a non-numeric level → None
        let mut nonnum = aimed_page();
        nonnum["aimed"]["levels"] = json!([46.0, "50", 54.0]);
        assert!(aimed_of(&nonnum).is_none());
        // a non-finite level → None
        let mut inf = aimed_page();
        inf["aimed"]["levels"] = json!([46.0, 50.0, f64::INFINITY]);
        assert!(aimed_of(&inf).is_none());
        // no `alarm.at` → None
        let mut no_at = aimed_page();
        no_at["aimed"]["alarm"]["at"] = Value::Null;
        assert!(aimed_of(&no_at).is_none());
    }

    #[test]
    fn view_captures_the_aimed_page_and_take_aimed_hands_it_out_once() {
        let t = StubTransport::new(vec![Ok(aimed_page())]);
        let p = policy(t);
        assert!(!p.aimed_seen(), "nothing read yet — nothing captured");
        p.view("p0").unwrap();
        assert!(p.aimed_seen(), "the aimed page landed");
        let a = p.take_aimed().expect("handed out once");
        assert_eq!(a.dial, "p0");
        assert_eq!(a.episode, 1234.5);
        assert!(p.take_aimed().is_none(), "the second take is empty");
        assert!(!p.aimed_seen());
    }

    #[test]
    fn a_page_without_aimed_clears_a_stale_capture() {
        let t = StubTransport::new(vec![Ok(aimed_page()), view_with_levels(&[50.0])]);
        let p = policy(t);
        p.view("p0").unwrap();
        assert!(p.aimed_seen());
        p.view("p0").unwrap();
        assert!(!p.aimed_seen(), "the alarm ended — nothing stale is armed");
        assert!(p.take_aimed().is_none());
    }

    #[test]
    fn a_plain_page_clears_only_its_own_dial_s_capture() {
        // two dials: the rota reads p0's aimed page, then p1's plain
        // page — p1's plainness must not erase p0's standing alarm
        let t = StubTransport::new(vec![Ok(aimed_page_for("p0")), view_with_levels(&[50.0])]);
        let p = policy(t);
        p.view("p0").unwrap();
        p.view("p1").unwrap();
        assert!(
            p.aimed_seen(),
            "the other dial's plain page must not clear p0's capture"
        );
        let a = p.take_aimed().expect("p0's capture survives");
        assert_eq!(a.dial, "p0");
        assert_eq!(a.episode, 1234.5);
        // p0's own plain page clears p0's capture
        let t = StubTransport::new(vec![
            Ok(aimed_page_for("p0")),
            view_with_levels(&[50.0]),
            view_with_levels(&[12.5]),
        ]);
        let p = policy(t);
        p.view("p0").unwrap();
        p.view("p1").unwrap();
        p.view("p0").unwrap();
        assert!(!p.aimed_seen(), "the alarm ended on p0 — its capture goes");
    }

    #[test]
    fn take_aimed_hands_out_in_name_order() {
        // p1's aimed page read first, p0's second — the takes come in
        // NAME order (deterministic), never last-read-wins
        let t = StubTransport::new(vec![Ok(aimed_page_for("p1")), Ok(aimed_page_for("p0"))]);
        let p = policy(t);
        p.view("p1").unwrap();
        p.view("p0").unwrap();
        let first = p.take_aimed().expect("p0 first — name order");
        assert_eq!(first.dial, "p0");
        let second = p.take_aimed().expect("p1 second");
        assert_eq!(second.dial, "p1");
        assert!(p.take_aimed().is_none());
        assert!(!p.aimed_seen());
    }

    #[test]
    fn aimed_episode_peeks_without_taking() {
        let t = StubTransport::new(vec![Ok(aimed_page())]);
        let p = policy(t);
        p.view("p0").unwrap();
        assert_eq!(p.aimed_episode(), Some(1234.5));
        assert_eq!(p.aimed_episode(), Some(1234.5), "the peek takes nothing");
        assert!(p.aimed_seen(), "the capture stays after the peek");
    }

    #[test]
    fn anchor_prefix_mid_hi_lo() {
        // empty notebook: anchors come back in prefix order
        let t = StubTransport::new(vec![
            view_with_levels(&[]),
            view_with_levels(&[50.0]),
            view_with_levels(&[50.0, 100.0]),
        ]);
        let mut p = policy(t);
        let skip = HashSet::new();
        assert_eq!(p.next_probe(&skip).unwrap().unwrap().1, 50.0);
        assert_eq!(p.next_probe(&skip).unwrap().unwrap().1, 100.0);
        assert_eq!(p.next_probe(&skip).unwrap().unwrap().1, 0.0);
    }

    #[test]
    fn anchors_derived_from_notebook_not_ram() {
        // the notebook says 50 is banked → the first anchor is skipped;
        // a restarted walker never re-walks it
        let t = StubTransport::new(vec![view_with_levels(&[50.0])]);
        let mut p = policy(t);
        let skip = HashSet::new();
        assert_eq!(p.next_probe(&skip).unwrap().unwrap().1, 100.0);
    }

    #[test]
    fn compass_steers_to_fattest_bracket_midpoint() {
        let view = json!({
            "curves": [{
                "levels": [50.0, 100.0, 0.0],
                "gaps": [
                    {"unresolved": true, "ignorance": 1.0, "bars_sum": 0.1,
                     "from_level": 50.0, "to_level": 75.0},
                    {"unresolved": true, "ignorance": 3.0, "bars_sum": 0.1,
                     "from_level": 0.0, "to_level": 50.0}
                ]
            }]
        });
        let t = StubTransport::new(vec![Ok(view)]);
        let mut p = policy(t);
        let skip = HashSet::new();
        // higher-priced bracket wins (ignorance 3 > 1) → midpoint 25
        assert_eq!(p.next_probe(&skip).unwrap().unwrap().1, 25.0);
    }

    #[test]
    fn priced_out_gaps_do_not_steer() {
        // every gap priced under its own bars → the param is done
        let view = json!({
            "curves": [{
                "levels": [50.0, 100.0, 0.0],
                "gaps": [
                    {"unresolved": true, "ignorance": 0.05, "bars_sum": 0.1,
                     "from_level": 50.0, "to_level": 100.0}
                ]
            }]
        });
        let t = StubTransport::new(vec![Ok(view.clone()), Ok(view)]);
        let mut p = policy(t);
        let skip = HashSet::new();
        assert!(p.next_probe(&skip).unwrap().is_none());
        assert!(!p.can_probe(&skip).unwrap());
    }

    #[test]
    fn dark_view_is_unavailable_status_is_loud() {
        let t = StubTransport::new(vec![Err(HttpError::Dark("refused".into()))]);
        let p = policy(t);
        assert!(matches!(p.view("p0"), Err(WalkError::Unavailable(_))));
        let t = StubTransport::new(vec![Err(HttpError::Status(404))]);
        let p = policy(t);
        assert!(matches!(p.view("p0"), Err(WalkError::Loud(_))));
    }

    #[test]
    fn refine_posts_per_param() {
        let t = StubTransport::new(vec![Ok(json!({})), Ok(json!({}))]);
        let mut b = Bounds::new();
        b.insert("a".to_string(), (0.0, 10.0, false));
        b.insert("b".to_string(), (0.0, 10.0, false));
        let p = WalkPolicy::new("http://c", "g", "s", 3, &b, std::sync::Arc::new(t.clone()));
        p.refine(None).unwrap();
        let calls = t.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].1.ends_with("/walk-view/refine"));
    }

    #[test]
    fn status_skips_dark_params_and_derives_floors() {
        let view = json!({
            "curves": [{"levels": [50.0, 12.5]}],
            "refinement_level": 0
        });
        let t = StubTransport::new(vec![Ok(view)]);
        let p = policy(t);
        let st = p.status();
        assert_eq!(st["p0"].levels_measured, 2);
        assert_eq!(st["p0"].levels, vec![12.5, 50.0]);
        // level 0 → step = (100-0)/2^(0+2) = 25
        assert_eq!(st["p0"].step, 25.0);
        assert_eq!(st["p0"].levels_total, Some(5));
    }

    fn single_param_bounds(lo: f64, hi: f64, is_int: bool) -> Bounds {
        [("p0".to_string(), (lo, hi, is_int))].into_iter().collect()
    }

    fn policy_over(t: StubTransport, bounds: &Bounds) -> WalkPolicy {
        WalkPolicy::new(
            "http://causal.test/",
            "g",
            "t-1",
            3,
            bounds,
            std::sync::Arc::new(t),
        )
    }

    #[test]
    fn walk_error_renders_its_two_words() {
        assert_eq!(
            WalkError::Unavailable("x".into()).to_string(),
            "view unavailable: x"
        );
        assert_eq!(WalkError::Loud("y".into()).to_string(), "walk error: y");
    }

    #[test]
    fn depth_carries_the_refinement_depth() {
        // 3 is none of 0, 1, -1 — the carried depth must survive
        let p = policy(StubTransport::new(vec![]));
        assert_eq!(p.depth(), 3);
    }

    #[test]
    fn equal_ignorance_the_wider_bracket_wins() {
        // key order: ignorance first, then WIDTH as a difference
        // to-minus-from. Three equal-priced brackets with widths
        // 2 / 8 / 1 — only the difference crowns the 1..9 one
        let view = json!({
            "curves": [{
                "levels": [],
                "gaps": [
                    {"unresolved": true, "ignorance": 2.0, "bars_sum": 0.1,
                     "from_level": 1000.0, "to_level": 1002.0},
                    {"unresolved": true, "ignorance": 2.0, "bars_sum": 0.1,
                     "from_level": 1.0, "to_level": 9.0},
                    {"unresolved": true, "ignorance": 2.0, "bars_sum": 0.1,
                     "from_level": 0.1, "to_level": 1.1}
                ]
            }]
        });
        // a product instead crowns the 1000..1002 one, a quotient the
        // 0.1..1.1 one
        let mid = WalkPolicy::fattest_bracket_midpoint(&view, 0.0)
            .unwrap()
            .unwrap();
        assert_eq!(mid, 5.0);
    }

    #[test]
    fn equal_price_the_closer_midpoint_wins() {
        // third key: NEGATED distance to center, so closer wins. With
        // center -100 the mid-14 bracket is closer (114 < 134); a
        // dropped or plus-replaced minus in (mid - center) measures
        // 86 vs 66 and crowns the mid-34 one
        let view = json!({
            "curves": [{
                "levels": [],
                "gaps": [
                    {"unresolved": true, "ignorance": 2.0, "bars_sum": 0.1,
                     "from_level": 10.0, "to_level": 18.0},
                    {"unresolved": true, "ignorance": 2.0, "bars_sum": 0.1,
                     "from_level": 30.0, "to_level": 38.0}
                ]
            }]
        });
        let mid = WalkPolicy::fattest_bracket_midpoint(&view, -100.0)
            .unwrap()
            .unwrap();
        assert_eq!(mid, 14.0);
    }

    #[test]
    fn the_distance_is_a_difference_not_a_ratio() {
        // |m - c| must SUBTRACT: with center -60, mid -50 is closer
        // (10 vs 70). A quotient |m / c| inverts the order
        // (0.83 vs 0.17) and crowns mid 10 instead
        let view = json!({
            "curves": [{
                "levels": [],
                "gaps": [
                    {"unresolved": true, "ignorance": 2.0, "bars_sum": 0.1,
                     "from_level": -54.0, "to_level": -46.0},
                    {"unresolved": true, "ignorance": 2.0, "bars_sum": 0.1,
                     "from_level": 6.0, "to_level": 14.0}
                ]
            }]
        });
        let mid = WalkPolicy::fattest_bracket_midpoint(&view, -60.0)
            .unwrap()
            .unwrap();
        assert_eq!(mid, -50.0);
    }

    #[test]
    fn compass_center_is_half_the_range_sum() {
        // center = (lo + hi) / 2: bounds 3..100 put it at 51.5, closer
        // to the mid-100 bracket (48.5 vs 51.5). A modulo or a
        // difference in the center arithmetic lands at 1.0 or -48.5
        // and crowns the mid-0 bracket instead
        let view = json!({
            "curves": [{
                "levels": [51.5, 100.0, 3.0],
                "gaps": [
                    {"unresolved": true, "ignorance": 2.0, "bars_sum": 0.1,
                     "from_level": 96.0, "to_level": 104.0},
                    {"unresolved": true, "ignorance": 2.0, "bars_sum": 0.1,
                     "from_level": -4.0, "to_level": 4.0}
                ]
            }]
        });
        let t = StubTransport::new(vec![Ok(view)]);
        let p = policy_over(t, &single_param_bounds(3.0, 100.0, false));
        // anchors 51.5 / 100 / 3 are all banked → the compass decides
        assert_eq!(p.next_level("p0").unwrap(), Some(100.0));
    }

    #[test]
    fn compass_center_is_not_the_geometric_mean() {
        // same bounds, brackets at mid 250 and mid 25: the true center
        // 51.5 keeps the compass on 25 (26.5 vs 198.5), while a
        // product center — (lo*hi)/2 = 150 or (lo+hi)*2 = 206 —
        // flips to the far bracket
        let view = json!({
            "curves": [{
                "levels": [51.5, 100.0, 3.0],
                "gaps": [
                    {"unresolved": true, "ignorance": 2.0, "bars_sum": 0.1,
                     "from_level": 246.0, "to_level": 254.0},
                    {"unresolved": true, "ignorance": 2.0, "bars_sum": 0.1,
                     "from_level": 21.0, "to_level": 29.0}
                ]
            }]
        });
        let t = StubTransport::new(vec![Ok(view)]);
        let p = policy_over(t, &single_param_bounds(3.0, 100.0, false));
        assert_eq!(p.next_level("p0").unwrap(), Some(25.0));
    }

    #[test]
    fn round_robin_advances_past_done_params() {
        // a is done (anchors banked, gaps priced out), b still has its
        // first anchor. The cursor must ADVANCE past a — a
        // multiplication in its place pins the walk on a forever
        let done = json!({
            "curves": [{
                "levels": [50.0, 100.0, 0.0],
                "gaps": [
                    {"unresolved": true, "ignorance": 0.05, "bars_sum": 0.1,
                     "from_level": 50.0, "to_level": 100.0}
                ]
            }]
        });
        let t = StubTransport::new(vec![Ok(done), view_with_levels(&[])]);
        let mut b = Bounds::new();
        b.insert("a".to_string(), (0.0, 100.0, false));
        b.insert("b".to_string(), (0.0, 100.0, false));
        let mut p = policy_over(t, &b);
        let skip = HashSet::new();
        assert_eq!(p.next_probe(&skip).unwrap(), Some(("b".to_string(), 50.0)));
    }

    #[test]
    fn can_probe_is_true_when_work_remains() {
        // an empty notebook leaves the first anchor unbanked — work
        // remains, so the verdict is true, never a hardcoded false
        let t = StubTransport::new(vec![view_with_levels(&[])]);
        let mut p = policy(t);
        let skip = HashSet::new();
        assert!(p.can_probe(&skip).unwrap());
    }

    #[test]
    fn int_total_spans_the_rounded_range_inclusive() {
        // integer dial 2..10: step 1, total = 10 - 2 + 1 = 9 points
        let t = StubTransport::new(vec![view_with_levels(&[2.0, 10.0])]);
        let p = policy_over(t, &single_param_bounds(2.0, 10.0, true));
        let st = p.status();
        assert_eq!(st["p0"].step, 1.0);
        assert_eq!(st["p0"].levels_total, Some(9));
    }

    #[test]
    fn float_step_and_total_from_a_nonzero_floor() {
        // float dial 10..20 at floor 0: step = (20-10)/2^2 = 2.5,
        // total = (20-10)/2.5 + 1 = 5 — a zero floor hides the
        // difference between hi-lo and hi+lo, this one cannot
        let t = StubTransport::new(vec![view_with_levels(&[10.0, 20.0])]);
        let p = policy_over(t, &single_param_bounds(10.0, 20.0, false));
        let st = p.status();
        assert_eq!(st["p0"].step, 2.5);
        assert_eq!(st["p0"].levels_total, Some(5));
    }

    /// A dial page carrying the murmur block + the derived idle pause.
    fn murmur_page(delta: Value, refusal: Option<&str>) -> Value {
        murmur_page_with(delta, Value::Null, refusal)
    }

    /// The same page with the murmur's ceiling set — the safe amplitude
    /// the page carries beside (or instead of) its delta.
    fn murmur_page_with(delta: Value, ceiling: Value, refusal: Option<&str>) -> Value {
        json!({
            "curves": [{"levels": [50.0, 100.0, 0.0]}],
            "refinement_level": 0,
            "murmur": {
                "delta": delta,
                "floor": Value::Null,
                "ceiling": ceiling,
                "refusal": refusal.map(|s| json!(s)).unwrap_or(Value::Null),
            },
            "idle_pause_secs": 2.0,
        })
    }

    fn two_dial_bounds() -> Bounds {
        [
            ("a".to_string(), (0.0, 100.0, false)),
            ("b".to_string(), (0.0, 100.0, false)),
        ]
        .into_iter()
        .collect()
    }

    #[test]
    fn view_captures_murmur_delta_per_dial_and_the_idle_pause_and_a_page_without_them_clears() {
        let t = StubTransport::new(vec![
            Ok(murmur_page(json!(2.0), None)),
            Ok(murmur_page(json!(3.0), None)),
            Ok(view_with_levels(&[50.0, 100.0, 0.0]).unwrap()),
            Ok(murmur_page(Value::Null, Some("floor 0.5000 > ceiling 0.2000: the alarm needs k² samples within X at this rate — n = 74.6"))),
        ]);
        let p = policy_over(t, &two_dial_bounds());
        // page a lands: a's delta captured, the pause with it
        p.view("a").unwrap();
        assert_eq!(p.murmur_delta("a"), Some(2.0));
        assert_eq!(p.idle_pause_secs(), Some(2.0));
        // page b lands: b's own delta, a's entry untouched (per dial)
        p.view("b").unwrap();
        assert_eq!(p.murmur_delta("b"), Some(3.0));
        assert_eq!(
            p.murmur_delta("a"),
            Some(2.0),
            "a plain page clears only its own dial"
        );
        // a plain page for a clears a's murmur and the pause — b stays
        p.view("a").unwrap();
        assert_eq!(p.murmur_delta("a"), None);
        assert_eq!(p.murmur_delta("b"), Some(3.0));
        assert_eq!(
            p.idle_pause_secs(),
            None,
            "a page without the pause clears the cell"
        );
        // the page's own refusal: no delta, the refusal captured
        p.view("a").unwrap();
        assert_eq!(p.murmur_delta("a"), None);
        assert!(p
            .murmur_refusal("a")
            .expect("the page's refusal is captured")
            .starts_with("floor 0.5000 > ceiling 0.2000"));
    }

    #[test]
    fn a_non_numeric_or_non_positive_delta_is_not_captured() {
        // the parser's word, per shape
        assert!(
            murmur_of(&murmur_page(json!("2"), None)).is_none(),
            "a string delta"
        );
        assert!(murmur_of(&murmur_page(json!(0.0), None)).is_none(), "zero");
        assert!(
            murmur_of(&murmur_page(json!(-1.0), None)).is_none(),
            "negative"
        );
        assert!(
            murmur_of(&murmur_page(json!(f64::INFINITY), None)).is_none(),
            "infinite"
        );
        assert!(murmur_of(&json!({})).is_none(), "no murmur block");
        assert!(
            murmur_of(&json!({"murmur": Value::Null})).is_none(),
            "null block"
        );
        assert!(
            murmur_of(&json!({"murmur": {"delta": Value::Null, "refusal": Value::Null}})).is_none(),
            "both null — nothing in force"
        );
        let ok =
            murmur_of(&murmur_page(json!(1.5), None)).expect("a finite positive delta captures");
        assert_eq!(ok.delta, Some(1.5));
        assert_eq!(ok.refusal, None);
        let refused = murmur_of(&murmur_page(
            Value::Null,
            Some("floor 2 > ceiling 1: n = 3.0"),
        ))
        .expect("a refusal with no delta captures as the page's word");
        assert_eq!(refused.delta, None);
        assert!(refused.refusal.is_some());
        // and through the walk's own read: a malformed delta clears the dial
        let t = StubTransport::new(vec![Ok(murmur_page(json!("big"), None))]);
        let p = policy_over(t, &single_param_bounds(3.0, 100.0, false));
        p.view("p0").unwrap();
        assert_eq!(
            p.murmur_delta("p0"),
            None,
            "a malformed block is not captured"
        );
        assert_eq!(p.murmur_refusal("p0"), None);
    }

    #[test]
    fn the_captured_ceiling_is_finite_positive_or_none() {
        // the safe amplitude's word, per shape: a ceiling that is not a
        // finite positive number is no ceiling at all — the cell clears it
        // (the hum falls back to its own word) while the capture survives
        // beside the refusal and the delta. The strict boundary is the
        // point: zero in, nothing out.
        let refused = "floor 0.5000 > ceiling 0.2000: n = 74.6";
        let cap = murmur_of(&murmur_page_with(json!(0.3), json!(0.0), None))
            .expect("a good delta captures beside a zero ceiling");
        assert_eq!(cap.ceiling, None, "zero is not a ceiling");
        let cap = murmur_of(&murmur_page_with(json!(0.3), json!(-0.4), None))
            .expect("a good delta captures beside a negative ceiling");
        assert_eq!(cap.ceiling, None, "negative is not a ceiling");
        let cap = murmur_of(&murmur_page_with(json!(0.3), json!(f64::NAN), None))
            .expect("a good delta captures beside a NaN ceiling");
        assert_eq!(cap.ceiling, None, "NaN is not a ceiling");
        let cap = murmur_of(&murmur_page_with(
            Value::Null,
            json!(f64::INFINITY),
            Some(refused),
        ))
        .expect("the refusal captures beside an infinite ceiling");
        assert_eq!(cap.delta, None, "no delta on a refused page");
        assert_eq!(cap.ceiling, None, "infinite is not a ceiling");
        assert!(cap.refusal.is_some());
        let cap = murmur_of(&murmur_page_with(Value::Null, json!(0.0), Some(refused)))
            .expect("the refusal captures beside a zero ceiling");
        assert_eq!(
            cap.ceiling, None,
            "the boundary is strict: 0.0 is not a ceiling"
        );
        assert!(cap.refusal.is_some());
        let cap = murmur_of(&murmur_page_with(json!(0.3), json!(0.4), None))
            .expect("the admissible page captures both words");
        assert_eq!(cap.delta, Some(0.3));
        assert_eq!(cap.ceiling, Some(0.4));
    }

    #[test]
    fn the_ceiling_captures_beside_the_delta_and_under_a_refusal() {
        // the admissible ripple IS the ceiling: both ride together
        let t = StubTransport::new(vec![Ok(murmur_page_with(json!(2.0), json!(2.5), None))]);
        let p = policy_over(t, &single_param_bounds(3.0, 100.0, false));
        p.view("p0").unwrap();
        assert_eq!(p.murmur_delta("p0"), Some(2.0));
        assert_eq!(p.murmur_ceiling("p0"), Some(2.5));
        // a refused page: no delta, the ceiling still captured — the
        // hum's safe amplitude when the promise is refused
        let t = StubTransport::new(vec![Ok(murmur_page_with(
            Value::Null,
            json!(0.2),
            Some("floor 0.5000 > ceiling 0.2000: n = 74.6"),
        ))]);
        let p = policy_over(t, &single_param_bounds(3.0, 100.0, false));
        p.view("p0").unwrap();
        assert_eq!(p.murmur_delta("p0"), None);
        assert_eq!(p.murmur_ceiling("p0"), Some(0.2));
        // junk beside a good delta: the delta stands, no ceiling
        let t = StubTransport::new(vec![Ok(murmur_page_with(json!(1.5), json!("big"), None))]);
        let p = policy_over(t, &single_param_bounds(3.0, 100.0, false));
        p.view("p0").unwrap();
        assert_eq!(p.murmur_delta("p0"), Some(1.5));
        assert_eq!(p.murmur_ceiling("p0"), None);
        // a plain page clears the ceiling with the rest of the cell
        let t = StubTransport::new(vec![
            Ok(murmur_page_with(json!(1.5), json!(2.0), None)),
            Ok(view_with_levels(&[50.0, 100.0, 0.0]).unwrap()),
        ]);
        let p = policy_over(t, &single_param_bounds(3.0, 100.0, false));
        p.view("p0").unwrap();
        assert_eq!(p.murmur_ceiling("p0"), Some(2.0));
        p.view("p0").unwrap();
        assert_eq!(
            p.murmur_ceiling("p0"),
            None,
            "the plain page cleared the cell"
        );
    }
}
