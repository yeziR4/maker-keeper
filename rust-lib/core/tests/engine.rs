//! The engine driven against the in-memory maker, with time moved by hand.

use maker_keeper_core::clock::{Clock, ManualClock};
use maker_keeper_core::config::Config;
use maker_keeper_core::engine::{self, Engine, TickReport};
use maker_keeper_core::journal;
use maker_keeper_core::mock::{Fault, InProcess, MockMaker};
use maker_keeper_core::state::State;
use maker_keeper_core::types::*;
use std::path::PathBuf;
use std::sync::Arc;

const T0: u64 = 1_800_000_000;

struct Rig {
    clock: Arc<ManualClock>,
    maker: Arc<MockMaker>,
    engine: Engine,
    dir: PathBuf,
}

impl Rig {
    fn tick(&mut self) -> TickReport {
        self.engine.tick(false)
    }
    fn kinds(&self) -> Vec<String> {
        let (records, _) = journal::read_verified(&self.engine.cfg.journal_path()).unwrap();
        records.into_iter().map(|r| r.kind).collect()
    }
    fn count(&self, kind: &str) -> usize {
        self.kinds().iter().filter(|k| *k == kind).count()
    }
    fn state(&self) -> State {
        State::load(&self.engine.cfg.state_path()).unwrap()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn rig(name: &str, body: &str) -> Rig {
    let dir = std::env::temp_dir().join(format!("mk-engine-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let clock = Arc::new(ManualClock::new(T0));
    let maker = Arc::new(MockMaker::new(clock.clone()));
    let body = body.replace("{dir}", &dir.display().to_string());
    let text = format!(
        "[maker]\ntcp = \"127.0.0.1:1\"\n[keeper]\nstate_dir = '{}'\nheartbeat_seconds = 300\n{body}",
        dir.display()
    );
    let cfg = Config::parse(&text).unwrap();
    let engine = Engine::new(cfg, Box::new(InProcess(maker.clone())), clock.clone());
    Rig {
        clock,
        maker,
        engine,
        dir,
    }
}

fn btc_sell() -> Route {
    Route::new("Bitcoin", "TakerSellsForeign")
}

/// Takers pay BTC, the maker pays LEZ. Reference 100 LEZ units per sat,
/// 50 bps spread: 99500 per 1000 sat, reduced to 199/2.
const BTC_SELL: &str = r#"
[[route]]
pair = "Bitcoin"
direction = "TakerSellsForeign"
minimum_foreign_units = 10000
maximum_foreign_units = 100000
offer_ttl_seconds = 600
[route.price]
reference_lez_units = 100000
reference_foreign_units = 1000
spread_bps = 50
foreign_units_per_lot = 1000
"#;

fn outcomes(rep: &TickReport) -> Vec<(String, String)> {
    rep.actions
        .iter()
        .map(|a| (a.kind.clone(), a.outcome.clone()))
        .collect()
}

fn ok(kind: &str) -> (String, String) {
    (kind.to_string(), "ok".to_string())
}

#[test]
fn keeps_one_offer_alive_through_expiry_and_takes() {
    let mut r = rig("keepalive", BTC_SELL);

    let rep = r.tick();
    assert_eq!(rep.error, None);
    assert_eq!(outcomes(&rep), vec![ok("route_save"), ok("publish")]);
    assert!(rep.routes[0].live);
    assert_eq!(rep.routes[0].price, Some([199, 2]));
    let first = r.maker.active_offers(&btc_sell());
    assert_eq!(first.len(), 1);
    assert!(first[0].offer.id.starts_with("mk-o-"));
    assert_eq!(first[0].offer.price.lez_units_per_lot, 199);

    // Nothing changed: nothing is sent.
    let before = r.maker.mutation_count();
    r.clock.advance(30);
    assert!(r.tick().actions.is_empty());
    assert_eq!(r.maker.mutation_count(), before);

    // The offer expires: a replacement is published, terms untouched.
    r.clock.advance(600);
    let rep = r.tick();
    assert_eq!(outcomes(&rep), vec![ok("publish")]);
    let second = r.maker.active_offers(&btc_sell());
    assert_eq!(second.len(), 1);
    assert_ne!(second[0].offer.id, first[0].offer.id);

    // A taker accepts it: the swap is recorded and a new offer goes out.
    let swap = r.maker.take_offer(&second[0].offer.id).unwrap();
    r.clock.advance(30);
    let rep = r.tick();
    assert_eq!(rep.open_swaps, 1);
    assert_eq!(outcomes(&rep), vec![ok("publish")]);
    assert_eq!(r.maker.active_offers(&btc_sell()).len(), 1);
    let st = r.state();
    assert_eq!(st.swaps[&swap].offer_id.as_deref(), Some(second[0].offer.id.as_str()));
    assert_eq!(st.pending, None);

    assert_eq!(r.count("route_saved"), 1);
    assert_eq!(r.count("offer_published"), 3);
    assert_eq!(r.count("swap_seen"), 1);
    // Down while the offer was expired, then live again.
    assert_eq!(r.count("route_live"), 1);
    assert_eq!(r.count("route_down"), 0);
}

#[test]
fn renews_before_expiry_when_asked() {
    let body = BTC_SELL.replace("offer_ttl_seconds = 600", "offer_ttl_seconds = 600\nrenew_before_seconds = 120");
    let mut r = rig("renew", &body);
    r.tick();
    r.clock.advance(400);
    assert!(r.tick().actions.is_empty(), "200s left is more than the 120s margin");
    r.clock.advance(100);
    assert_eq!(outcomes(&r.tick()), vec![ok("publish")]);
    assert_eq!(r.maker.active_offers(&btc_sell()).len(), 2, "old and new overlap");
    r.clock.advance(101);
    assert!(r.tick().actions.is_empty());
    assert_eq!(r.maker.active_offers(&btc_sell()).len(), 1);
    // The route never went down.
    assert_eq!(r.count("route_down"), 0);
}

fn write_reference(r: &Rig, lez: u64) {
    std::fs::write(
        r.dir.join("ref.json"),
        format!(
            r#"{{"lez_units": {lez}, "foreign_units": 1000, "observed_at_unix_seconds": {}}}"#,
            r.clock.now()
        ),
    )
    .unwrap();
}

const BTC_SELL_FILE: &str = r#"
[[route]]
pair = "Bitcoin"
direction = "TakerSellsForeign"
minimum_foreign_units = 10000
maximum_foreign_units = 100000
offer_ttl_seconds = 3600
[route.price]
reference_file = '{dir}/ref.json'
reference_max_age_seconds = 900
spread_bps = 100
foreign_units_per_lot = 1000
min_change_bps = 50
"#;

#[test]
fn follows_the_reference_price_and_refuses_a_stale_one() {
    let mut r = rig("reprice", BTC_SELL_FILE);
    write_reference(&r, 100_000);
    r.tick();
    let first = r.maker.active_offers(&btc_sell())[0].clone();
    assert_eq!((first.offer.price.lez_units_per_lot, first.offer.price.foreign_units_per_lot), (99, 1));

    // A 20 bps move is below the 50 bps threshold: leave the offer alone.
    r.clock.advance(60);
    write_reference(&r, 100_200);
    assert!(r.tick().actions.is_empty());

    // A 10% move: save new terms, withdraw the old offer, publish the new.
    r.clock.advance(60);
    write_reference(&r, 110_000);
    let rep = r.tick();
    assert_eq!(outcomes(&rep), vec![ok("route_save"), ok("withdraw"), ok("publish")]);
    let price = r.maker.price(&btc_sell()).unwrap();
    assert_eq!((price.lez_units_per_lot, price.foreign_units_per_lot), (1089, 10));
    let active = r.maker.active_offers(&btc_sell());
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].offer.price.lez_units_per_lot, 1089);
    let old = r.maker.all_offers().into_iter().find(|o| o.offer.id == first.offer.id).unwrap();
    assert_eq!(old.status, "withdrawn");

    // The reference stops updating: quoting stops rather than going stale.
    r.clock.advance(1000);
    let rep = r.tick();
    assert!(rep.routes[0].paused);
    assert_eq!(rep.routes[0].reasons, vec!["reference_stale"]);
    assert_eq!(outcomes(&rep), vec![ok("withdraw")]);
    assert!(r.maker.active_offers(&btc_sell()).is_empty());
    assert!(rep.alerts_raised.iter().any(|a| a.key == "route_paused:Bitcoin/TakerSellsForeign"));

    // It comes back: quoting resumes at the current terms.
    write_reference(&r, 110_000);
    let rep = r.tick();
    assert_eq!(outcomes(&rep), vec![ok("publish")]);
    assert!(rep.alerts_cleared.contains(&"route_paused:Bitcoin/TakerSellsForeign".to_string()));
}

#[test]
fn stops_offering_when_the_balance_cannot_back_an_offer() {
    let body = format!("{BTC_SELL}[route.inventory]\nwarn_below = 50000000\nfee_reserve = 50000\n");
    let mut r = rig("inventory", &body);
    r.tick();
    assert_eq!(r.maker.active_offers(&btc_sell()).len(), 1);

    // One offer of 100000 sat at 199/2 needs 9,950,000 LEZ units plus the reserve.
    r.maker.set_lez_balance(9_999_999);
    r.clock.advance(30);
    let rep = r.tick();
    let route = &rep.routes[0];
    assert_eq!(route.reasons, vec!["inventory_low"]);
    assert_eq!(route.inventory.required.as_deref(), Some("10000000"));
    assert_eq!(route.inventory.available.as_deref(), Some("9999999"));
    assert!(r.maker.active_offers(&btc_sell()).is_empty());
    let alert = rep.alerts_raised.iter().find(|a| a.key.starts_with("inventory_low:")).unwrap();
    assert_eq!(alert.severity, "critical");

    // Enough to offer again, but under the warning level.
    r.maker.set_lez_balance(20_000_000);
    r.clock.advance(30);
    let rep = r.tick();
    assert!(rep.routes[0].live);
    assert!(rep.alerts_cleared.iter().any(|k| k.starts_with("inventory_low:")));
    assert!(rep.alerts_raised.iter().any(|a| a.key.starts_with("inventory_warn:") && a.severity == "warning"));

    r.maker.set_lez_balance(60_000_000);
    r.clock.advance(30);
    let rep = r.tick();
    assert!(rep.alerts_active.is_empty());
}

#[test]
fn pauses_at_the_open_swap_limit_and_records_the_swap() {
    let body = format!("[limits]\nmax_open_swaps = 1\n{BTC_SELL}");
    let mut r = rig("limit", &body);
    r.tick();
    let offer = r.maker.active_offers(&btc_sell())[0].offer.id.clone();
    let swap = r.maker.take_offer(&offer).unwrap();

    r.clock.advance(30);
    let rep = r.tick();
    assert_eq!(rep.routes[0].reasons, vec!["open_swap_limit"]);
    assert!(rep.actions.is_empty(), "the taken offer is gone; nothing to withdraw");
    assert!(r.maker.active_offers(&btc_sell()).is_empty());

    r.maker.set_swap_phase(&swap, "BothLegsLocked");
    r.clock.advance(600);
    assert!(r.tick().routes[0].paused);

    r.maker.set_swap_phase(&swap, "Completed");
    r.clock.advance(600);
    let rep = r.tick();
    assert_eq!(rep.open_swaps, 0);
    assert_eq!(outcomes(&rep), vec![ok("publish")]);

    assert_eq!(r.count("swap_phase"), 2);
    assert_eq!(r.count("swap_finished"), 1);
    // Ticking again must not record the finished swap a second time.
    r.clock.advance(30);
    r.tick();
    assert_eq!(r.count("swap_finished"), 1);
    assert_eq!(r.count("swap_seen"), 1);

    let report = maker_keeper_core::report(&r.engine.cfg, T0, r.clock.now()).unwrap();
    assert!(report.contains(&format!("| `{swap}` | `{offer}` | Bitcoin | TakerSellsForeign | Completed |")));
    assert!(report.contains("Lez revealing_claim: `lez-claim`"));
    assert!(report.contains("| Bitcoin | Completed | 1 |"));
    assert!(report.contains("open_swap_limit"));
    // Offering for the first 30s, then held by the limit until the swap completed.
    assert!(report.contains("| Bitcoin/TakerSellsForeign | 30s | 20m 0s |"), "{report}");
}

#[test]
fn a_swap_that_needs_the_operator_stops_new_offers() {
    let mut r = rig("attention", BTC_SELL);
    r.tick();
    let offer = r.maker.active_offers(&btc_sell())[0].offer.id.clone();
    let swap = r.maker.take_offer(&offer).unwrap();
    r.clock.advance(30);
    assert_eq!(outcomes(&r.tick()), vec![ok("publish")], "no limit set: keep offering");

    r.maker.set_swap_attention(&swap, true);
    r.clock.advance(30);
    let rep = r.tick();
    assert_eq!(rep.routes[0].reasons, vec!["swap_needs_attention"]);
    assert_eq!(outcomes(&rep), vec![ok("withdraw")]);
    assert!(rep.alerts_raised.iter().any(|a| a.key == format!("swap_attention:{swap}") && a.severity == "critical"));

    r.maker.set_swap_attention(&swap, false);
    r.clock.advance(30);
    assert_eq!(outcomes(&r.tick()), vec![ok("publish")]);
}

#[test]
fn records_an_outage_once_and_its_end() {
    let mut r = rig("outage", BTC_SELL);
    r.tick();

    r.maker.set_unreachable(true);
    r.clock.advance(60);
    let rep = r.tick();
    assert!(!rep.reachable);
    assert!(rep.error.unwrap().contains("maker unreachable"));
    assert_eq!(rep.routes[0].reasons, vec!["maker_unreachable"]);
    r.clock.advance(60);
    r.tick();
    assert_eq!(r.count("outage_start"), 1, "one outage, however many ticks it lasts");
    assert_eq!(r.count("route_down"), 1);

    r.maker.set_unreachable(false);
    r.clock.advance(60);
    let rep = r.tick();
    assert!(rep.reachable);
    assert!(rep.routes[0].live, "the offer outlived the outage");
    assert!(rep.alerts_cleared.contains(&"maker_unreachable".to_string()));
    assert_eq!(r.count("outage_end"), 1);

    let report = maker_keeper_core::report(&r.engine.cfg, T0, r.clock.now()).unwrap();
    assert!(report.contains("| 2m 0s | maker_unreachable |"), "{report}");
    assert!(report.contains("| Bitcoin/TakerSellsForeign | 1m 0s | 2m 0s |"), "{report}");
}

#[test]
fn a_lost_reply_never_duplicates_a_mutation() {
    let mut r = rig("lost", BTC_SELL);

    // The very first mutation is applied by the maker but its reply is lost.
    r.maker.set_fault(Some(Fault::LoseReplyAfterApplying));
    let rep = r.tick();
    assert!(rep.error.unwrap().contains("outcome unclear"));
    let pending = r.state().pending.expect("kept until the maker gives a definite answer");
    assert_eq!(pending.kind, "route_save");

    // Next tick replays the same id and body, then carries on.
    r.clock.advance(30);
    let rep = r.tick();
    assert_eq!(rep.error, None);
    assert_eq!(rep.actions[0].outcome, "reconciled");
    assert_eq!(outcomes(&rep)[1..], [ok("publish")]);
    assert_eq!(r.state().pending, None);
    assert_eq!(r.maker.active_offers(&btc_sell()).len(), 1);

    // The same on a publish: applied, reply lost.
    r.clock.advance(600);
    r.maker.set_fault(Some(Fault::LoseReplyAfterApplying));
    assert!(r.tick().error.is_some());
    assert_eq!(r.state().pending.unwrap().kind, "publish");
    r.clock.advance(30);
    let rep = r.tick();
    assert_eq!(outcomes(&rep), vec![("publish".to_string(), "reconciled".to_string())]);
    assert_eq!(r.maker.active_offers(&btc_sell()).len(), 1, "one offer, not two");
    assert_eq!(r.maker.all_offers().len(), 2);

    // And when the request never arrived: the replay is what applies it.
    r.clock.advance(600);
    r.maker.set_fault(Some(Fault::DropBeforeApplying));
    assert!(r.tick().error.is_some());
    assert!(r.maker.active_offers(&btc_sell()).is_empty());
    r.clock.advance(30);
    r.tick();
    assert_eq!(r.maker.active_offers(&btc_sell()).len(), 1);
    assert_eq!(r.maker.all_offers().len(), 3);
    assert_eq!(r.count("reconciled"), 3);
}

#[test]
fn manual_pause_and_resume() {
    let mut r = rig("manual", BTC_SELL);
    r.tick();
    engine::pause(&r.engine.cfg, &btc_sell(), "maintenance", r.clock.now()).unwrap();
    assert!(engine::pause(&r.engine.cfg, &Route::new("Zcash", "TakerSellsLez"), "", 0).is_err());

    r.clock.advance(30);
    let rep = r.tick();
    assert_eq!(rep.routes[0].reasons, vec!["manual: maintenance"]);
    assert_eq!(outcomes(&rep), vec![ok("withdraw")]);
    assert_eq!(rep.alerts_raised[0].severity, "info");

    assert!(engine::resume(&r.engine.cfg, &btc_sell()).unwrap());
    assert!(!engine::resume(&r.engine.cfg, &btc_sell()).unwrap());
    r.clock.advance(30);
    assert_eq!(outcomes(&r.tick()), vec![ok("publish")]);
}

#[test]
fn a_dry_run_changes_nothing_anywhere() {
    let mut r = rig("dry", BTC_SELL);
    let rep = r.engine.tick(true);
    assert!(rep.dry_run);
    assert_eq!(
        outcomes(&rep),
        vec![
            ("route_save".to_string(), "planned".to_string()),
            ("publish".to_string(), "planned".to_string())
        ]
    );
    assert_eq!(r.maker.mutation_count(), 0);
    assert!(!r.engine.cfg.state_path().exists());
    assert!(!r.engine.cfg.journal_path().exists());

    // Against a live route a dry run reports the standing state.
    r.tick();
    let rep = r.engine.tick(true);
    assert!(rep.actions.is_empty());
    assert!(rep.routes[0].live);
}

const BTC_SELL_UNMANAGED: &str = r#"
[[route]]
pair = "Bitcoin"
direction = "TakerSellsForeign"
"#;

fn seed_route(maker: &MockMaker, enabled: bool) {
    let body = format!(
        r#"{{"request_id":"operator-save-1","expected_pair_revision":null,"expected_price_revision":null,
        "configuration":{{"route":{{"pair":"Bitcoin","direction":"TakerSellsForeign"}},"enabled":{enabled},
          "price_source":"local","minimum_foreign_units":1000,"maximum_foreign_units":50000,"offer_ttl_seconds":300}},
        "price":{{"route":{{"pair":"Bitcoin","direction":"TakerSellsForeign"}},"lez_units_per_lot":7,"foreign_units_per_lot":3}}}}"#
    );
    maker.handle("maker_local_route_save_v1", &body).unwrap();
}

