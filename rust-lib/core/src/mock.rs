//! An in-memory maker that follows the documented owner API contract:
//! revision guards, request-id replay, one-reservation offers with a TTL, and
//! the documented error codes. It stands in for the real maker in the tests
//! and in the local demo.
//!
//! It models the API surface, not the swap protocol: swaps move only when a
//! test or the demo tells them to.

use crate::clock::Clock;
use crate::rpc::{
    CallError, RpcError, Transport, CONFLICT, INVALID_PARAMS, METHOD_NOT_FOUND, NOT_FOUND,
    UNAVAILABLE,
};
use crate::types::*;
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
struct MockSwap {
    summary: SwapSummary,
    effects: Vec<Effect>,
}

/// How the next mutation should misbehave.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fault {
    /// Apply the mutation, then lose the reply. The caller sees a transport
    /// error although the change happened.
    LoseReplyAfterApplying,
    /// Drop the request before it is applied.
    DropBeforeApplying,
}

struct Inner {
    ready: bool,
    delivery: String,
    chat: String,
    lez_stall_reason: Option<String>,
    route_health: BTreeMap<Route, String>,
    pairs: BTreeMap<Route, Versioned<PairConfiguration>>,
    prices: BTreeMap<Route, Versioned<LocalPrice>>,
    offers: Vec<OfferRecord>,
    swaps: Vec<MockSwap>,
    /// request_id -> (method, body, result)
    requests: BTreeMap<String, (String, String, String)>,
    balances: Balances,
    unreachable: bool,
    fault: Option<Fault>,
    /// A read that fails until it is cleared.
    broken_read: Option<String>,
    calls: Vec<String>,
    next_swap: u64,
}

pub struct MockMaker {
    inner: Mutex<Inner>,
    clock: Arc<dyn Clock>,
}

fn err(code: i64, message: &str) -> RpcError {
    RpcError {
        code,
        message: message.to_string(),
        data: None,
    }
}

