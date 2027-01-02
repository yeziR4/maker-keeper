//! What the keeper must remember between ticks and across restarts.
//!
//! The maker API asks clients to keep request ids and the original mutation
//! bodies durably, and to replay the same id and body after an unclear
//! outcome. `pending` is that record: it is written to disk before the
//! request is sent and cleared only on a definite answer.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PendingMutation {
    /// `route_save`, `publish` or `withdraw`.
    pub kind: String,
    pub method: String,
    /// The exact JSON object that was (or is about to be) sent.
    pub body: String,
    pub request_id: String,
    pub route: String,
    #[serde(default)]
    pub offer_id: Option<String>,
    pub created_at: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct RouteState {
    /// At least one offer was live on this route at the last tick.
    pub live: bool,
    /// When `live` last changed.
    pub since: u64,
    #[serde(default)]
    pub reasons: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct SwapRecord {
    pub pair: String,
    pub direction: String,
    pub phase: String,
    pub first_seen: u64,
    pub last_change: u64,
    #[serde(default)]
    pub terminal_at: Option<u64>,
    #[serde(default)]
    pub offer_id: Option<String>,
    #[serde(default)]
    pub attention: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AlertState {
    pub since: u64,
    pub severity: String,
    pub message: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Outage {
    pub since: u64,
    pub cause: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct State {
    #[serde(default)]
    pub next_id: u64,
    #[serde(default)]
    pub pending: Option<PendingMutation>,
    #[serde(default)]
    pub routes: BTreeMap<String, RouteState>,
    #[serde(default)]
    pub swaps: BTreeMap<String, SwapRecord>,
    #[serde(default)]
    pub alerts: BTreeMap<String, AlertState>,
    #[serde(default)]
    pub outage: Option<Outage>,
    #[serde(default)]
    pub last_heartbeat: u64,
    #[serde(default)]
    pub last_tick: u64,
    #[serde(default)]
    pub last_error: Option<String>,
    /// Ticks since the last complete one in which the maker answered but
    /// something the guards need could not be read.
    #[serde(default)]
    pub blind_ticks: u32,
}

impl State {
    /// A missing file is a fresh start. An unreadable one is an error: the
    /// keeper refuses to guess rather than forget a pending mutation.
    pub fn load(path: &Path) -> Result<State, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|e| format!("{} is not valid state: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(format!("cannot read {}: {e}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        write_atomic(path, text.as_bytes())
    }

    /// A fresh identifier: `<prefix>-<kind>-<unix seconds in hex>-<counter in hex>`.
    pub fn new_id(&mut self, prefix: &str, kind: char, now: u64) -> String {
        self.next_id += 1;
        format!("{prefix}-{kind}-{now:08x}-{:04x}", self.next_id)
    }
}

/// Write to a temporary file, sync it, then rename over the target, so a
/// crash never leaves a half-written file.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
    }
    let tmp = path.with_extension("tmp");
    let io = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
    {
        let mut f = std::fs::File::create(&tmp).map_err(io)?;
        f.write_all(bytes).map_err(io)?;
        f.sync_all().map_err(io)?;
    }
    std::fs::rename(&tmp, path).map_err(io)
}

/// Routes the operator has paused by hand. Kept in its own file so the
/// `pause` and `resume` commands never race the running keeper's state file.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Pauses {
    #[serde(default)]
    pub routes: BTreeMap<String, ManualPause>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ManualPause {
    pub since: u64,
    pub reason: String,
}

impl Pauses {
    pub fn load(path: &Path) -> Result<Pauses, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|e| format!("{} is not valid: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Pauses::default()),
            Err(e) => Err(format!("cannot read {}: {e}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        write_atomic(path, text.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("mk-state-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn round_trips_and_survives_a_missing_file() {
        let dir = tmp("rt");
        let path = dir.join("state.json");
        assert_eq!(State::load(&path).unwrap(), State::default());
        let mut s = State::default();
        let id = s.new_id("mk", 'o', 0x6950_a3f1);
        assert_eq!(id, "mk-o-6950a3f1-0001");
        assert!(crate::maker::valid_id(&id));
        s.pending = Some(PendingMutation {
            kind: "publish".into(),
            method: "maker_offer_publish_v1".into(),
            body: "{}".into(),
            request_id: "mk-p-00000001-0001".into(),
            route: "Bitcoin/TakerSellsForeign".into(),
            offer_id: Some(id),
            created_at: 5,
        });
        s.save(&path).unwrap();
        assert_eq!(State::load(&path).unwrap(), s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_file_is_an_error_not_a_reset() {
        let dir = tmp("bad");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        std::fs::write(&path, "{ not json").unwrap();
        assert!(State::load(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

}