#[test]
fn uses_the_operators_own_terms_and_respects_their_offers() {
    let mut r = rig("unmanaged", BTC_SELL_UNMANAGED);
    let rep = r.tick();
    assert_eq!(rep.routes[0].reasons, vec!["route_not_configured", "price_not_configured"]);
    assert_eq!(r.maker.mutation_count(), 0);

    seed_route(&r.maker, true);
    r.clock.advance(30);
    assert_eq!(outcomes(&r.tick()), vec![ok("publish")]);
    let offer = r.maker.active_offers(&btc_sell())[0].clone();
    assert_eq!(offer.offer.price.lez_units_per_lot, 7);
    assert_eq!(
        r.maker.calls().iter().filter(|c| *c == "maker_local_route_save_v1").count(),
        1,
        "only the operator's own save: the keeper never rewrites terms it was not asked to manage"
    );

    // The operator publishes by hand: it counts, and the keeper adds nothing.
    r.clock.advance(300);
    r.maker
        .handle(
            "maker_offer_publish_v1",
            r#"{"schema_version":1,"request_id":"operator-pub-1","offer_id":"manual-offer-1",
                "route":{"pair":"Bitcoin","direction":"TakerSellsForeign"},
                "expected_pair_revision":1,"expected_price_revision":1}"#,
        )
        .unwrap();
    assert!(r.tick().actions.is_empty());

    // On a pause the keeper withdraws only offers that carry its own prefix.
    engine::pause(&r.engine.cfg, &btc_sell(), "", r.clock.now()).unwrap();
    r.clock.advance(30);
    let rep = r.tick();
    assert!(rep.actions.is_empty());
    assert!(rep.routes[0].live, "the operator's offer is still out");
    assert_eq!(r.maker.active_offers(&btc_sell())[0].offer.id, "manual-offer-1");
}