fn is_mutation(method: &str) -> bool {
    matches!(
        method,
        "maker_local_route_save_v1" | "maker_offer_publish_v1" | "maker_offer_withdraw"
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteSaveReq {
    request_id: String,
    expected_pair_revision: Option<u64>,
    expected_price_revision: Option<u64>,
    configuration: PairConfiguration,
    price: LocalPrice,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishReq {
    schema_version: u32,
    request_id: String,
    offer_id: String,
    route: Route,
    expected_pair_revision: u64,
    expected_price_revision: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WithdrawReq {
    request_id: String,
    offer_id: String,
    expected_revision: u64,
}

#[derive(Deserialize, Default)]
struct OfferListReq {
    #[serde(default)]
    states: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct IdReq {
    id: String,
}

impl MockMaker {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            inner: Mutex::new(Inner {
                ready: true,
                delivery: "available".into(),
                chat: "available".into(),
                lez_stall_reason: None,
                route_health: BTreeMap::new(),
                pairs: BTreeMap::new(),
                prices: BTreeMap::new(),
                offers: Vec::new(),
                swaps: Vec::new(),
                requests: BTreeMap::new(),
                balances: Balances {
                    bitcoin: Some(BitcoinBalance {
                        state: "available".into(),
                        trusted_sat: 100_000_000,
                        ..Default::default()
                    }),
                    lez: Some(LezBalance {
                        state: "available".into(),
                        balance_atomic_units: 1_000_000_000_000,
                        owner_account_base58: Some("MockMakerAccount1111111111111111".into()),
                    }),
                    zcash: None,
                },
                unreachable: false,
                fault: None,
                broken_read: None,
                calls: Vec::new(),
                next_swap: 1,
            }),
        }
    }

    // ---- controls for tests and the demo -------------------------------

    pub fn set_unreachable(&self, v: bool) {
        self.inner.lock().unwrap().unreachable = v;
    }
    pub fn set_fault(&self, f: Option<Fault>) {
        self.inner.lock().unwrap().fault = f;
    }
    /// Makes one read method answer with something unusable.
    pub fn set_broken_read(&self, method: Option<&str>) {
        self.inner.lock().unwrap().broken_read = method.map(|m| m.to_string());
    }
    pub fn set_lez_balance_state(&self, state: &str) {
        if let Some(l) = self.inner.lock().unwrap().balances.lez.as_mut() {
            l.state = state.into();
        }
    }
    pub fn set_ready(&self, v: bool) {
        self.inner.lock().unwrap().ready = v;
    }
    pub fn set_delivery(&self, state: &str) {
        self.inner.lock().unwrap().delivery = state.into();
    }
    pub fn set_lez_stall(&self, reason: Option<&str>) {
        self.inner.lock().unwrap().lez_stall_reason = reason.map(|s| s.to_string());
    }
    pub fn set_route_health(&self, route: &Route, state: &str) {
        self.inner
            .lock()
            .unwrap()
            .route_health
            .insert(route.clone(), state.into());
    }
    pub fn set_lez_balance(&self, units: u128) {
        if let Some(l) = self.inner.lock().unwrap().balances.lez.as_mut() {
            l.balance_atomic_units = units;
        }
    }
    pub fn set_bitcoin_balance(&self, sat: u64) {
        if let Some(b) = self.inner.lock().unwrap().balances.bitcoin.as_mut() {
            b.trusted_sat = sat;
        }
    }
    pub fn set_zcash_outputs(&self, outputs: Vec<ZcashOutput>) {
        self.inner.lock().unwrap().balances.zcash = Some(ZcashBalance {
            state: "available".into(),
            address: Some("tmMockAddress".into()),
            outputs,
        });
    }

    /// A taker accepts an active offer: it becomes consumed and a swap opens.
    /// Returns the new swap id.
    pub fn take_offer(&self, offer_id: &str) -> Result<String, String> {
        let now = self.clock.now();
        let mut g = self.inner.lock().unwrap();
        project_expiry(&mut g, now);
        let id = format!("swap-{:04}", g.next_swap);
        let offer = g
            .offers
            .iter_mut()
            .find(|o| o.offer.id == offer_id)
            .ok_or("no such offer")?;
        if offer.status != "active" {
            return Err(format!("offer is {}", offer.status));
        }
        offer.status = "consumed".into();
        offer.revision += 1;
        offer.swap_id = Some(id.clone());
        let route = offer.offer.pair_configuration.route.clone();
        g.next_swap += 1;
        g.swaps.push(MockSwap {
            summary: SwapSummary {
                id: id.clone(),
                pair: route.pair,
                direction: route.direction,
                phase: "AwaitingTakerConfirmations".into(),
                requires_attention: false,
                pending_alerts: 0,
            },
            effects: Vec::new(),
        });
        Ok(id)
    }

    pub fn set_swap_phase(&self, swap_id: &str, phase: &str) {
        let mut g = self.inner.lock().unwrap();
        if let Some(s) = g.swaps.iter_mut().find(|s| s.summary.id == swap_id) {
            s.summary.phase = phase.into();
            if same_name(phase, "Completed") {
                s.effects = vec![
                    effect("taker_lock", "Bitcoin", "btc-lock"),
                    effect("maker_lock", "Lez", "lez-lock"),
                    effect("revealing_claim", "Lez", "lez-claim"),
                    effect("followup_claim", "Bitcoin", "btc-claim"),
                ];
            } else if same_name(phase, "Refunded") {
                s.effects = vec![
                    effect("taker_lock", "Bitcoin", "btc-lock"),
                    effect("taker_refund", "Bitcoin", "btc-refund"),
                ];
            }
        }
    }

    pub fn set_swap_attention(&self, swap_id: &str, attention: bool) {
        let mut g = self.inner.lock().unwrap();
        if let Some(s) = g.swaps.iter_mut().find(|s| s.summary.id == swap_id) {
            s.summary.requires_attention = attention;
            s.summary.pending_alerts = attention as u32;
        }
    }

    /// Every offer the maker has ever recorded, with expiry projected.
    pub fn all_offers(&self) -> Vec<OfferRecord> {
        let now = self.clock.now();
        let mut g = self.inner.lock().unwrap();
        project_expiry(&mut g, now);
        g.offers.clone()
    }

    pub fn active_offers(&self, route: &Route) -> Vec<OfferRecord> {
        self.all_offers()
            .into_iter()
            .filter(|o| o.status == "active" && &o.offer.pair_configuration.route == route)
            .collect()
    }

    pub fn price(&self, route: &Route) -> Option<LocalPrice> {
        self.inner
            .lock()
            .unwrap()
            .prices
            .get(route)
            .map(|p| p.value.clone())
    }

    /// Method names in the order they were called.
    pub fn calls(&self) -> Vec<String> {
        self.inner.lock().unwrap().calls.clone()
    }

    pub fn mutation_count(&self) -> usize {
        self.calls().iter().filter(|m| is_mutation(m)).count()
    }

    // ---- the owner API ---------------------------------------------------

    /// One owner API call. `param` is the object inside `params`.
    pub fn handle(&self, method: &str, param: &str) -> Result<String, RpcError> {
        let now = self.clock.now();
        let mut g = self.inner.lock().unwrap();
        g.calls.push(method.to_string());
        project_expiry(&mut g, now);
        let bad = |e: serde_json::Error| err(INVALID_PARAMS, &format!("invalid params: {e}"));

        // Demo controls, reachable over the socket by the bundled demo only.
        if let Some(control) = method.strip_prefix("mock_") {
            drop(g);
            return self.control(control, param);
        }

        match method {
            "maker_health" => {
                let routes: Vec<RouteHealth> = g
                    .route_health
                    .iter()
                    .map(|(r, s)| RouteHealth {
                        route: Some(r.clone()),
                        state: s.clone(),
                    })
                    .collect();
                let stalled = g.lez_stall_reason.is_some();
                let degraded = g.delivery == "unavailable"
                    || g.chat == "unavailable"
                    || stalled
                    || routes.iter().any(|r| r.state == "unavailable");
                let h = Health {
                    schema_version: 1,
                    ready: g.ready,
                    degraded,
                    delivery: g.delivery.clone(),
                    chat: g.chat.clone(),
                    routes,
                    lez_chain: Some(LezChain {
                        degraded: stalled,
                        reason: g.lez_stall_reason.clone(),
                        finalized_block_id: Some(now / 60),
                        tip_block_id: Some(now / 60 + 50),
                        finalized_flat_seconds: Some(if stalled { 900 } else { 30 }),
                    }),
                };
                Ok(serde_json::to_string(&h).unwrap())
            }
            "maker_wallet_balances_v1" => Ok(serde_json::to_string(&g.balances).unwrap()),
            "maker_pair_list" => {
                Ok(serde_json::to_string(&g.pairs.values().collect::<Vec<_>>()).unwrap())
            }
            "maker_local_price_list" => {
                Ok(serde_json::to_string(&g.prices.values().collect::<Vec<_>>()).unwrap())
            }
            "maker_offer_list" => {
                let req: OfferListReq = serde_json::from_str(param).map_err(bad)?;
                let list: Vec<&OfferRecord> = g
                    .offers
                    .iter()
                    .filter(|o| match &req.states {
                        Some(states) => states.contains(&o.status),
                        None => true,
                    })
                    .collect();
                Ok(serde_json::to_string(&list).unwrap())
            }
            "swap_history" => Ok(serde_json::to_string(
                &g.swaps.iter().map(|s| &s.summary).collect::<Vec<_>>(),
            )
            .unwrap()),
            "maker_actor_monitor_v1" => {
                let req: IdReq = serde_json::from_str(param).map_err(bad)?;
                let s = g
                    .swaps
                    .iter()
                    .find(|s| s.summary.id == req.id)
                    .ok_or_else(|| err(NOT_FOUND, "no such swap"))?;
                Ok(json!({
                    "schema_version": 1,
                    "swap_id": s.summary.id,
                    "schedule_state": "idle",
                    "effects": s.effects,
                })
                .to_string())
            }
            m if is_mutation(m) => {
                // Extract the request id first: replay is decided before anything else.
                let request_id = serde_json::from_str::<serde_json::Value>(param)
                    .ok()
                    .and_then(|v| v.get("request_id").and_then(|r| r.as_str().map(String::from)))
                    .ok_or_else(|| err(INVALID_PARAMS, "request_id is required"))?;
                if !crate::maker::valid_id(&request_id) {
                    return Err(err(INVALID_PARAMS, "request_id grammar"));
                }
                if let Some((prev_method, prev_body, prev_result)) = g.requests.get(&request_id) {
                    if prev_method == m && same_json(prev_body, param) {
                        return Ok(mark_replay(prev_result));
                    }
                    return Err(err(CONFLICT, "request_id reused with a different payload"));
                }
                if g.fault == Some(Fault::DropBeforeApplying) {
                    // Signalled to the transport layer through a marker error.
                    return Err(err(i64::MIN, "fault: dropped"));
                }
                let result = match m {
                    "maker_local_route_save_v1" => route_save(&mut g, param).map_err(|e| e)?,
                    "maker_offer_publish_v1" => publish(&mut g, param, now)?,
                    _ => withdraw(&mut g, param)?,
                };
                g.requests
                    .insert(request_id, (m.to_string(), param.to_string(), result.clone()));
                if g.fault == Some(Fault::LoseReplyAfterApplying) {
                    return Err(err(i64::MIN, "fault: reply lost"));
                }
                Ok(result)
            }
            _ => Err(err(METHOD_NOT_FOUND, "method not found")),
        }
    }

    fn control(&self, control: &str, param: &str) -> Result<String, RpcError> {
        let v: serde_json::Value = serde_json::from_str(param)
            .map_err(|e| err(INVALID_PARAMS, &format!("invalid params: {e}")))?;
        let text = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        match control {
            "take_offer" => self
                .take_offer(&text("offer_id"))
                .map(|id| json!({ "swap_id": id }).to_string())
                .map_err(|e| err(UNAVAILABLE, &e)),
            "take_first" => {
                let route = Route::new(&text("pair"), &text("direction"));
                let first = self
                    .active_offers(&route)
                    .into_iter()
                    .next()
                    .ok_or_else(|| err(NOT_FOUND, "no active offer on that route"))?;
                self.take_offer(&first.offer.id)
                    .map(|id| json!({ "swap_id": id, "offer_id": first.offer.id }).to_string())
                    .map_err(|e| err(UNAVAILABLE, &e))
            }
            "set_swap_phase" => {
                self.set_swap_phase(&text("swap_id"), &text("phase"));
                Ok("{}".into())
            }
            "set_lez_balance" => {
                let units = v
                    .get("units")
                    .and_then(|x| x.as_u64())
                    .ok_or_else(|| err(INVALID_PARAMS, "units"))?;
                self.set_lez_balance(units as u128);
                Ok("{}".into())
            }
            "set_lez_stall" => {
                let reason = text("reason");
                self.set_lez_stall(if reason.is_empty() { None } else { Some(&reason) });
                Ok("{}".into())
            }
            _ => Err(err(METHOD_NOT_FOUND, "unknown mock control")),
        }
    }
}

fn effect(kind: &str, chain: &str, tx: &str) -> Effect {
    Effect {
        kind: kind.into(),
        chain: chain.into(),
        transaction_id: Some(tx.into()),
        pending: false,
    }
}

fn same_json(a: &str, b: &str) -> bool {
    match (
        serde_json::from_str::<serde_json::Value>(a),
        serde_json::from_str::<serde_json::Value>(b),
    ) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

fn mark_replay(result: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(result) {
        Ok(mut v) => {
            v["was_replay"] = json!(true);
            v.to_string()
        }
        Err(_) => result.to_string(),
    }
}

fn project_expiry(g: &mut Inner, now: u64) {
    for o in g.offers.iter_mut() {
        if o.status == "active" && o.offer.expires_at_unix_seconds <= now {
            o.status = "expired".into();
            o.revision += 1;
        }
    }
}

fn route_save(g: &mut Inner, param: &str) -> Result<String, RpcError> {
    let req: RouteSaveReq = serde_json::from_str(param)
        .map_err(|e| err(INVALID_PARAMS, &format!("invalid params: {e}")))?;
    let _ = &req.request_id;
    let c = &req.configuration;
    let p = &req.price;
    if c.route != p.route {
        return Err(err(INVALID_PARAMS, "configuration and price routes differ"));
    }
    if !PAIRS.contains(&c.route.pair.as_str())
        || (c.route.direction != TAKER_SELLS_FOREIGN && c.route.direction != TAKER_SELLS_LEZ)
        || (c.route.pair == "Monero" && c.route.direction != TAKER_SELLS_LEZ)
    {
        return Err(err(INVALID_PARAMS, "unsupported route"));
    }
    if c.minimum_foreign_units == 0
        || c.maximum_foreign_units < c.minimum_foreign_units
        || !(1..=86_400).contains(&c.offer_ttl_seconds)
    {
        return Err(err(INVALID_PARAMS, "invalid bounds or ttl"));
    }
    if c.price_source != "local" && c.price_source != "logos_c_api" {
        return Err(err(INVALID_PARAMS, "unknown price source"));
    }
    if p.lez_units_per_lot == 0
        || p.foreign_units_per_lot == 0
        || p.lez_units_per_lot > MAX_LOT_COMPONENT
        || p.foreign_units_per_lot > MAX_LOT_COMPONENT
        || crate::ratio::gcd(p.lez_units_per_lot, p.foreign_units_per_lot) != 1
    {
        return Err(err(INVALID_PARAMS, "price must be a reduced positive ratio"));
    }
    let cur_pair = g.pairs.get(&c.route).map(|v| v.revision);
    let cur_price = g.prices.get(&c.route).map(|v| v.revision);
    if cur_pair != req.expected_pair_revision || cur_price != req.expected_price_revision {
        return Err(err(CONFLICT, "stale revision"));
    }
    let pair_revision = cur_pair.unwrap_or(0) + 1;
    let price_revision = cur_price.unwrap_or(0) + 1;
    g.pairs.insert(
        c.route.clone(),
        Versioned {
            revision: pair_revision,
            value: c.clone(),
        },
    );
    g.prices.insert(
        c.route.clone(),
        Versioned {
            revision: price_revision,
            value: p.clone(),
        },
    );
    Ok(json!({
        "pair_revision": pair_revision,
        "price_revision": price_revision,
        "was_replay": false,
    })
    .to_string())
}

fn publish(g: &mut Inner, param: &str, now: u64) -> Result<String, RpcError> {
    let req: PublishReq = serde_json::from_str(param)
        .map_err(|e| err(INVALID_PARAMS, &format!("invalid params: {e}")))?;
    let _ = &req.request_id;
    if req.schema_version != 1 {
        return Err(err(INVALID_PARAMS, "schema_version must be 1"));
    }
    if !crate::maker::valid_id(&req.offer_id) {
        return Err(err(INVALID_PARAMS, "offer_id grammar"));
    }
    if g.delivery == "unavailable" {
        return Err(err(UNAVAILABLE, "delivery unavailable"));
    }
    let pair = g
        .pairs
        .get(&req.route)
        .ok_or_else(|| err(UNAVAILABLE, "route is not configured"))?
        .clone();
    let price = g
        .prices
        .get(&req.route)
        .ok_or_else(|| err(UNAVAILABLE, "route has no local price"))?
        .clone();
    if pair.revision != req.expected_pair_revision || price.revision != req.expected_price_revision
    {
        return Err(err(CONFLICT, "stale revision"));
    }
    if !pair.value.enabled {
        return Err(err(UNAVAILABLE, "route is disabled"));
    }
    if g.offers.iter().any(|o| o.offer.id == req.offer_id) {
        return Err(err(CONFLICT, "duplicate offer id"));
    }
    g.offers.push(OfferRecord {
        revision: 1,
        status: "active".into(),
        swap_id: None,
        offer: Offer {
            id: req.offer_id,
            expires_at_unix_seconds: now + pair.value.offer_ttl_seconds,
            pair_configuration: pair.value,
            price: price.value,
            pair_configuration_revision: pair.revision,
            price_source_revision: price.revision,
            price_observed_at_unix_seconds: now,
            created_at_unix_seconds: now,
        },
    });
    Ok(json!({ "revision": 1, "was_replay": false }).to_string())
}

fn withdraw(g: &mut Inner, param: &str) -> Result<String, RpcError> {
    let req: WithdrawReq = serde_json::from_str(param)
        .map_err(|e| err(INVALID_PARAMS, &format!("invalid params: {e}")))?;
    let _ = &req.request_id;
    let offer = g
        .offers
        .iter_mut()
        .find(|o| o.offer.id == req.offer_id)
        .ok_or_else(|| err(NOT_FOUND, "no such offer"))?;
    if offer.revision != req.expected_revision {
        return Err(err(CONFLICT, "stale revision"));
    }
    if offer.status != "active" {
        return Err(err(UNAVAILABLE, "offer is not withdrawable"));
    }
    offer.status = "withdrawn".into();
    offer.revision += 1;
    Ok(json!({ "revision": offer.revision, "was_replay": false }).to_string())
}

/// Lets the engine talk to the mock directly, without a socket.
pub struct InProcess(pub Arc<MockMaker>);

impl Transport for InProcess {
    fn call(&self, method: &str, param: &str) -> Result<String, CallError> {
        if self.0.inner.lock().unwrap().unreachable {
            return Err(CallError::Transport("connect: connection refused".into()));
        }
        if self.0.inner.lock().unwrap().broken_read.as_deref() == Some(method) {
            return Err(CallError::Protocol("reply exceeds the size limit".into()));
        }
        match self.0.handle(method, param) {
            Ok(r) => Ok(r),
            Err(e) if e.code == i64::MIN => {
                // A one-shot fault: clear it so the retry goes through.
                self.0.set_fault(None);
                Err(CallError::Transport(e.message))
            }
            Err(e) => Err(CallError::Rpc(e)),
        }
    }
}
