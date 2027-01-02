//! The `maker_keeper` Logos module: operator automation for an atomic-swap
//! maker, callable by other modules and by `logoscore call`.
//!
//! This file is only the module boundary. The trait below is the contract (the
//! builder derives the `.lidl` from it); every method forwards to
//! `maker_keeper_core::service::Service`, which is where the behaviour and its
//! tests live. The same core backs the `maker-keeper` command-line tool, so the
//! module and the CLI cannot drift apart.
//!
//! Every method that returns a `String` returns JSON. A failure is
//! `{"ok":false,"error":"..."}`.

use maker_keeper_core::service::Service;

pub trait MakerKeeperModule: Send + 'static {
    /// Loads a maker-keeper configuration file (TOML). Call this first. Only
    /// one file is accepted for as long as the module stays loaded: the one in
    /// `MAKER_KEEPER_CONFIG` if that is set, otherwise the first one loaded.
    /// Returns `{"ok":true,"routes":[...],"state_dir":"..."}`.
    fn configure(&mut self, config_path: String) -> String;

    /// What the keeper sees on the maker and what it would do now. Changes
    /// nothing. Returns `{"ok":..,"running":..,"report":{...}}`.
    fn status(&mut self) -> String;

    /// Runs one tick now: applies the configuration to the maker once.
    fn tick(&mut self) -> String;

    /// Starts ticking in the background. `interval_seconds` of zero or less
    /// uses `tick_seconds` from the configuration. False if not configured or
    /// already running.
    fn start(&mut self, interval_seconds: i64) -> bool;

    /// Stops the background loop. False if it was not running.
    fn stop(&mut self) -> bool;

    /// Whether the background loop is running.
    fn is_running(&mut self) -> bool;

    /// Stops offering on one route until `resume`. `pair` is bitcoin, zcash or
    /// monero; `direction` is taker-sells-foreign or taker-sells-lez.
    fn pause(&mut self, pair: String, direction: String, reason: String) -> String;

    /// Lifts a manual pause.
    fn resume(&mut self, pair: String, direction: String) -> String;

    /// The operating report since `since_unix_seconds`:
    /// `{"ok":true,"markdown":"..."}`.
    fn report(&mut self, since_unix_seconds: i64) -> String;

    /// Checks the evidence journal's sequence numbers and hash chain.
    fn verify_journal(&mut self) -> String;

    /// Emits the events queued by background ticks and returns how many.
    fn flush_events(&mut self) -> i64;

    fn on_context_ready(&mut self, _ctx: &RustModuleContext) {}
}

/// Subscribe with `modules().maker_keeper.on_alert(...)` / `on_action(...)`.
pub trait MakerKeeperModuleEvents {
    /// An alert was raised or cleared:
    /// `{"event":"raised"|"cleared","at":..,"key":..,"severity":..,"message":..}`.
    fn alert(&self, alert_json: String);
    /// The keeper changed something on the maker:
    /// `{"kind":"publish"|"withdraw"|"route_save","route":..,"offer_id":..,"outcome":..,"at":..}`.
    fn action(&self, action_json: String);
}

include!(concat!(env!("CARGO_MANIFEST_DIR"), "/generated/provider_gen.rs"));

struct Keeper {
    service: Service,
}

impl Default for Keeper {
    /// `Service::new` reads `MAKER_KEEPER_CONFIG`; its `default` does not.
    fn default() -> Self {
        Self { service: Service::new() }
    }
}

impl Keeper {
    /// Events are emitted here, on the module's own thread, never from the
    /// background loop: ticks queue them and the next call into the module
    /// delivers them.
    fn flush(&mut self) -> i64 {
        let events = self.service.take_events();
        for (kind, payload) in &events {
            match kind.as_str() {
                "alert" => emit_alert(payload),
                _ => emit_action(payload),
            }
        }
        events.len() as i64
    }
}

impl MakerKeeperModule for Keeper {
    fn configure(&mut self, config_path: String) -> String {
        self.service.configure(&config_path)
    }

    fn status(&mut self) -> String {
        let answer = self.service.status();
        self.flush();
        answer
    }

    fn tick(&mut self) -> String {
        let answer = self.service.tick();
        self.flush();
        answer
    }

    fn start(&mut self, interval_seconds: i64) -> bool {
        self.service.start(interval_seconds)
    }

    fn stop(&mut self) -> bool {
        let stopped = self.service.stop();
        self.flush();
        stopped
    }

    fn is_running(&mut self) -> bool {
        self.flush();
        self.service.is_running()
    }

    fn pause(&mut self, pair: String, direction: String, reason: String) -> String {
        self.service.pause(&pair, &direction, &reason)
    }

    fn resume(&mut self, pair: String, direction: String) -> String {
        self.service.resume(&pair, &direction)
    }

    fn report(&mut self, since_unix_seconds: i64) -> String {
        self.service.report(since_unix_seconds)
    }

    fn verify_journal(&mut self) -> String {
        self.service.verify_journal()
    }

    fn flush_events(&mut self) -> i64 {
        self.flush()
    }
}

#[no_mangle]
pub extern "Rust" fn logos_module_install() {
    install::<Keeper>();
}