#[test]
fn a_route_disabled_on_the_maker_stays_off() {
    let mut r = rig("disabled", BTC_SELL_UNMANAGED);
    seed_route(&r.maker, false);
    let rep = r.tick();
    assert_eq!(rep.routes[0].reasons, vec!["route_disabled"]);
    assert_eq!(r.maker.mutation_count(), 1, "only the operator's own save");
}

const TWO_ROUTES: &str = r#"
[[route]]
pair = "Bitcoin"
direction = "TakerSellsForeign"
minimum_foreign_units = 10000
maximum_foreign_units = 100000
offer_ttl_seconds = 600
[route.price]
reference_lez_units = 100
reference_foreign_units = 1
spread_bps = 0
foreign_units_per_lot = 1000

[[route]]
pair = "Zcash"
direction = "TakerSellsLez"
minimum_foreign_units = 10000
maximum_foreign_units = 50000
offer_ttl_seconds = 600
[route.price]
reference_lez_units = 5
reference_foreign_units = 1
spread_bps = 0
foreign_units_per_lot = 1000
[route.inventory]
fee_reserve = 1000

[[route]]
pair = "Monero"
direction = "TakerSellsLez"
minimum_foreign_units = 1000000000000
maximum_foreign_units = 1000000000000
offer_ttl_seconds = 600
[route.price]
reference_lez_units = 1
reference_foreign_units = 20000000
spread_bps = 0
foreign_units_per_lot = 20000000
"#;

