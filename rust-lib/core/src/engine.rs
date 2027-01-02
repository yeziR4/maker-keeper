//! One tick of the keeper: read the maker, decide per route whether it should
//! be offering, and make the maker match that decision.
//!
//! The decision is rebuilt from the maker's own state on every tick. The
//! keeper keeps only what the maker cannot tell it: request ids of mutations
//! in flight, what it has already recorded, and which alerts are open.

use crate::clock::{utc, Clock};
use crate::config::{Config, PriceRule, RouteCfg};
use crate::journal::Journal;
use crate::maker;
use crate::ratio;
use crate::rpc::{CallError, RpcError, Transport};
use crate::state::{AlertState, Outage, Pauses, PendingMutation, RouteState, State, SwapRecord};
use crate::types::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Action {
    /// `route_save`, `publish` or `withdraw`.
    pub kind: String,
    pub route: String,
    pub offer_id: Option<String>,
    pub detail: String,
    /// `ok`, `planned` (dry run), `reconciled`, or `rejected (<code>)`.
    pub outcome: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Alert {
    pub key: String,
    /// `info`, `warning` or `critical`.
    pub severity: String,
    pub message: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct InventoryView {
    pub asset: String,
    /// Decimal string: LEZ amounts can exceed 64 bits.
    pub available: Option<String>,
    pub required: Option<String>,
    pub note: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct RouteReport {
    pub route: String,
    /// At least one offer is live after this tick.
    pub live: bool,
    pub paused: bool,
    pub reasons: Vec<String>,
    pub active_offers: u32,
    pub target_offers: u32,
    /// `[lez_units_per_lot, foreign_units_per_lot]` the keeper wants quoted.
    pub price: Option<[u64; 2]>,
    pub next_expiry: Option<u64>,
    pub inventory: InventoryView,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct TickReport {
    pub at: u64,
    pub utc: String,
    pub dry_run: bool,
    pub reachable: bool,
    pub ready: bool,
    pub degraded: Vec<String>,
    pub open_swaps: u32,
    pub routes: Vec<RouteReport>,
    pub actions: Vec<Action>,
    pub alerts_raised: Vec<Alert>,
    pub alerts_cleared: Vec<String>,
    pub alerts_active: Vec<Alert>,
    pub warnings: Vec<String>,
    pub error: Option<String>,
}

pub struct Engine {
    pub cfg: Config,
    transport: Box<dyn Transport>,
    clock: Arc<dyn Clock>,
    journal: Option<Journal>,
}

impl Engine {
    pub fn new(cfg: Config, transport: Box<dyn Transport>, clock: Arc<dyn Clock>) -> Self {
        Self {
            cfg,
            transport,
            clock,
            journal: None,
        }
    }

    pub fn now(&self) -> u64 {
        self.clock.now()
    }

    fn open_journal(&mut self) -> Result<(), String> {
        if self.journal.is_none() {
            self.journal = Some(Journal::open(&self.cfg.journal_path())?);
        }
        Ok(())
    }

    /// Writes a free-form record, e.g. `keeper_start`.
    pub fn note(&mut self, kind: &str, data: Value) -> Result<(), String> {
        self.open_journal()?;
        let now = self.clock.now();
        self.journal.as_mut().expect("opened").append(now, kind, data)
    }

    /// Runs one tick. With `dry_run` nothing is sent to the maker except
    /// reads, and nothing is written to disk: the report says what would happen.
    pub fn tick(&mut self, dry_run: bool) -> TickReport {
        let now = self.clock.now();
        let mut rep = TickReport {
            at: now,
            utc: utc(now),
            dry_run,
            ..Default::default()
        };
        let state_path = self.cfg.state_path();
        let st = match State::load(&state_path) {
            Ok(s) => s,
            Err(e) => {
                rep.error = Some(e);
                return rep;
            }
        };
        if !dry_run {
            if let Err(e) = self.open_journal() {
                rep.error = Some(e);
                return rep;
            }
        }
        let mut run = Run {
            cfg: &self.cfg,
            t: &*self.transport,
            now,
            dry: dry_run,
            journal: &mut self.journal,
            st,
            rep,
            raised: BTreeSet::new(),
            state_path,
        };
        run.go();
        run.rep.alerts_active = run
            .st
            .alerts
            .iter()
            .map(|(k, a)| Alert {
                key: k.clone(),
                severity: a.severity.clone(),
                message: a.message.clone(),
            })
            .collect();
        if !dry_run {
            run.st.last_tick = now;
            if let Err(e) = run.st.save(&run.state_path) {
                run.rep.error.get_or_insert(e);
            }
        }
        run.rep
    }
}

/// Pauses a route by hand. Takes effect at the next tick.
pub fn pause(cfg: &Config, route: &Route, reason: &str, now: u64) -> Result<(), String> {
    if cfg.route_cfg(route).is_none() {
        return Err(format!("{route} is not a route in the configuration"));
    }
    let path = cfg.pauses_path();
    let mut pauses = Pauses::load(&path)?;
    pauses.routes.insert(
        route.key(),
        crate::state::ManualPause {
            since: now,
            reason: if reason.is_empty() {
                "operator".into()
            } else {
                reason.into()
            },
        },
    );
    pauses.save(&path)
}

/// Lifts a manual pause. Returns whether there was one.
pub fn resume(cfg: &Config, route: &Route) -> Result<bool, String> {
    let path = cfg.pauses_path();
    let mut pauses = Pauses::load(&path)?;
    let had = pauses.routes.remove(&route.key()).is_some();
    pauses.save(&path)?;
    Ok(had)
}

/// A reference dated further ahead than this is refused: its age could not be
/// judged, so it would never go stale.
const MAX_CLOCK_SKEW_SECONDS: u64 = 60;

/// After this many incomplete ticks the keeper takes its own offers down: it
/// can no longer tell whether they should be out.
const BLIND_TICKS: u32 = 3;

enum Sent {
    Ok(String),
    Rejected(RpcError),
    /// No definite answer. The mutation stays pending and is replayed.
    Lost(String),
}

enum Step {
    /// The step finished; the flag says whether it changed the maker.
    Done(bool),
    /// Stop the tick: the maker's state is no longer known.
    Abort,
}

struct Snapshot {
    pairs: Vec<Versioned<PairConfiguration>>,
    prices: Vec<Versioned<LocalPrice>>,
    offers: Vec<OfferRecord>,
    balances: Balances,
    global: Vec<String>,
    pauses: Pauses,
    route_unavailable: BTreeSet<Route>,
}

struct Run<'a> {
    cfg: &'a Config,
    t: &'a dyn Transport,
    now: u64,
    dry: bool,
    journal: &'a mut Option<Journal>,
    st: State,
    rep: TickReport,
    raised: BTreeSet<String>,
    state_path: PathBuf,
}

#[derive(Deserialize)]
struct ReferenceFile {
    lez_units: u64,
    foreign_units: u64,
    #[serde(default)]
    observed_at_unix_seconds: Option<u64>,
}

/// The reference price for a rule: `(lez_units, foreign_units)`.
fn read_reference(rule: &PriceRule, now: u64) -> Result<(u64, u64), (&'static str, String)> {
    if let (Some(l), Some(f)) = (rule.reference_lez_units, rule.reference_foreign_units) {
        return Ok((l, f));
    }
    let path = rule
        .reference_file
        .as_ref()
        .ok_or(("reference_unreadable", "no reference configured".to_string()))?;
    let text = std::fs::read_to_string(path)
        .map_err(|e| ("reference_unreadable", format!("{}: {e}", path.display())))?;
    let file: ReferenceFile = serde_json::from_str(&text)
        .map_err(|e| ("reference_invalid", format!("{}: {e}", path.display())))?;
    if file.lez_units == 0 || file.foreign_units == 0 {
        return Err((
            "reference_invalid",
            format!("{}: components must be positive", path.display()),
        ));
    }
    let observed = match file.observed_at_unix_seconds {
        Some(t) => t,
        None => std::fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0),
    };
    if observed > now.saturating_add(MAX_CLOCK_SKEW_SECONDS) {
        return Err((
            "reference_in_future",
            format!(
                "{} is dated {}s ahead of this machine's clock (the time must be Unix seconds)",
                path.display(),
                observed - now
            ),
        ));
    }
    let age = now.saturating_sub(observed);
    if age > rule.reference_max_age_seconds {
        return Err((
            "reference_stale",
            format!(
                "{} is {age}s old, limit {}s",
                path.display(),
                rule.reference_max_age_seconds
            ),
        ));
    }
    Ok((file.lez_units, file.foreign_units))
}

/// What the maker holds of the asset it funds on this route, when the API
/// reports it.
fn available_funds(route: &Route, b: &Balances) -> (Option<u128>, Option<&'static str>, bool) {
    let ok = |s: &str| s == "available";
    if route.maker_funds_lez() {
        return match &b.lez {
            Some(l) if ok(&l.state) => (Some(l.balance_atomic_units), None, false),
            _ => (None, Some("the maker did not report a LEZ balance"), false),
        };
    }
    match route.pair.as_str() {
        "Bitcoin" => match &b.bitcoin {
            Some(x) if ok(&x.state) => (Some(x.trusted_sat as u128), None, false),
            _ => (None, Some("the maker did not report a Bitcoin balance"), false),
        },
        // One transparent output funds one swap, so what matters is the
        // largest output that is mature and not already committed.
        "Zcash" => match &b.zcash {
            Some(z) if ok(&z.state) => (
                Some(
                    z.outputs
                        .iter()
                        .filter(|o| o.mature && !o.committed)
                        .map(|o| o.value_zatoshis as u128)
                        .max()
                        .unwrap_or(0),
                ),
                None,
                true,
            ),
            _ => (None, Some("the maker did not report Zcash outputs"), true),
        },
        _ => (
            None,
            Some("the maker API reports no Monero balance; this route is not inventory-checked"),
            false,
        ),
    }
}

impl<'a> Run<'a> {
    fn log(&mut self, kind: &str, data: Value) {
        if self.dry {
            return;
        }
        if let Some(j) = self.journal.as_mut() {
            if let Err(e) = j.append(self.now, kind, data) {
                self.rep.warnings.push(format!("journal: {e}"));
            }
        }
    }

    fn save(&mut self) -> bool {
        if self.dry {
            return true;
        }
        match self.st.save(&self.state_path) {
            Ok(()) => true,
            Err(e) => {
                self.rep.error = Some(e);
                false
            }
        }
    }

    fn raise(&mut self, key: &str, severity: &str, message: String) {
        self.raised.insert(key.to_string());
        if self.st.alerts.contains_key(key) {
            return;
        }
        self.st.alerts.insert(
            key.to_string(),
            AlertState {
                since: self.now,
                severity: severity.to_string(),
                message: message.clone(),
            },
        );
        self.rep.alerts_raised.push(Alert {
            key: key.to_string(),
            severity: severity.to_string(),
            message: message.clone(),
        });
        let data = json!({ "key": key, "severity": severity, "message": message });
        self.alert_sink("raised", &data);
        self.log("alert_raised", data);
    }

    fn clear_alerts(&mut self) {
        let stale: Vec<String> = self
            .st
            .alerts
            .keys()
            .filter(|k| !self.raised.contains(*k))
            .cloned()
            .collect();
        for key in stale {
            if let Some(a) = self.st.alerts.remove(&key) {
                let data = json!({
                    "key": key,
                    "since": a.since,
                    "seconds": self.now.saturating_sub(a.since),
                });
                self.alert_sink("cleared", &data);
                self.log("alert_cleared", data);
                self.rep.alerts_cleared.push(key);
            }
        }
    }

    fn alert_sink(&mut self, event: &str, data: &Value) {
        if self.dry {
            return;
        }
        let Some(path) = &self.cfg.keeper.alerts_file else {
            return;
        };
        let line = json!({ "at": self.now, "utc": utc(self.now), "event": event, "alert": data });
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut f| writeln!(f, "{line}"));
        if let Err(e) = written {
            self.rep
                .warnings
                .push(format!("alerts file {}: {e}", path.display()));
        }
    }

    /// Records a tick that could not complete. Logged once per distinct error.
    fn fail(&mut self, message: String) {
        if self.st.last_error.as_deref() != Some(message.as_str()) {
            self.log("tick_error", json!({ "error": message }));
        }
        self.st.last_error = Some(message.clone());
        self.raise("tick_error", "warning", message.clone());
        self.rep.error = Some(message);
    }

    fn action(&mut self, kind: &str, route: &Route, offer_id: Option<&str>, detail: &str, outcome: &str) {
        self.rep.actions.push(Action {
            kind: kind.to_string(),
            route: route.key(),
            offer_id: offer_id.map(|s| s.to_string()),
            detail: detail.to_string(),
            outcome: outcome.to_string(),
        });
    }

    /// Sends one mutation under the durable-request rule: the id and exact
    /// body are on disk before the request leaves, and stay there until the
    /// maker gives a definite answer.
    fn send(
        &mut self,
        kind: &str,
        method: &str,
        body: String,
        request_id: String,
        route: &Route,
        offer_id: Option<&str>,
    ) -> Sent {
        self.st.pending = Some(PendingMutation {
            kind: kind.to_string(),
            method: method.to_string(),
            body: body.clone(),
            request_id,
            route: route.key(),
            offer_id: offer_id.map(|s| s.to_string()),
            created_at: self.now,
        });
        // Taking an offer down must work on a full disk too. It is safe without
        // the record: the next tick reads from the maker whether it happened.
        if !self.save() && method != maker::OFFER_WITHDRAW {
            self.st.pending = None;
            return Sent::Lost("the state file is not writable, so nothing was sent".into());
        }
        match self.t.call(method, &body) {
            Ok(r) => {
                self.st.pending = None;
                self.save();
                Sent::Ok(r)
            }
            Err(CallError::Rpc(e)) => {
                self.st.pending = None;
                self.save();
                Sent::Rejected(e)
            }
            Err(e) => Sent::Lost(e.to_string()),
        }
    }

    /// Records that a route is not offering, once per distinct cause.
    fn mark_down(&mut self, key: &str, reasons: &[String]) {
        let prev = self.st.routes.get(key).cloned();
        if matches!(&prev, Some(p) if !p.live && p.reasons == reasons) {
            return;
        }
        self.log("route_down", json!({ "route": key, "reasons": reasons }));
        let since = match &prev {
            Some(p) if !p.live => p.since,
            _ => self.now,
        };
        self.st.routes.insert(
            key.to_string(),
            RouteState {
                live: false,
                since,
                reasons: reasons.to_vec(),
            },
        );
    }

    /// The maker answers, but something the guards need cannot be read. One
    /// such tick changes nothing; from the third on, the keeper withdraws its
    /// own offers rather than leave them out unguarded until they expire.
    fn blind(&mut self, message: String) {
        self.st.blind_ticks = self.st.blind_ticks.saturating_add(1);
        self.fail(message.clone());
        if self.st.blind_ticks < BLIND_TICKS {
            return;
        }
        self.raise(
            "maker_unreadable",
            "critical",
            format!("the guards cannot be checked, so the keeper withdraws its offers: {message}"),
        );
        let Ok(offers) = maker::offers(self.t, &["active"]) else {
            return;
        };
        let cfg = self.cfg;
        let ours = format!("{}-o-", cfg.keeper.id_prefix);
        for rc in cfg.routes.iter().filter(|rc| rc.withdraw_on_pause) {
            let route = rc.route();
            let mut left = 0;
            for o in offers
                .iter()
                .filter(|o| o.status == "active" && o.offer.pair_configuration.route == route)
            {
                if !o.offer.id.starts_with(&ours) {
                    left += 1;
                    continue;
                }
                match self.withdraw(&route, o, "maker state unreadable") {
                    Step::Done(true) => {}
                    Step::Done(false) => left += 1,
                    Step::Abort => return,
                }
            }
            if left == 0 {
                self.mark_down(&route.key(), &["maker_unreadable".to_string()]);
            }
        }
    }

    fn unreachable(&mut self, cause: &str) {
        self.rep.reachable = false;
        self.rep.error = Some(format!("maker unreachable: {cause}"));
        if self.st.outage.is_none() {
            self.st.outage = Some(Outage {
                since: self.now,
                cause: cause.to_string(),
            });
            self.log("outage_start", json!({ "cause": cause }));
        }
        self.raise(
            "maker_unreachable",
            "critical",
            format!("the maker's owner API does not answer: {cause}"),
        );
        let reasons = vec!["maker_unreachable".to_string()];
        let cfg = self.cfg;
        for rc in &cfg.routes {
            let key = rc.route().key();
            self.mark_down(&key, &reasons);
            self.rep.routes.push(RouteReport {
                route: key,
                live: false,
                paused: true,
                reasons: reasons.clone(),
                target_offers: rc.target_offers,
                ..Default::default()
            });
        }
    }

    fn go(&mut self) {
        // 1. A mutation whose outcome was unclear is replayed first, with its
        //    original id and body. The maker answers a replay with the
        //    original result, so this can never apply it twice.
        //    The record comes from a file, so it is checked first: the socket
        //    has owner-level control and would take any method.
        if !self.dry {
            let refused = self
                .st
                .pending
                .clone()
                .filter(|p| !maker::MUTATIONS.contains(&p.method.as_str()));
            if let Some(p) = refused {
                self.st.pending = None;
                self.log(
                    "pending_refused",
                    json!({ "request_id": p.request_id, "method": p.method }),
                );
                self.raise(
                    "pending_refused",
                    "critical",
                    "the state file held a request the keeper never makes; it was not sent. Check who can write to the state directory".into(),
                );
                self.save();
            }
            if let Some(p) = self.st.pending.clone() {
                match self.t.call(&p.method, &p.body) {
                    Ok(_) => {
                        self.log(
                            "reconciled",
                            json!({ "request_id": p.request_id, "kind": p.kind, "route": p.route,
                                    "offer_id": p.offer_id, "outcome": "applied" }),
                        );
                        self.st.pending = None;
                        self.save();
                        self.rep.actions.push(Action {
                            kind: p.kind,
                            route: p.route,
                            offer_id: p.offer_id,
                            detail: "replayed after an unclear outcome".into(),
                            outcome: "reconciled".into(),
                        });
                    }
                    Err(CallError::Rpc(e)) => {
                        self.log(
                            "reconciled",
                            json!({ "request_id": p.request_id, "kind": p.kind, "route": p.route,
                                    "offer_id": p.offer_id, "outcome": "rejected",
                                    "code": e.code, "message": e.message }),
                        );
                        self.st.pending = None;
                        self.save();
                    }
                    Err(e) => {
                        self.unreachable(&e.to_string());
                        return;
                    }
                }
            }
        }

        // 2. Health is the reachability gate.
        let health = match maker::health(self.t) {
            Ok(h) => h,
            Err(e) => {
                self.unreachable(&e.to_string());
                return;
            }
        };
        self.rep.reachable = true;
        self.rep.ready = health.ready;
        if let Some(o) = self.st.outage.take() {
            self.log(
                "outage_end",
                json!({ "since": o.since, "seconds": self.now.saturating_sub(o.since), "cause": o.cause }),
            );
        }

        // 3. Read everything the decision needs.
        let pairs = match maker::pairs(self.t) {
            Ok(v) => v,
            Err(e) => return self.blind(format!("maker_pair_list: {e}")),
        };
        let prices = match maker::prices(self.t) {
            Ok(v) => v,
            Err(e) => return self.blind(format!("maker_local_price_list: {e}")),
        };
        // Consumed offers link a swap to the offer it came from. If that list
        // has grown past what the maker will return, fall back to open offers.
        let offers = match maker::offers(self.t, &["active", "reserved", "consumed"]) {
            Ok(v) => v,
            Err(CallError::Transport(e)) => return self.blind(format!("maker_offer_list: {e}")),
            Err(_) => match maker::offers(self.t, &["active", "reserved"]) {
                Ok(v) => {
                    self.rep.warnings.push(
                        "the full offer list is unavailable; new swaps are not linked to their offers".into(),
                    );
                    v
                }
                Err(e) => return self.blind(format!("maker_offer_list: {e}")),
            },
        };
        let swaps = match maker::swaps(self.t) {
            Ok(v) => v,
            Err(e) => return self.blind(format!("swap_history: {e}")),
        };
        let cfg = self.cfg;
        let want_zcash = cfg
            .routes
            .iter()
            .any(|r| r.pair == "Zcash" && r.direction == TAKER_SELLS_LEZ);
        let balances = match maker::balances(self.t, want_zcash) {
            Ok(b) => b,
            Err(CallError::Transport(e)) => {
                return self.blind(format!("maker_wallet_balances_v1: {e}"))
            }
            Err(e) => {
                self.rep
                    .warnings
                    .push(format!("balances unavailable: {e}"));
                Balances::default()
            }
        };
        let pauses = match Pauses::load(&cfg.pauses_path()) {
            Ok(p) => p,
            Err(e) => return self.blind(e),
        };

        // 4. Swaps: record what is new, what moved, what finished.
        let (open, attention) = self.track_swaps(&swaps, &offers);
        self.rep.open_swaps = open;
        for id in &attention {
            self.raise(
                &format!("swap_attention:{id}"),
                "critical",
                format!("swap {id} needs the operator"),
            );
        }

        // 5. Reasons that stop every route.
        let mut global: Vec<String> = Vec::new();
        let mut degraded: Vec<String> = Vec::new();
        if !health.ready {
            global.push("maker_not_ready".into());
        }
        if health.delivery == "unavailable" {
            degraded.push("delivery_unavailable".into());
        }
        if health.chat == "unavailable" {
            degraded.push("chat_unavailable".into());
        }
        if let Some(chain) = &health.lez_chain {
            if chain.degraded {
                degraded.push(
                    chain
                        .reason
                        .clone()
                        .unwrap_or_else(|| "lez_chain_degraded".into()),
                );
            }
        }
        let route_unavailable: BTreeSet<Route> = health
            .routes
            .iter()
            .filter(|r| r.state == "unavailable")
            .filter_map(|r| r.route.clone())
            .collect();
        if health.degraded && degraded.is_empty() && route_unavailable.is_empty() {
            degraded.push("degraded".into());
        }
        self.rep.degraded = degraded.clone();
        if !degraded.is_empty() {
            self.raise(
                "maker_degraded",
                "warning",
                format!("the maker reports: {}", degraded.join(", ")),
            );
            if cfg.limits.pause_when_degraded {
                global.extend(degraded);
            }
        }
        if cfg.limits.max_open_swaps > 0 && open >= cfg.limits.max_open_swaps {
            global.push("open_swap_limit".into());
        }
        if cfg.limits.pause_on_attention && !attention.is_empty() {
            global.push("swap_needs_attention".into());
        }

        let snap = Snapshot {
            pairs,
            prices,
            offers,
            balances,
            global,
            pauses,
            route_unavailable,
        };

        // 6. Each configured route.
        for rc in &cfg.routes {
            if !self.route(rc, &snap) {
                return;
            }
        }

        // 7. Heartbeat: the dated record that the keeper was running and what
        //    it saw, written even when nothing changed.
        if !self.dry
            && (self.st.last_heartbeat == 0
                || self.now.saturating_sub(self.st.last_heartbeat) >= cfg.keeper.heartbeat_seconds)
        {
            let routes: Vec<Value> = self
                .rep
                .routes
                .iter()
                .map(|r| {
                    json!({ "route": r.route, "live": r.live, "active_offers": r.active_offers,
                            "reasons": r.reasons, "inventory_available": r.inventory.available })
                })
                .collect();
            let data = json!({
                "ready": health.ready,
                "degraded": self.rep.degraded,
                "open_swaps": open,
                "lez_balance": snap.balances.lez.as_ref().map(|l| l.balance_atomic_units.to_string()),
                "bitcoin_trusted_sat": snap.balances.bitcoin.as_ref().map(|b| b.trusted_sat),
                "lez_finalized_block": health.lez_chain.as_ref().and_then(|c| c.finalized_block_id),
                "routes": routes,
            });
            self.log("heartbeat", data);
            self.st.last_heartbeat = self.now;
        }

        self.clear_alerts();
        self.st.last_error = None;
        self.st.blind_ticks = 0;
    }

    /// Returns the number of open swaps and the ids that need the operator.
    fn track_swaps(&mut self, swaps: &[SwapSummary], offers: &[OfferRecord]) -> (u32, Vec<String>) {
        let offer_of: BTreeMap<&str, &str> = offers
            .iter()
            .filter_map(|o| o.swap_id.as_deref().map(|s| (s, o.offer.id.as_str())))
            .collect();
        let mut open = 0u32;
        let mut attention = Vec::new();
        for s in swaps {
            let terminal = self.cfg.is_terminal(&s.phase);
            let linked = offer_of.get(s.id.as_str()).map(|x| x.to_string());
            let finished;
            let known = self.st.swaps.get(&s.id).cloned();
            let is_new = known.is_none();
            match known {
                None => {
                    let rec = SwapRecord {
                        pair: s.pair.clone(),
                        direction: s.direction.clone(),
                        phase: s.phase.clone(),
                        first_seen: self.now,
                        last_change: self.now,
                        terminal_at: None,
                        offer_id: linked,
                        attention: s.requires_attention,
                    };
                    self.log(
                        "swap_seen",
                        json!({ "swap_id": s.id, "pair": s.pair, "direction": s.direction,
                                "phase": s.phase, "offer_id": rec.offer_id }),
                    );
                    self.st.swaps.insert(s.id.clone(), rec);
                    finished = terminal;
                }
                Some(mut rec) => {
                    if rec.offer_id.is_none() {
                        rec.offer_id = linked;
                    }
                    if rec.phase != s.phase {
                        self.log(
                            "swap_phase",
                            json!({ "swap_id": s.id, "from": rec.phase, "to": s.phase }),
                        );
                        rec.phase = s.phase.clone();
                        rec.last_change = self.now;
                    }
                    rec.attention = s.requires_attention;
                    finished = terminal && rec.terminal_at.is_none();
                    self.st.swaps.insert(s.id.clone(), rec);
                }
            }
            if finished {
                self.swap_finished(s, is_new);
            }
            if !terminal {
                open += 1;
                if s.requires_attention {
                    attention.push(s.id.clone());
                }
            }
        }
        // Forget only what the maker itself no longer lists, so a finished
        // swap is never recorded twice.
        let listed: BTreeSet<&str> = swaps.iter().map(|s| s.id.as_str()).collect();
        self.st.swaps.retain(|id, _| listed.contains(id.as_str()));
        (open, attention)
    }

    fn swap_finished(&mut self, s: &SwapSummary, observed_late: bool) {
        let Some(mut rec) = self.st.swaps.get(&s.id).cloned() else {
            return;
        };
        rec.terminal_at = Some(self.now);
        // The effects are the public transaction ids a block explorer shows.
        let effects: Vec<Value> = if self.dry {
            Vec::new()
        } else {
            match maker::monitor(self.t, &s.id) {
                Ok(m) => m
                    .effects
                    .iter()
                    .filter(|e| !e.pending)
                    .map(|e| json!({ "kind": e.kind, "chain": e.chain, "transaction_id": e.transaction_id }))
                    .collect(),
                Err(_) => Vec::new(),
            }
        };
        self.log(
            "swap_finished",
            json!({
                "swap_id": s.id, "pair": s.pair, "direction": s.direction,
                "outcome": s.phase, "offer_id": rec.offer_id,
                "first_seen": rec.first_seen,
                "seconds": self.now.saturating_sub(rec.first_seen),
                // True when the swap had already ended before the keeper first saw it.
                "observed_late": observed_late,
                "effects": effects,
            }),
        );
        self.st.swaps.insert(s.id.clone(), rec);
    }

    fn withdraw(&mut self, route: &Route, o: &OfferRecord, why: &str) -> Step {
        if self.dry {
            self.action("withdraw", route, Some(&o.offer.id), why, "planned");
            return Step::Done(true);
        }
        let request_id = self.st.new_id(&self.cfg.keeper.id_prefix, 'w', self.now);
        let body = maker::withdraw_body(&request_id, &o.offer.id, o.revision);
        match self.send("withdraw", maker::OFFER_WITHDRAW, body, request_id, route, Some(&o.offer.id)) {
            Sent::Ok(_) => {
                self.action("withdraw", route, Some(&o.offer.id), why, "ok");
                self.log(
                    "offer_withdrawn",
                    json!({ "route": route.key(), "offer_id": o.offer.id, "why": why }),
                );
                Step::Done(true)
            }
            Sent::Rejected(e) => {
                // Usually a taker reserved the offer first. That swap is now
                // the maker's to complete; the keeper leaves it alone.
                self.action(
                    "withdraw",
                    route,
                    Some(&o.offer.id),
                    why,
                    &format!("rejected ({})", e.code),
                );
                self.log(
                    "withdraw_rejected",
                    json!({ "route": route.key(), "offer_id": o.offer.id, "code": e.code, "message": e.message }),
                );
                Step::Done(false)
            }
            Sent::Lost(m) => {
                self.fail(format!("withdraw {}: outcome unclear, will replay: {m}", o.offer.id));
                Step::Abort
            }
        }
    }

    fn publish(&mut self, route: &Route, revs: Option<(u64, u64)>, price: &LocalPrice, ttl: u64) -> Step {
        let Some((pair_rev, price_rev)) = revs.filter(|_| !self.dry) else {
            self.action("publish", route, None, "new offer", "planned");
            return Step::Done(true);
        };
        let prefix = &self.cfg.keeper.id_prefix;
        let offer_id = self.st.new_id(prefix, 'o', self.now);
        let request_id = self.st.new_id(prefix, 'p', self.now);
        let body = maker::publish_body(&request_id, &offer_id, route, pair_rev, price_rev);
        match self.send("publish", maker::OFFER_PUBLISH, body, request_id, route, Some(&offer_id)) {
            Sent::Ok(_) => {
                self.action("publish", route, Some(&offer_id), "new offer", "ok");
                self.log(
                    "offer_published",
                    json!({
                        "route": route.key(), "offer_id": offer_id,
                        "lez_units_per_lot": price.lez_units_per_lot,
                        "foreign_units_per_lot": price.foreign_units_per_lot,
                        "pair_revision": pair_rev, "price_revision": price_rev,
                        "expires_at": self.now + ttl,
                    }),
                );
                Step::Done(true)
            }
            Sent::Rejected(e) => {
                self.action(
                    "publish",
                    route,
                    Some(&offer_id),
                    "new offer",
                    &format!("rejected ({})", e.code),
                );
                self.log(
                    "publish_rejected",
                    json!({ "route": route.key(), "code": e.code, "message": e.message }),
                );
                self.raise(
                    &format!("publish_failed:{}", route.key()),
                    "warning",
                    format!("{route}: the maker refused a new offer ({}): {}", e.code, e.message),
                );
                Step::Done(false)
            }
            Sent::Lost(m) => {
                self.fail(format!("publish on {route}: outcome unclear, will replay: {m}"));
                Step::Abort
            }
        }
    }

    /// Handles one route. Returns false when the tick must stop.
    fn route(&mut self, rc: &RouteCfg, snap: &Snapshot) -> bool {
        let route = rc.route();
        let key = route.key();
        let cfg = self.cfg;
        let mut reasons = snap.global.clone();
        if let Some(p) = snap.pauses.routes.get(&key) {
            reasons.push(format!("manual: {}", p.reason));
        }
        if snap.route_unavailable.contains(&route) {
            reasons.push("route_chain_unavailable".into());
        }

        let cur_pair = snap.pairs.iter().find(|p| p.value.route == route);
        let cur_price = snap.prices.iter().find(|p| p.value.route == route);

        // The configuration the keeper wants on the maker.
        let desired_cfg: Option<PairConfiguration> = match (
            rc.minimum_foreign_units,
            rc.maximum_foreign_units,
            rc.offer_ttl_seconds,
        ) {
            (Some(min), Some(max), Some(ttl)) => Some(PairConfiguration {
                route: route.clone(),
                enabled: true,
                price_source: "local".into(),
                minimum_foreign_units: min,
                maximum_foreign_units: max,
                offer_ttl_seconds: ttl,
            }),
            _ => cur_pair.map(|p| p.value.clone()),
        };
        match &desired_cfg {
            None => reasons.push("route_not_configured".into()),
            Some(c) => {
                if !c.enabled {
                    reasons.push("route_disabled".into());
                }
                // Guarded publication uses the local price row. A route fed by
                // a Logos price module is left to the maker's own publisher.
                if c.price_source != "local" {
                    reasons.push("price_source_not_local".into());
                }
            }
        }

        // The price the keeper wants quoted.
        let mut desired_price = cur_price.map(|p| p.value.clone());
        let mut price_problem = false;
        if let Some(rule) = &rc.price {
            match read_reference(rule, self.now) {
                Ok((l, f)) => match ratio::quote(
                    l,
                    f,
                    rule.foreign_units_per_lot,
                    rule.spread_bps,
                    route.maker_funds_lez(),
                ) {
                    Ok((lez, lot)) => {
                        let candidate = LocalPrice {
                            route: route.clone(),
                            lez_units_per_lot: lez,
                            foreign_units_per_lot: lot,
                        };
                        let old = cur_price
                            .map(|cp| (cp.value.lez_units_per_lot, cp.value.foreign_units_per_lot));
                        let small_move = old
                            .is_some_and(|o| ratio::change_bps(o, (lez, lot)) < rule.min_change_bps as f64);
                        // Measured from the lower price, so a fall to a tenth
                        // counts as much as a rise to ten times.
                        let jump = old.map_or(0.0, |o| {
                            ratio::change_bps(o, (lez, lot)).max(ratio::change_bps((lez, lot), o))
                        });
                        if rule.reference_file.is_some()
                            && rule.max_change_bps > 0
                            && jump > rule.max_change_bps as f64
                        {
                            price_problem = true;
                            reasons.push("price_jump".into());
                            self.rep.warnings.push(format!(
                                "{route}: the reference asks for {lez}/{lot}, more than {} bps from the maker's price; if it is right, raise price.max_change_bps",
                                rule.max_change_bps
                            ));
                        } else if !small_move {
                            desired_price = Some(candidate);
                        }
                    }
                    Err(e) => {
                        price_problem = true;
                        reasons.push(format!("price_rule_{e}"));
                    }
                },
                Err((code, detail)) => {
                    price_problem = true;
                    reasons.push(code.to_string());
                    self.rep.warnings.push(format!("{route}: {detail}"));
                }
            }
        }
        if desired_price.is_none() && !price_problem {
            reasons.push("price_not_configured".into());
        }

        // Inventory: can the maker back the offers it would have out?
        let mut inventory = InventoryView {
            asset: route.funding_asset().to_string(),
            ..Default::default()
        };
        if let (Some(c), Some(p)) = (&desired_cfg, &desired_price) {
            let per_offer: u128 = if route.maker_funds_lez() {
                ratio::lez_for(
                    c.maximum_foreign_units,
                    p.lez_units_per_lot,
                    p.foreign_units_per_lot,
                )
            } else {
                c.maximum_foreign_units as u128
            };
            let icfg = rc.inventory.clone().unwrap_or_default();
            let (available, note, single_output) = available_funds(&route, &snap.balances);
            let needed = if single_output {
                per_offer
            } else {
                per_offer.saturating_mul(rc.target_offers as u128)
            }
            .saturating_add(icfg.fee_reserve as u128);
            let floor = needed.max(icfg.pause_below.unwrap_or(0) as u128);
            inventory.required = Some(floor.to_string());
            inventory.note = note.map(|s| s.to_string());
            if let Some(a) = available {
                inventory.available = Some(a.to_string());
                if a < floor {
                    reasons.push("inventory_low".into());
                    self.raise(
                        &format!("inventory_low:{key}"),
                        "critical",
                        format!(
                            "{route}: {} balance {a} is below the {floor} needed to back its offers",
                            inventory.asset
                        ),
                    );
                } else if let Some(w) = icfg.warn_below {
                    if a < w as u128 {
                        self.raise(
                            &format!("inventory_warn:{key}"),
                            "warning",
                            format!("{route}: {} balance {a} is below the warning level {w}", inventory.asset),
                        );
                    }
                }
            } else if route.funding_asset() != "Monero" && !icfg.allow_unknown_balance {
                // The maker API never reports Monero; anything else missing
                // is a fault, and an unknown balance cannot back an offer.
                reasons.push("balance_unknown".into());
            }
        }

        let paused = !reasons.is_empty();
        let ours = format!("{}-o-", cfg.keeper.id_prefix);
        let active: Vec<&OfferRecord> = snap
            .offers
            .iter()
            .filter(|o| o.status == "active" && o.offer.pair_configuration.route == route)
            .collect();
        let mut active_count = active.len() as i64;
        let mut down_reasons = reasons.clone();

        if paused {
            if rc.withdraw_on_pause {
                for o in active.iter().filter(|o| o.offer.id.starts_with(&ours)) {
                    match self.withdraw(&route, o, "route paused") {
                        Step::Done(true) => active_count -= 1,
                        Step::Done(false) => {}
                        Step::Abort => return false,
                    }
                }
            }
            let manual_only = reasons.iter().all(|r| r.starts_with("manual: "));
            self.raise(
                &format!("route_paused:{key}"),
                if manual_only { "info" } else { "warning" },
                format!("{route} is not offering: {}", reasons.join(", ")),
            );
        } else if let (Some(want_cfg), Some(want_price)) = (&desired_cfg, &desired_price) {
            let managing = rc.manages_configuration() || rc.price.is_some();
            let needs_save = managing
                && (cur_pair.map(|p| &p.value) != Some(want_cfg)
                    || cur_price.map(|p| &p.value) != Some(want_price));
            let mut revs: Option<(u64, u64)> = match (cur_pair, cur_price) {
                (Some(a), Some(b)) => Some((a.revision, b.revision)),
                _ => None,
            };
            let mut save_failed = false;
            if needs_save {
                let detail = format!(
                    "price {}/{} lot, bounds {}..{}, ttl {}s",
                    want_price.lez_units_per_lot,
                    want_price.foreign_units_per_lot,
                    want_cfg.minimum_foreign_units,
                    want_cfg.maximum_foreign_units,
                    want_cfg.offer_ttl_seconds
                );
                if self.dry {
                    self.action("route_save", &route, None, &detail, "planned");
                    revs = None;
                } else {
                    let request_id = self.st.new_id(&cfg.keeper.id_prefix, 's', self.now);
                    let body = maker::route_save_body(
                        &request_id,
                        cur_pair.map(|p| p.revision),
                        cur_price.map(|p| p.revision),
                        want_cfg,
                        want_price,
                    );
                    match self.send("route_save", maker::ROUTE_SAVE, body, request_id, &route, None) {
                        Sent::Ok(raw) => match serde_json::from_str::<RouteCommit>(&raw) {
                            Ok(c) => {
                                revs = Some((c.pair_revision, c.price_revision));
                                self.action("route_save", &route, None, &detail, "ok");
                                self.log(
                                    "route_saved",
                                    json!({
                                        "route": key,
                                        "lez_units_per_lot": want_price.lez_units_per_lot,
                                        "foreign_units_per_lot": want_price.foreign_units_per_lot,
                                        "previous_price": cur_price.map(|p| [p.value.lez_units_per_lot, p.value.foreign_units_per_lot]),
                                        "minimum_foreign_units": want_cfg.minimum_foreign_units,
                                        "maximum_foreign_units": want_cfg.maximum_foreign_units,
                                        "offer_ttl_seconds": want_cfg.offer_ttl_seconds,
                                        "pair_revision": c.pair_revision,
                                        "price_revision": c.price_revision,
                                    }),
                                );
                            }
                            Err(e) => {
                                self.fail(format!("route_save on {route}: unexpected result: {e}"));
                                return false;
                            }
                        },
                        Sent::Rejected(e) => {
                            save_failed = true;
                            self.action("route_save", &route, None, &detail, &format!("rejected ({})", e.code));
                            self.log(
                                "route_save_rejected",
                                json!({ "route": key, "code": e.code, "message": e.message }),
                            );
                            self.raise(
                                &format!("route_save_failed:{key}"),
                                "warning",
                                format!("{route}: the maker refused the new terms ({}): {}", e.code, e.message),
                            );
                        }
                        Sent::Lost(m) => {
                            self.fail(format!("route_save on {route}: outcome unclear, will replay: {m}"));
                            return false;
                        }
                    }
                }
            }

            if !save_failed {
                // Offers that carry other terms than the current ones.
                let mut fresh: i64 = 0;
                for o in &active {
                    let current = revs
                        .map(|(a, b)| {
                            o.offer.pair_configuration_revision == a
                                && o.offer.price_source_revision == b
                        })
                        .unwrap_or(false);
                    if !current {
                        if rc.replace_stale_offers && o.offer.id.starts_with(&ours) {
                            match self.withdraw(&route, o, "outdated terms") {
                                Step::Done(true) => active_count -= 1,
                                Step::Done(false) => {}
                                Step::Abort => return false,
                            }
                        }
                        continue;
                    }
                    let left = o.offer.expires_at_unix_seconds.saturating_sub(self.now);
                    if left > rc.renew_before_seconds {
                        fresh += 1;
                    }
                }
                let missing = rc.target_offers as i64 - fresh;
                if missing > 0 && revs.is_none() && !self.dry {
                    // No saved terms on the maker and nothing in the keeper's
                    // configuration to save: there is nothing to publish.
                    down_reasons.push("route_not_configured".into());
                }
                for _ in 0..missing.max(0) {
                    if revs.is_none() && !self.dry {
                        break;
                    }
                    match self.publish(&route, revs, want_price, want_cfg.offer_ttl_seconds) {
                        Step::Done(true) => active_count += 1,
                        Step::Done(false) => {
                            down_reasons.push("publish_rejected".into());
                            break;
                        }
                        Step::Abort => return false,
                    }
                }
            } else {
                down_reasons.push("route_save_rejected".into());
            }
        }

        let live = active_count > 0;
        if !live && down_reasons.is_empty() {
            down_reasons.push("no_live_offer".into());
        }
        let recorded = if live { Vec::new() } else { down_reasons.clone() };
        let prev = self.st.routes.get(&key).cloned();
        let changed = match &prev {
            None => true,
            Some(p) => p.live != live || p.reasons != recorded,
        };
        if changed {
            if live {
                let down_for = match &prev {
                    Some(p) if !p.live => Some(self.now.saturating_sub(p.since)),
                    _ => None,
                };
                self.log(
                    "route_live",
                    json!({ "route": key, "active_offers": active_count, "down_seconds": down_for }),
                );
            } else {
                self.log("route_down", json!({ "route": key, "reasons": recorded }));
            }
            let since = match &prev {
                Some(p) if p.live == live => p.since,
                _ => self.now,
            };
            self.st.routes.insert(
                key.clone(),
                RouteState {
                    live,
                    since,
                    reasons: recorded,
                },
            );
        }

        self.rep.routes.push(RouteReport {
            route: key,
            live,
            paused,
            reasons: if paused { reasons } else if live { Vec::new() } else { down_reasons },
            active_offers: active_count.max(0) as u32,
            target_offers: rc.target_offers,
            price: desired_price
                .as_ref()
                .map(|p| [p.lez_units_per_lot, p.foreign_units_per_lot]),
            next_expiry: active.iter().map(|o| o.offer.expires_at_unix_seconds).min(),
            inventory,
        });
        true
    }
}
