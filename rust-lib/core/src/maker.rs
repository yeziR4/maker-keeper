//! Typed calls onto the maker's owner API. Reads decode into `types`;
//! mutations are built as JSON text first, so the exact body can be stored
//! durably before it is sent and replayed unchanged afterwards.

use crate::rpc::{CallError, Transport};
use crate::types::*;
use serde::de::DeserializeOwned;
use serde_json::json;

fn read<T: DeserializeOwned>(
    t: &dyn Transport,
    method: &str,
    param: &str,
) -> Result<T, CallError> {
    let raw = t.call(method, param)?;
    serde_json::from_str(&raw)
        .map_err(|e| CallError::Protocol(format!("{method}: unexpected result shape: {e}")))
}

pub fn health(t: &dyn Transport) -> Result<Health, CallError> {
    read(t, "maker_health", "{}")
}

pub fn balances(t: &dyn Transport, zcash: bool) -> Result<Balances, CallError> {
    read(
        t,
        "maker_wallet_balances_v1",
        if zcash { r#"{"zcash":true}"# } else { "{}" },
    )
}

pub fn pairs(t: &dyn Transport) -> Result<Vec<Versioned<PairConfiguration>>, CallError> {
    read(t, "maker_pair_list", "{}")
}

pub fn prices(t: &dyn Transport) -> Result<Vec<Versioned<LocalPrice>>, CallError> {
    read(t, "maker_local_price_list", "{}")
}

pub fn offers(t: &dyn Transport, states: &[&str]) -> Result<Vec<OfferRecord>, CallError> {
    let param = if states.is_empty() {
        "{}".to_string()
    } else {
        json!({ "states": states }).to_string()
    };
    read(t, "maker_offer_list", &param)
}

pub fn swaps(t: &dyn Transport) -> Result<Vec<SwapSummary>, CallError> {
    read(t, "swap_history", "{}")
}

pub fn monitor(t: &dyn Transport, swap_id: &str) -> Result<ActorMonitor, CallError> {
    read(t, "maker_actor_monitor_v1", &json!({ "id": swap_id }).to_string())
}

pub const ROUTE_SAVE: &str = "maker_local_route_save_v1";
pub const OFFER_PUBLISH: &str = "maker_offer_publish_v1";
pub const OFFER_WITHDRAW: &str = "maker_offer_withdraw";

/// Every method the keeper may send that changes the maker. The owner socket
/// accepts far more than these, so nothing read back from disk is sent unless
/// its method is on this list.
pub const MUTATIONS: [&str; 3] = [ROUTE_SAVE, OFFER_PUBLISH, OFFER_WITHDRAW];

/// Body of `maker_local_route_save_v1`. A `None` revision means "insert only".
pub fn route_save_body(
    request_id: &str,
    expected_pair_revision: Option<u64>,
    expected_price_revision: Option<u64>,
    configuration: &PairConfiguration,
    price: &LocalPrice,
) -> String {
    json!({
        "request_id": request_id,
        "expected_pair_revision": expected_pair_revision,
        "expected_price_revision": expected_price_revision,
        "configuration": configuration,
        "price": price,
    })
    .to_string()
}

/// Body of the guarded `maker_offer_publish_v1`: publishes exactly these
/// revisions or conflicts, never newer terms.
pub fn publish_body(
    request_id: &str,
    offer_id: &str,
    route: &Route,
    pair_revision: u64,
    price_revision: u64,
) -> String {
    json!({
        "schema_version": 1,
        "request_id": request_id,
        "offer_id": offer_id,
        "route": route,
        "expected_pair_revision": pair_revision,
        "expected_price_revision": price_revision,
    })
    .to_string()
}

pub fn withdraw_body(request_id: &str, offer_id: &str, expected_revision: u64) -> String {
    json!({
        "request_id": request_id,
        "offer_id": offer_id,
        "expected_revision": expected_revision,
    })
    .to_string()
}

/// The identifier grammar the maker accepts for request and offer ids:
/// 8 to 64 characters of letters, digits, `.`, `_` and `-`.
pub fn valid_id(id: &str) -> bool {
    (8..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_body_matches_the_documented_shape() {
        let body = publish_body(
            "example-publish-001",
            "example-offer-001",
            &Route::new("Bitcoin", "TakerSellsForeign"),
            1,
            1,
        );
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["schema_version"], 1);
        assert_eq!(v["route"]["pair"], "Bitcoin");
        assert_eq!(v["expected_price_revision"], 1);
        assert_eq!(v.as_object().unwrap().len(), 6);
    }

    #[test]
    fn insert_only_revisions_are_null() {
        let r = Route::new("Bitcoin", "TakerSellsForeign");
        let cfg = PairConfiguration {
            route: r.clone(),
            enabled: true,
            price_source: "local".into(),
            minimum_foreign_units: 1000,
            maximum_foreign_units: 1_000_000,
            offer_ttl_seconds: 300,
        };
        let price = LocalPrice {
            route: r,
            lez_units_per_lot: 1,
            foreign_units_per_lot: 1000,
        };
        let v: serde_json::Value =
            serde_json::from_str(&route_save_body("example-route-001", None, None, &cfg, &price))
                .unwrap();
        assert!(v["expected_pair_revision"].is_null());
        assert_eq!(v["configuration"]["offer_ttl_seconds"], 300);
        assert_eq!(v["price"]["foreign_units_per_lot"], 1000);
    }

    #[test]
    fn id_grammar() {
        assert!(valid_id("mk-o-6950a3f1-1a"));
        assert!(!valid_id("short"));
        assert!(!valid_id("has space in it"));
        assert!(!valid_id(&"x".repeat(65)));
    }
}