#[test]
fn per_route_health_and_per_asset_inventory() {
    let mut r = rig("routes", TWO_ROUTES);
    let zec = Route::new("Zcash", "TakerSellsLez");
    let xmr = Route::new("Monero", "TakerSellsLez");
    r.maker.set_zcash_outputs(vec![
        ZcashOutput { value_zatoshis: 40_000, confirmations: 20, mature: true, committed: false },
        ZcashOutput { value_zatoshis: 90_000, confirmations: 20, mature: true, committed: true },
        ZcashOutput { value_zatoshis: 80_000, confirmations: 1, mature: false, committed: false },
    ]);

    let rep = r.tick();
    let by = |key: &str| rep.routes.iter().find(|x| x.route == key).unwrap().clone();
    assert!(by("Bitcoin/TakerSellsForeign").live);
    // One output funds one swap: 40000 free is short of 50000 + 1000.
    let z = by("Zcash/TakerSellsLez");
    assert_eq!(z.reasons, vec!["inventory_low"]);
    assert_eq!(z.inventory.asset, "Zcash");
    assert_eq!(z.inventory.available.as_deref(), Some("40000"));
    assert_eq!(z.inventory.required.as_deref(), Some("51000"));
    // Monero cannot be checked through the maker API: it runs, and says so.
    let m = by("Monero/TakerSellsLez");
    assert!(m.live);
    assert!(m.inventory.note.unwrap().contains("no Monero balance"));
    assert_eq!(r.maker.active_offers(&xmr).len(), 1);

    // A usable output arrives.
    r.maker.set_zcash_outputs(vec![ZcashOutput { value_zatoshis: 60_000, confirmations: 20, mature: true, committed: false }]);
    r.clock.advance(30);
    r.tick();
    assert_eq!(r.maker.active_offers(&zec).len(), 1);

    // Zebra goes away: only the Zcash route stops.
    r.maker.set_route_health(&zec, "unavailable");
    r.clock.advance(30);
    let rep = r.tick();
    let z = rep.routes.iter().find(|x| x.route == "Zcash/TakerSellsLez").unwrap();
    assert_eq!(z.reasons, vec!["route_chain_unavailable"]);
    assert!(r.maker.active_offers(&zec).is_empty());
    assert_eq!(r.maker.active_offers(&btc_sell()).len(), 1);

    // LEZ finality stalls: every route stops, and says why.
    r.maker.set_route_health(&zec, "available");
    r.maker.set_lez_stall(Some("lez_finality_stalled"));
    r.clock.advance(30);
    let rep = r.tick();
    assert!(rep.routes.iter().all(|x| x.paused && x.reasons.contains(&"lez_finality_stalled".to_string())));
    assert!(r.maker.all_offers().iter().all(|o| o.status != "active"));
    assert!(rep.alerts_active.iter().any(|a| a.key == "maker_degraded"));
}

