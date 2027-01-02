//! The operator's configuration file (TOML). Unknown keys are refused so a
//! typo cannot silently disable a guard.

use crate::types::{Route, PAIRS, TAKER_SELLS_FOREIGN, TAKER_SELLS_LEZ};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub maker: MakerCfg,
    #[serde(default)]
    pub keeper: KeeperCfg,
    #[serde(default)]
    pub limits: LimitsCfg,
    #[serde(default, rename = "route")]
    pub routes: Vec<RouteCfg>,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct MakerCfg {
    /// The maker's owner socket, e.g. `/run/lez/maker/node.sock`.
    #[serde(default)]
    pub socket: Option<PathBuf>,
    /// `host:port`. Tests and the bundled mock only.
    #[serde(default)]
    pub tcp: Option<String>,
    #[serde(default = "d_timeout")]
    pub timeout_seconds: u64,
    #[serde(default = "d_max_response")]
    pub max_response_bytes: usize,
    /// Shown in reports. The keeper never needs the key itself.
    #[serde(default)]
    pub public_key: Option<String>,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct KeeperCfg {
    #[serde(default = "d_state_dir")]
    pub state_dir: PathBuf,
    #[serde(default = "d_tick")]
    pub tick_seconds: u64,
    /// How often a full snapshot is written to the journal even when nothing
    /// changed. This is the proof the keeper was running.
    #[serde(default = "d_heartbeat")]
    pub heartbeat_seconds: u64,
    /// Prefix of every request and offer id the keeper creates. The keeper
    /// only ever withdraws offers that carry it.
    #[serde(default = "d_prefix")]
    pub id_prefix: String,
    /// Optional extra file that receives one JSON line per alert change.
    #[serde(default)]
    pub alerts_file: Option<PathBuf>,
    /// Swap phases that mean a swap is finished.
    #[serde(default = "d_terminal")]
    pub terminal_phases: Vec<String>,
}

impl Default for KeeperCfg {
    fn default() -> Self {
        Self {
            state_dir: d_state_dir(),
            tick_seconds: d_tick(),
            heartbeat_seconds: d_heartbeat(),
            id_prefix: d_prefix(),
            alerts_file: None,
            terminal_phases: d_terminal(),
        }
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct LimitsCfg {
    /// Stop offering while this many swaps are open. 0 means no limit.
    #[serde(default)]
    pub max_open_swaps: u32,
    /// Stop offering while any open swap needs the operator.
    #[serde(default = "d_true")]
    pub pause_on_attention: bool,
    /// Stop offering while Delivery, Chat or LEZ finality is down.
    #[serde(default = "d_true")]
    pub pause_when_degraded: bool,
}

impl Default for LimitsCfg {
    fn default() -> Self {
        Self {
            max_open_swaps: 0,
            pause_on_attention: true,
            pause_when_degraded: true,
        }
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct RouteCfg {
    pub pair: String,
    pub direction: String,
    /// How many live offers to keep on this route.
    #[serde(default = "d_one")]
    pub target_offers: u32,
    /// Publish the replacement this long before an offer expires. 0 waits for
    /// expiry, which leaves a gap of up to one tick.
    #[serde(default)]
    pub renew_before_seconds: u64,
    #[serde(default = "d_true")]
    pub withdraw_on_pause: bool,
    /// Withdraw the keeper's own offers that carry outdated terms.
    #[serde(default = "d_true")]
    pub replace_stale_offers: bool,
    /// Set all three to have the keeper own the route's configuration on the
    /// maker. Leave all three out to use whatever is saved there.
    #[serde(default)]
    pub minimum_foreign_units: Option<u64>,
    #[serde(default)]
    pub maximum_foreign_units: Option<u64>,
    #[serde(default)]
    pub offer_ttl_seconds: Option<u64>,
    #[serde(default)]
    pub price: Option<PriceRule>,
    #[serde(default)]
    pub inventory: Option<InventoryCfg>,
}

impl RouteCfg {
    pub fn route(&self) -> Route {
        Route::new(&self.pair, &self.direction)
    }
    pub fn manages_configuration(&self) -> bool {
        self.minimum_foreign_units.is_some()
    }
}

/// "Follow this reference price with this spread."
#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct PriceRule {
    /// A JSON file the operator's own price source keeps up to date:
    /// `{"lez_units": 100000, "foreign_units": 1000, "observed_at_unix_seconds": 1798293785}`.
    #[serde(default)]
    pub reference_file: Option<PathBuf>,
    /// Or a fixed reference: this many LEZ units...
    #[serde(default)]
    pub reference_lez_units: Option<u64>,
    /// ...are worth this many foreign units.
    #[serde(default)]
    pub reference_foreign_units: Option<u64>,
    /// A file reference older than this pauses the route instead of quoting a
    /// stale price.
    #[serde(default = "d_ref_age")]
    pub reference_max_age_seconds: u64,
    pub spread_bps: u32,
    /// Lot size in foreign units. Takers trade in multiples of the reduced lot.
    pub foreign_units_per_lot: u64,
    /// Ignore reference moves smaller than this.
    #[serde(default)]
    pub min_change_bps: u32,
    /// Pause instead of following `reference_file` when it is further than this
    /// from the price on the maker. 0 means no limit.
    #[serde(default = "d_max_change")]
    pub max_change_bps: u32,
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct InventoryCfg {
    /// Alert below this balance of the asset the maker funds on this route.
    #[serde(default)]
    pub warn_below: Option<u64>,
    /// Pause below this balance. The keeper always pauses when the balance
    /// cannot back the configured offers; this raises that floor.
    #[serde(default)]
    pub pause_below: Option<u64>,
    /// Kept aside for fees on top of what the offers need.
    #[serde(default)]
    pub fee_reserve: u64,
    /// Keep offering while the maker does not report this balance. Off by
    /// default: a balance that cannot be read cannot back an offer.
    #[serde(default)]
    pub allow_unknown_balance: bool,
}

fn d_timeout() -> u64 {
    120
}
fn d_max_response() -> usize {
    4 * 1024 * 1024
}
fn d_state_dir() -> PathBuf {
    PathBuf::from("maker-keeper-state")
}
fn d_tick() -> u64 {
    30
}
fn d_heartbeat() -> u64 {
    300
}
fn d_prefix() -> String {
    "mk".into()
}
fn d_terminal() -> Vec<String> {
    ["Completed", "Refunded", "Expired", "Punished"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}
fn d_true() -> bool {
    true
}
fn d_one() -> u32 {
    1
}
fn d_ref_age() -> u64 {
    900
}
fn d_max_change() -> u32 {
    2_000
}

impl Config {
    pub fn load(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        Config::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Config, String> {
        let cfg: Config = toml::from_str(text).map_err(|e| {
            // Not toml's own display: it quotes the offending line, and the
            // module returns this message to whoever named the file.
            let line = e
                .span()
                .and_then(|s| text.get(..s.start))
                .map(|before| format!("line {}: ", before.matches('\n').count() + 1))
                .unwrap_or_default();
            format!("config: {line}{}", e.message())
        })?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        match (&self.maker.socket, &self.maker.tcp) {
            (Some(_), None) | (None, Some(_)) => {}
            _ => return Err("maker: set exactly one of `socket` and `tcp`".into()),
        }
        if self.maker.timeout_seconds == 0 || self.maker.timeout_seconds > 3600 {
            return Err("maker.timeout_seconds must be 1..3600".into());
        }
        if self.keeper.tick_seconds == 0 {
            return Err("keeper.tick_seconds must be at least 1".into());
        }
        if self.keeper.heartbeat_seconds == 0 {
            return Err("keeper.heartbeat_seconds must be at least 1".into());
        }
        let p = &self.keeper.id_prefix;
        if p.is_empty() || p.len() > 12 || !p.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err("keeper.id_prefix must be 1..12 letters or digits".into());
        }
        let mut seen = BTreeSet::new();
        for r in &self.routes {
            let key = r.route().key();
            let at = |m: &str| format!("route {key}: {m}");
            if !PAIRS.contains(&r.pair.as_str()) {
                return Err(at("pair must be Bitcoin, Zcash or Monero (case-sensitive)"));
            }
            if r.direction != TAKER_SELLS_FOREIGN && r.direction != TAKER_SELLS_LEZ {
                return Err(at("direction must be TakerSellsForeign or TakerSellsLez"));
            }
            if r.pair == "Monero" && r.direction != TAKER_SELLS_LEZ {
                return Err(at("Monero exists in one direction only: TakerSellsLez"));
            }
            if !seen.insert(key.clone()) {
                return Err(at("listed twice"));
            }
            if r.target_offers == 0 || r.target_offers > 8 {
                return Err(at("target_offers must be 1..8"));
            }
            let trio = [
                r.minimum_foreign_units.is_some(),
                r.maximum_foreign_units.is_some(),
                r.offer_ttl_seconds.is_some(),
            ];
            if trio.iter().any(|x| *x) && !trio.iter().all(|x| *x) {
                return Err(at(
                    "set minimum_foreign_units, maximum_foreign_units and offer_ttl_seconds together, or none of them",
                ));
            }
            if let (Some(min), Some(max), Some(ttl)) = (
                r.minimum_foreign_units,
                r.maximum_foreign_units,
                r.offer_ttl_seconds,
            ) {
                if min == 0 || max < min {
                    return Err(at("need 0 < minimum_foreign_units <= maximum_foreign_units"));
                }
                if !(1..=86_400).contains(&ttl) {
                    return Err(at("offer_ttl_seconds must be 1..86400"));
                }
                if r.renew_before_seconds >= ttl {
                    return Err(at("renew_before_seconds must be shorter than offer_ttl_seconds"));
                }
            }
            if let Some(rule) = &r.price {
                if rule.spread_bps >= 10_000 {
                    return Err(at("price.spread_bps must be below 10000"));
                }
                if rule.foreign_units_per_lot == 0 {
                    return Err(at("price.foreign_units_per_lot must be positive"));
                }
                let fixed = (
                    rule.reference_lez_units.is_some(),
                    rule.reference_foreign_units.is_some(),
                );
                match (rule.reference_file.is_some(), fixed) {
                    (true, (false, false)) | (false, (true, true)) => {}
                    _ => {
                        return Err(at(
                            "price: set either reference_file, or both reference_lez_units and reference_foreign_units",
                        ))
                    }
                }
                if rule.reference_lez_units == Some(0) || rule.reference_foreign_units == Some(0) {
                    return Err(at("price: the fixed reference must be positive"));
                }
            }
        }
        Ok(())
    }

    pub fn state_path(&self) -> PathBuf {
        self.keeper.state_dir.join("state.json")
    }
    pub fn journal_path(&self) -> PathBuf {
        self.keeper.state_dir.join("journal.jsonl")
    }
    pub fn pauses_path(&self) -> PathBuf {
        self.keeper.state_dir.join("pauses.json")
    }

    pub fn is_terminal(&self, phase: &str) -> bool {
        self.keeper
            .terminal_phases
            .iter()
            .any(|t| crate::types::same_name(t, phase))
    }

    pub fn route_cfg(&self, route: &Route) -> Option<&RouteCfg> {
        self.routes.iter().find(|r| &r.route() == route)
    }
}

/// A commented starting point, written by `maker-keeper init`.
pub const STARTER: &str = r#"# maker-keeper configuration
#
# The keeper talks to your maker over its owner socket. That socket has
# owner-level control, including methods that move funds. The keeper itself
# only reads state, saves route terms, and publishes or withdraws offers.

[maker]
socket = "/run/lez/maker/node.sock"
timeout_seconds = 120
# Shown in reports only.
# public_key = "02..."

[keeper]
state_dir = "/var/lib/maker-keeper"
tick_seconds = 30
# A full snapshot goes to the journal at least this often.
heartbeat_seconds = 300
# The keeper only withdraws offers whose id starts with this prefix.
id_prefix = "mk"

[limits]
# Stop offering while this many swaps are open. 0 = no limit.
max_open_swaps = 3
pause_on_attention = true
pause_when_degraded = true

# One block per route you want kept alive.
[[route]]
pair = "Bitcoin"
direction = "TakerSellsForeign"   # takers pay BTC, you pay out LEZ
target_offers = 1
renew_before_seconds = 120
# Leave these three out to use the configuration already saved on the maker.
minimum_foreign_units = 10000
maximum_foreign_units = 100000
offer_ttl_seconds = 3600

# Optional: follow a reference price with a spread.
[route.price]
# Your own price source writes this file:
#   {"lez_units": 100000, "foreign_units": 1000, "observed_at_unix_seconds": 1798293785}
reference_file = "/var/lib/maker-keeper/btc-lez.json"
reference_max_age_seconds = 900
spread_bps = 50
foreign_units_per_lot = 1000
min_change_bps = 10
# Pause instead of following a move larger than this (2000 = 20%). 0 = no limit.
max_change_bps = 2000

# Optional: balance guard for the asset you fund on this route (LEZ here).
[route.inventory]
warn_below = 50000000
fee_reserve = 1000000
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_starter_config_is_valid() {
        let cfg = Config::parse(STARTER).unwrap();
        assert_eq!(cfg.routes.len(), 1);
        assert!(cfg.routes[0].manages_configuration());
        assert!(cfg.is_terminal("completed"));
        assert!(!cfg.is_terminal("BothLegsLocked"));
    }

    #[test]
    fn typos_are_refused() {
        let bad = STARTER.replace("pause_on_attention", "pause_on_atention");
        assert!(Config::parse(&bad).unwrap_err().contains("unknown field"));
    }

    #[test]
    fn route_rules() {
        let base = "[maker]\nsocket = \"/s\"\n[[route]]\n";
        let err = |body: &str| Config::parse(&format!("{base}{body}")).unwrap_err();
        assert!(err("pair = \"bitcoin\"\ndirection = \"TakerSellsLez\"").contains("pair must be"));
        assert!(err("pair = \"Monero\"\ndirection = \"TakerSellsForeign\"").contains("one direction"));
        assert!(err("pair = \"Bitcoin\"\ndirection = \"TakerSellsLez\"\nminimum_foreign_units = 5")
            .contains("together"));
        assert!(Config::parse("[maker]\n").unwrap_err().contains("exactly one"));
        assert!(Config::parse(&format!(
            "{base}pair = \"Zcash\"\ndirection = \"TakerSellsLez\"\n"
        ))
        .is_ok());
    }
}
