//! The keeper as a long-lived service with a string-typed API: what the Logos
//! module exposes to other modules and to `logoscore call`. It lives here,
//! not in the module crate, so it is covered by the ordinary test suite.
//!
//! Every method answers with JSON text. Failures are
//! `{"ok":false,"error":"..."}`; nothing panics across the module boundary.

use crate::config::Config;
use crate::engine::{self, Engine, TickReport};
use crate::types::{Route, PAIRS, TAKER_SELLS_FOREIGN, TAKER_SELLS_LEZ};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

/// Accepts `bitcoin`, `Bitcoin`, `taker-sells-foreign`, `TakerSellsForeign`...
pub fn parse_route(pair: &str, direction: &str) -> Result<Route, String> {
    let squash = |s: &str| s.replace(['-', '_'], "").to_ascii_lowercase();
    let pair = PAIRS
        .iter()
        .find(|p| squash(p) == squash(pair))
        .ok_or_else(|| format!("unknown pair `{pair}`: use bitcoin, zcash or monero"))?;
    let direction = [TAKER_SELLS_FOREIGN, TAKER_SELLS_LEZ]
        .into_iter()
        .find(|d| squash(d) == squash(direction))
        .ok_or_else(|| {
            format!("unknown direction `{direction}`: use taker-sells-foreign or taker-sells-lez")
        })?;
    Ok(Route::new(pair, direction))
}

/// An event for the host: `("alert" | "action", JSON payload)`.
pub type Event = (String, String);