#[test]
fn heartbeats_are_written_on_schedule_and_the_journal_verifies() {
    let mut r = rig("heartbeat", BTC_SELL);
    r.engine.note("keeper_start", serde_json::json!({"version": "test"})).unwrap();
    for _ in 0..21 {
        r.tick();
        r.clock.advance(30);
    }
    // 600s of ticks at a 300s heartbeat: t=0, 300, 600.
    assert_eq!(r.count("heartbeat"), 3);
    let v = journal::verify(&r.engine.cfg.journal_path()).unwrap();
    assert_eq!(v.first_at, Some(T0));

    // Tampering with the record is caught, and the report refuses to build on it.
    let path = r.engine.cfg.journal_path();
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text.replacen("\"open_swaps\":0", "\"open_swaps\":5", 1)).unwrap();
    assert!(journal::verify(&path).is_err());
    assert!(maker_keeper_core::report(&r.engine.cfg, T0, r.clock.now()).is_err());
}

#[test]
fn the_report_lists_time_the_keeper_was_not_running() {
    let mut r = rig("gap", BTC_SELL);
    r.tick();
    r.clock.advance(30);
    r.tick();
    // The keeper is down for two hours. Offers expired meanwhile.
    r.clock.advance(7200);
    r.tick();
    let report = maker_keeper_core::report(&r.engine.cfg, T0, r.clock.now()).unwrap();
    assert!(report.contains("Unobserved periods"), "{report}");
    assert!(report.contains("(2h 0m)"), "{report}");
}

#[test]
fn the_service_runs_in_the_background_and_queues_events() {
    use maker_keeper_core::service::Service;
    use serde_json::Value;

    let r = rig("service", BTC_SELL);
    let cfg = r.engine.cfg.clone();
    let engine = Engine::new(cfg, Box::new(InProcess(r.maker.clone())), r.clock.clone());
    let mut s = Service::with_engine(engine);

    let v: Value = serde_json::from_str(&s.status()).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["running"], false);
    assert_eq!(v["report"]["actions"][0]["outcome"], "planned");
    assert!(s.take_events().is_empty(), "a status call produces no events");

    assert!(s.start(1));
    assert!(!s.start(1), "already running");
    assert!(s.is_running());
    for _ in 0..100 {
        if !r.maker.active_offers(&btc_sell()).is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(r.maker.active_offers(&btc_sell()).len(), 1);

    let v: Value = serde_json::from_str(&s.pause("bitcoin", "taker-sells-foreign", "test")).unwrap();
    assert_eq!(v["route"], "Bitcoin/TakerSellsForeign");
    assert!(s.stop());
    assert!(!s.stop());
    assert!(!s.is_running());

    let events = s.take_events();
    assert!(events.iter().any(|(kind, body)| kind == "action" && body.contains("\"publish\"")), "{events:?}");
    assert!(s.take_events().is_empty());

    // The pause applies at the next tick, here a manual one.
    let v: Value = serde_json::from_str(&s.tick()).unwrap();
    assert_eq!(v["report"]["routes"][0]["reasons"][0], "manual: test");
    let events = s.take_events();
    assert!(events.iter().any(|(kind, body)| kind == "alert" && body.contains("\"raised\"")), "{events:?}");

    let v: Value = serde_json::from_str(&s.verify_journal()).unwrap();
    assert_eq!(v["ok"], true);
    let v: Value = serde_json::from_str(&s.report(0)).unwrap();
    assert!(v["markdown"].as_str().unwrap().contains("## Swap attempts"));
    assert!(r.kinds().contains(&"keeper_start".to_string()));
    assert!(r.kinds().contains(&"keeper_stop".to_string()));
}