fn fail(message: impl std::fmt::Display) -> String {
    json!({ "ok": false, "error": message.to_string() }).to_string()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn events_of(rep: &TickReport) -> Vec<Event> {
    let mut out = Vec::new();
    for a in &rep.alerts_raised {
        out.push((
            "alert".to_string(),
            json!({ "event": "raised", "at": rep.at, "key": a.key,
                    "severity": a.severity, "message": a.message })
            .to_string(),
        ));
    }
    for key in &rep.alerts_cleared {
        out.push((
            "alert".to_string(),
            json!({ "event": "cleared", "at": rep.at, "key": key }).to_string(),
        ));
    }
    for a in &rep.actions {
        let mut v = serde_json::to_value(a).unwrap_or(Value::Null);
        if let Some(o) = v.as_object_mut() {
            o.insert("at".into(), json!(rep.at));
        }
        out.push(("action".to_string(), v.to_string()));
    }
    out
}

#[derive(Default)]
pub struct Service {
    engine: Arc<Mutex<Option<Engine>>>,
    queue: Arc<Mutex<Vec<Event>>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    /// The only configuration file `configure` accepts. Set by the operator
    /// through `MAKER_KEEPER_CONFIG`, otherwise by the first `configure`.
    allowed: Option<PathBuf>,
}

impl Service {
    pub fn new() -> Self {
        Self::only(std::env::var_os("MAKER_KEEPER_CONFIG").filter(|p| !p.is_empty()).map(PathBuf::from))
    }

    /// A service that accepts only this configuration file, when one is given.
    pub fn only(allowed: Option<PathBuf>) -> Self {
        let mut s = Self::default();
        s.allowed = allowed;
        s
    }

    /// A service around an engine built elsewhere (tests, embedding).
    pub fn with_engine(engine: Engine) -> Self {
        let s = Self::default();
        *lock(&s.engine) = Some(engine);
        s
    }

    fn config(&self) -> Result<Config, String> {
        lock(&self.engine)
            .as_ref()
            .map(|e| e.cfg.clone())
            .ok_or_else(|| "not configured: call configure with the path of a configuration file".to_string())
    }

    pub fn is_running(&self) -> bool {
        self.worker.as_ref().map(|w| !w.is_finished()).unwrap_or(false)
    }

    /// Loads a configuration file. Refused while the keeper is running.
    ///
    /// Any module can call this, and the file decides the prices and the state
    /// directory, so the service sticks to one file for its whole life. That
    /// file may be loaded again after an edit.
    pub fn configure(&mut self, config_path: &str) -> String {
        if self.is_running() {
            return fail("stop the keeper before loading another configuration");
        }
        let real = |p: &Path| {
            std::fs::canonicalize(p).map_err(|e| format!("cannot read {}: {e}", p.display()))
        };
        let path = match real(Path::new(config_path)) {
            Ok(p) => p,
            Err(e) => return fail(e),
        };
        if let Some(allowed) = &self.allowed {
            if real(allowed).ok().as_ref() != Some(&path) {
                return fail("this keeper is tied to another configuration file; to change it, unload the module or set MAKER_KEEPER_CONFIG");
            }
        }
        match crate::open(&path) {
            Ok(engine) => {
                self.allowed = Some(path);
                let routes: Vec<String> = engine.cfg.routes.iter().map(|r| r.route().key()).collect();
                let state_dir = engine.cfg.keeper.state_dir.display().to_string();
                *lock(&self.engine) = Some(engine);
                json!({ "ok": true, "routes": routes, "state_dir": state_dir }).to_string()
            }
            Err(e) => fail(e),
        }
    }

    fn run_tick(&mut self, dry_run: bool) -> String {
        let rep = match lock(&self.engine).as_mut() {
            Some(e) => e.tick(dry_run),
            None => return fail("not configured: call configure with the path of a configuration file"),
        };
        if !dry_run {
            lock(&self.queue).extend(events_of(&rep));
        }
        json!({ "ok": rep.error.is_none(), "running": self.is_running(), "report": rep }).to_string()
    }

    /// What the keeper sees and would do. Changes nothing.
    pub fn status(&mut self) -> String {
        self.run_tick(true)
    }

    /// One tick, applied.
    pub fn tick(&mut self) -> String {
        self.run_tick(false)
    }

    /// Starts ticking in the background. `interval_seconds <= 0` uses the
    /// configured `tick_seconds`. Returns false if not configured or already
    /// running.
    pub fn start(&mut self, interval_seconds: i64) -> bool {
        if self.is_running() {
            return false;
        }
        let interval = {
            let mut guard = lock(&self.engine);
            let Some(engine) = guard.as_mut() else {
                return false;
            };
            let routes: Vec<String> = engine.cfg.routes.iter().map(|r| r.route().key()).collect();
            let interval = if interval_seconds > 0 {
                interval_seconds as u64
            } else {
                engine.cfg.keeper.tick_seconds
            };
            if engine
                .note(
                    "keeper_start",
                    json!({ "version": crate::VERSION, "routes": routes, "interval_seconds": interval }),
                )
                .is_err()
            {
                return false;
            }
            interval
        };
        self.stop.store(false, Ordering::SeqCst);
        let (engine, queue, stop) = (self.engine.clone(), self.queue.clone(), self.stop.clone());
        let spawned = std::thread::Builder::new()
            .name("maker-keeper".into())
            .spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    let rep = lock(&engine).as_mut().map(|e| e.tick(false));
                    if let Some(rep) = rep {
                        lock(&queue).extend(events_of(&rep));
                    }
                    // Sleep in short slices so `stop` is prompt.
                    let mut waited = 0u64;
                    while waited < interval * 1000 && !stop.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(100));
                        waited += 100;
                    }
                }
            });
        match spawned {
            Ok(handle) => {
                self.worker = Some(handle);
                true
            }
            Err(_) => false,
        }
    }

    /// Stops the background loop, waiting for a tick in progress to finish.
    /// Offers already published stay out until they expire or are withdrawn.
    pub fn stop(&mut self) -> bool {
        let Some(handle) = self.worker.take() else {
            return false;
        };
        self.stop.store(true, Ordering::SeqCst);
        let _ = handle.join();
        if let Some(engine) = lock(&self.engine).as_mut() {
            let _ = engine.note("keeper_stop", json!({}));
        }
        true
    }

    pub fn pause(&mut self, pair: &str, direction: &str, reason: &str) -> String {
        let done = parse_route(pair, direction).and_then(|route| {
            let cfg = self.config()?;
            let now = lock(&self.engine).as_ref().map(|e| e.now()).unwrap_or(0);
            engine::pause(&cfg, &route, reason, now)?;
            Ok(route)
        });
        match done {
            Ok(route) => json!({ "ok": true, "route": route.key(), "paused": true }).to_string(),
            Err(e) => fail(e),
        }
    }

    pub fn resume(&mut self, pair: &str, direction: &str) -> String {
        let done = parse_route(pair, direction).and_then(|route| {
            let cfg = self.config()?;
            let was_paused = engine::resume(&cfg, &route)?;
            Ok((route, was_paused))
        });
        match done {
            Ok((route, was_paused)) => {
                json!({ "ok": true, "route": route.key(), "paused": false, "was_paused": was_paused })
                    .to_string()
            }
            Err(e) => fail(e),
        }
    }

    /// The operating report from `since_unix_seconds` until now, as Markdown
    /// in the `markdown` field.
    pub fn report(&mut self, since_unix_seconds: i64) -> String {
        let built = self.config().and_then(|cfg| {
            let now = lock(&self.engine).as_ref().map(|e| e.now()).unwrap_or(0);
            crate::report(&cfg, since_unix_seconds.max(0) as u64, now)
        });
        match built {
            Ok(markdown) => json!({ "ok": true, "markdown": markdown }).to_string(),
            Err(e) => fail(e),
        }
    }

    pub fn verify_journal(&mut self) -> String {
        match self
            .config()
            .and_then(|cfg| crate::journal::verify(&cfg.journal_path()))
        {
            Ok(v) => json!({ "ok": true, "records": v.records,
                             "first_at": v.first_at, "last_at": v.last_at })
            .to_string(),
            Err(e) => fail(e),
        }
    }

    /// Events produced since the last call, oldest first.
    pub fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut *lock(&self.queue))
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_parse_in_either_spelling() {
        let a = parse_route("bitcoin", "taker-sells-foreign").unwrap();
        let b = parse_route("Bitcoin", "TakerSellsForeign").unwrap();
        assert_eq!(a, b);
        assert_eq!(a.key(), "Bitcoin/TakerSellsForeign");
        assert_eq!(parse_route("ZCASH", "taker_sells_lez").unwrap().key(), "Zcash/TakerSellsLez");
        assert!(parse_route("doge", "taker-sells-lez").is_err());
        assert!(parse_route("bitcoin", "sideways").is_err());
    }

    #[test]
    fn an_unconfigured_service_refuses_politely() {
        let mut s = Service::new();
        for answer in [s.status(), s.tick(), s.pause("bitcoin", "taker-sells-lez", ""), s.report(0), s.verify_journal()] {
            let v: Value = serde_json::from_str(&answer).unwrap();
            assert_eq!(v["ok"], false);
            assert!(v["error"].as_str().unwrap().contains("not configured"), "{answer}");
        }
        assert!(!s.start(1));
        assert!(!s.stop());
        let v: Value = serde_json::from_str(&s.configure("no/such/file.toml")).unwrap();
        assert_eq!(v["ok"], false);
    }
}