#[test]
fn a_request_the_keeper_never_makes_is_not_sent_from_the_state_file() {
    let mut r = rig("foreign-pending", BTC_SELL);
    r.tick();
    let mut st = r.state();
    st.pending = Some(maker_keeper_core::state::PendingMutation {
        kind: "publish".into(),
        method: "maker_actor_refund_v1".into(),
        body: r#"{"request_id":"planted-0001","id":"swap-0001","expected_generation":1}"#.into(),
        request_id: "planted-0001".into(),
        route: "Bitcoin/TakerSellsForeign".into(),
        offer_id: None,
        created_at: T0,
    });
    st.save(&r.engine.cfg.state_path()).unwrap();

    r.clock.advance(30);
    let rep = r.tick();
    assert!(!r.maker.calls().contains(&"maker_actor_refund_v1".to_string()));
    assert_eq!(r.state().pending, None);
    assert!(rep.alerts_raised.iter().any(|a| a.key == "pending_refused" && a.severity == "critical"));
    assert!(rep.routes[0].live, "the keeper carries on");
}

#[test]
fn a_reference_dated_in_the_future_is_refused() {
    let mut r = rig("future", BTC_SELL_FILE);
    write_reference(&r, 100_000);
    r.tick();
    assert_eq!(r.maker.active_offers(&btc_sell()).len(), 1);

    // Milliseconds where seconds belong.
    std::fs::write(
        r.dir.join("ref.json"),
        format!(
            r#"{{"lez_units": 100000, "foreign_units": 1000, "observed_at_unix_seconds": {}}}"#,
            r.clock.now() * 1000
        ),
    )
    .unwrap();
    r.clock.advance(30);
    let rep = r.tick();
    assert_eq!(rep.routes[0].reasons, vec!["reference_in_future"]);
    assert!(r.maker.active_offers(&btc_sell()).is_empty());

    // A clock a few seconds apart is fine.
    write_reference(&r, 100_000);
    let now = r.clock.now();
    r.clock.set(now - 20);
    assert!(r.tick().routes[0].live);
}

#[test]
fn a_price_jump_pauses_instead_of_being_quoted() {
    for (name, wrong) in [("jump-up", 1_000_000), ("jump-down", 10_000)] {
        let mut r = rig(name, BTC_SELL_FILE);
        write_reference(&r, 100_000);
        r.tick();

        r.clock.advance(30);
        write_reference(&r, wrong);
        let rep = r.tick();
        assert_eq!(rep.routes[0].reasons, vec!["price_jump"]);
        assert_eq!(outcomes(&rep), vec![ok("withdraw")]);
        assert_eq!(r.maker.price(&btc_sell()).unwrap().lez_units_per_lot, 99, "the maker keeps the old price");

        // The source recovers: offering resumes by itself.
        r.clock.advance(30);
        write_reference(&r, 101_000);
        assert!(r.tick().routes[0].live);
    }

    // The operator can lift the limit.
    let mut r = rig("jump-off", &format!("{BTC_SELL_FILE}max_change_bps = 0\n"));
    write_reference(&r, 100_000);
    r.tick();
    r.clock.advance(30);
    write_reference(&r, 1_000_000);
    assert!(r.tick().routes[0].live);
    assert_eq!(r.maker.price(&btc_sell()).unwrap().lez_units_per_lot, 990);
}

#[test]
fn offers_come_down_when_the_guards_stay_unreadable() {
    for read in ["swap_history", "maker_local_price_list", "maker_pair_list"] {
        let mut r = rig(&format!("blind-{read}"), BTC_SELL);
        r.tick();
        r.maker.set_broken_read(Some(read));
        for _ in 0..2 {
            r.clock.advance(30);
            let rep = r.tick();
            assert!(rep.error.is_some());
            assert!(rep.actions.is_empty(), "a short hiccup changes nothing");
        }
        r.clock.advance(30);
        let rep = r.tick();
        assert_eq!(outcomes(&rep), vec![ok("withdraw")], "{read}");
        assert!(r.maker.active_offers(&btc_sell()).is_empty());
        assert!(rep.alerts_raised.iter().any(|a| a.key == "maker_unreadable" && a.severity == "critical"));
        assert_eq!(r.count("route_down"), 1);

        r.maker.set_broken_read(None);
        r.clock.advance(30);
        let rep = r.tick();
        assert_eq!(outcomes(&rep), vec![ok("publish")]);
        assert!(rep.alerts_cleared.contains(&"maker_unreadable".to_string()));
        assert_eq!(r.state().blind_ticks, 0);
    }
}

#[test]
fn a_damaged_pause_file_does_not_leave_offers_out() {
    let mut r = rig("bad-pauses", BTC_SELL);
    r.tick();
    std::fs::write(r.engine.cfg.pauses_path(), "{ not json").unwrap();
    for _ in 0..3 {
        r.clock.advance(30);
        r.tick();
    }
    assert!(r.maker.active_offers(&btc_sell()).is_empty());
}

#[test]
fn an_unknown_balance_pauses_unless_the_operator_allows_it() {
    let mut r = rig("unknown-balance", BTC_SELL);
    r.tick();
    r.maker.set_lez_balance_state("unavailable");
    r.clock.advance(30);
    let rep = r.tick();
    assert_eq!(rep.routes[0].reasons, vec!["balance_unknown"]);
    assert_eq!(outcomes(&rep), vec![ok("withdraw")]);

    let mut r = rig("unknown-allowed", &format!("{BTC_SELL}[route.inventory]\nallow_unknown_balance = true\n"));
    r.maker.set_lez_balance_state("unavailable");
    assert!(r.tick().routes[0].live);
}

#[test]
fn an_offer_can_be_withdrawn_when_nothing_can_be_written() {
    let mut r = rig("full-disk", BTC_SELL);
    r.tick();
    engine::pause(&r.engine.cfg, &btc_sell(), "", r.clock.now()).unwrap();
    // The state file is written through `state.tmp`: a directory there makes
    // every save fail, as a full disk would.
    std::fs::create_dir(r.dir.join("state.tmp")).unwrap();
    r.clock.advance(30);
    let rep = r.tick();
    assert!(rep.error.is_some(), "the problem is still reported");
    assert!(r.maker.active_offers(&btc_sell()).is_empty());

    // Publishing still needs the record on disk first.
    engine::resume(&r.engine.cfg, &btc_sell()).unwrap();
    r.clock.advance(30);
    r.tick();
    assert!(r.maker.active_offers(&btc_sell()).is_empty());
}

#[test]
fn the_service_sticks_to_one_configuration_file() {
    use maker_keeper_core::service::Service;

    let r = rig("one-config", BTC_SELL);
    let write = |name: &str, text: String| {
        let p = r.dir.join(name);
        std::fs::write(&p, text).unwrap();
        p.display().to_string()
    };
    let good = format!("[maker]\ntcp = \"127.0.0.1:1\"\n[keeper]\nstate_dir = '{}'\n", r.dir.display());
    let (mine, other) = (write("mine.toml", good.clone()), write("other.toml", good));
    let accepted = |answer: String| answer.contains("\"ok\":true");

    // The first file loaded is the only one from then on; it can be reloaded.
    let mut s = Service::only(None);
    assert!(accepted(s.configure(&mine)));
    assert!(!accepted(s.configure(&other)));
    assert!(accepted(s.configure(&mine)));

    // Named by the operator: nobody else gets to be first.
    let mut s = Service::only(Some(mine.clone().into()));
    assert!(!accepted(s.configure(&other)));
    assert!(accepted(s.configure(&mine)));

    // A file that is not a configuration is refused without quoting it.
    let private = write("private.txt", "first line\nvery private text\n".into());
    let answer = Service::only(None).configure(&private);
    assert!(!accepted(answer.clone()));
    assert!(answer.contains("line 1"), "{answer}");
    assert!(!answer.contains("first line") && !answer.contains("private text"), "{answer}");
}
