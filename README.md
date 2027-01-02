# maker-keeper

Operator automation for an atomic-swap maker on the Logos stack: a Logos module
and a command-line tool that keep a maker's offers live, priced and backed, and
keep a tamper-evident record of what happened.

It works with a maker that implements the RFP-003 specification (the one
Lambda Prize LP-0027 refers to) and exposes the owner API of
[`gateway-fm/lez-atomic-swaps`](https://github.com/gateway-fm/lez-atomic-swaps)
(JSON-RPC over the maker's owner Unix socket). It is an add-on: it does not run
swaps, sign anything or hold keys. The maker does all of that.

## Status

Read this before relying on it.

| Part | State |
|---|---|
| Core engine, CLI, mock maker | Built. The test suite passes in CI on Linux, macOS and Windows, and the end-to-end demo passes on Linux and macOS. |
| Unix-socket transport (what a real maker uses) | Tested in CI on Linux and macOS. |
| Logos module (`maker_keeper`) | CI builds the `.lgx` package with `nix build .#lgx`, installs and loads it in `logoscore`, and calls `configure`, `tick` and `verify_journal` against the mock maker over a Unix socket; the mock then shows the offer the module published. |
| A real maker on a private devnet | **Tested in CI** (the `real maker` workflow). The CLI runs against Gateway's Maker Node v0.4.3 on Gateway's own release stack: a private LEZ devnet, Bitcoin regtest, and the Maker and Taker Nodes. See below. |
| The Logos module against a real maker | **Not tested.** The module shares the engine the CLI uses, but only the CLI has been run against the real maker. |
| A real maker on a public testnet | **Not tested.** Gateway's released maker targets LEZ v0.2; the public testnet runs v0.4. |
| Weeks of unattended running | **Not tested.** The longest run against the real maker is a few minutes. |

### What the real-maker run checks

[`scripts/real-maker.sh`](scripts/real-maker.sh) drives the keeper against the
Maker Node's owner socket and confirms each step by asking the maker itself
(`maker_offer_list`, `swap_history`), not by trusting the keeper's own output:

1. **Inventory guard.** An offer larger than the maker's LEZ balance is not
   published; the route is paused with a critical alert.
2. **Publish.** With terms the balance covers, the keeper saves the route and
   publishes one offer.
3. **Idle tick.** A second tick changes nothing.
4. **Reprice.** The reference price moves 5%; the keeper withdraws the offer
   and publishes one at the new price.
5. **Pause and resume.** The offer is withdrawn on pause and published again
   on resume.
6. **A real swap.** The Taker Node discovers the keeper's offer over the
   network, takes it (500,000 sat for LEZ) and the two Nodes settle it on both
   chains. Meanwhile the keeper counts the open swap, publishes a fresh offer
   to replace the taken one, and records the swap and its transactions in the
   journal and the operating report.
7. **Journal.** The hash chain verifies at the end.

The workflow needs no server: Gateway's images are arm64, and it runs them on
GitHub's `ubuntu-24.04-arm` runner. Each run uploads the keeper's output, its
journal and report, and every raw answer of the maker as the `real-maker-run`
artifact. To run it yourself on an arm64 machine with Docker, start Gateway's
bundle with `./scripts/start.sh --quick`, build the keeper for
`aarch64-unknown-linux-musl`, and run `scripts/real-maker.sh BIN_DIR`.

The first real-maker runs needed no change to the keeper: the mock, written
from `docs/api/README.md` of `lez-atomic-swaps` v0.4.3, matched the real
maker on everything the run exercises. One thing the run did teach: on this
stack the Taker would not start a 5,000 sat swap (it answered `Taker
dependency unavailable`), while a 500,000 sat one went through, so route
bounds should be set with the Bitcoin lock fee in mind.

## What it adds

A maker's signed offer is one reservation with an expiry: once a taker accepts
it, or its time runs out, the maker is no longer offering anything until the
operator publishes again. Keeping a route available for weeks means doing that
by hand, around the clock. maker-keeper does it, and adds the checks an operator
would otherwise do by eye.

| Feature | What it does |
|---|---|
| Offer keep-alive | Keeps `target_offers` live on each route. Republishes when an offer is taken or expires, or `renew_before_seconds` ahead of expiry so the route never goes dark. |
| Reference pricing | Reads a reference price from a file your own price source writes, applies a spread in basis points on the side that favours the maker, and saves it as the maker's local price. Small moves below `min_change_bps` are ignored. A reference older than `reference_max_age_seconds`, or dated in the future, stops quoting. So does one further than `max_change_bps` (20% by default) from the price on the maker. |
| Offer replacement | When terms change, withdraws the keeper's own outdated offers and publishes at the new terms. |
| Inventory guard | Before offering, checks that the maker holds enough of the asset it would pay out: LEZ, BTC (`trusted_sat`), or for Zcash one mature uncommitted output large enough for a swap. Pauses and alerts when it does not, or when the maker does not report the balance. |
| Exposure limit | Stops offering while `max_open_swaps` swaps are in flight. |
| Safety pauses | Stops offering when the maker is not ready, delivery or chat is down, LEZ finality has stalled, a route's chain is unavailable, or a swap needs the operator. If swaps, offers, prices or pauses cannot be read for three ticks, the keeper withdraws its own offers. |
| Manual pause | `pause` / `resume` per route, effective at the next tick. |
| Evidence journal | An append-only, hash-chained log of every offer, swap, pause, outage and alert, with a heartbeat. |
| Operating report | Markdown from the journal: availability per route, every interruption with cause and duration, every swap with its transaction ids, totals by outcome, and the periods the keeper itself was not running. |
| Alerts | Raised once, cleared once: to the terminal, an optional JSON-lines file, and Logos module events. |

What it deliberately does not do: choose prices for you, take the other side of
anything, touch a swap in progress, or call any maker method that moves funds.
The only maker methods it calls are the reads plus `maker_local_route_save_v1`,
`maker_offer_publish_v1` and `maker_offer_withdraw`.

## Try it without a maker

```sh
./demo.sh                          # Linux/macOS, over a Unix socket
DEMO_TCP=127.0.0.1:18990 ./demo.sh # anywhere (Git Bash on Windows too)
```

The demo starts the bundled mock maker and walks through ten steps: dry-run
status, first publish, an idle tick, a 5% reprice, a taker accepting the offer,
the swap completing, a balance shortfall, the top-up, a manual pause, and
finally the journal check and the operating report.

## Install

```sh
cargo install --path cli            # the `maker-keeper` tool
maker-keeper init                   # writes maker-keeper.toml
maker-keeper status                 # what it sees, what it would do; changes nothing
maker-keeper tick                   # apply once
maker-keeper run                    # keep running
```

Run it on the maker's host, as a user that can open the maker's owner socket.
That socket has owner-level control of the maker, so treat access to it the way
you treat the maker's keys.

### Commands

| Command | Effect |
|---|---|
| `init [-o FILE]` | Write a commented starter configuration. |
| `status [--json]` | Read the maker and print what the keeper would do. Sends no changes, writes no files. |
| `tick [--json]` | One pass, applied. Exit code 2 if the pass could not complete. |
| `run` | One pass every `tick_seconds`, until stopped. |
| `pause --pair P --direction D [--reason TEXT]` | Stop offering on a route. |
| `resume --pair P --direction D` | Lift a manual pause. |
| `report [--days N \| --since UNIX] [--until UNIX] [-o FILE]` | Verify the journal and render the report. |
| `journal verify` | Check every record's sequence number and hash. |
| `journal tail [-n N]` | Print the last records. |

`--config FILE` (or `MAKER_KEEPER_CONFIG`) selects the configuration; the
default is `maker-keeper.toml` in the current directory. Pairs are `bitcoin`,
`zcash`, `monero`; directions are `taker-sells-foreign` (takers pay the foreign
coin, the maker pays LEZ) and `taker-sells-lez` (takers pay LEZ, the maker pays
the foreign coin).

## Configuration

`maker-keeper init` writes a commented file; [examples/btc-zec.toml](examples/btc-zec.toml)
covers two pairs in both directions. Unknown keys are refused, so a typo cannot
silently disable a guard.

Amounts are in each chain's smallest unit (satoshis, zatoshis, LEZ atomic
units). A price is `lez_units_per_lot / foreign_units_per_lot` and does not
flip with direction.

| Key | Meaning |
|---|---|
| `[maker] socket` / `tcp` | The owner endpoint. Exactly one. A real maker uses `socket`. |
| `[keeper] state_dir` | Where the journal, state and pauses live. |
| `[keeper] tick_seconds`, `heartbeat_seconds` | Pass interval; how often a full snapshot is journalled. |
| `[keeper] id_prefix` | Prefix of the offer ids the keeper creates. It only ever withdraws offers carrying it, so offers you publish by hand are left alone (and count toward the target). |
| `[keeper] alerts_file` | Optional JSON-lines file for alerts. |
| `[limits] max_open_swaps` | 0 means no limit. |
| `[limits] pause_on_attention`, `pause_when_degraded` | Both default to true. |
| `[[route]] pair`, `direction` | The route. |
| `target_offers`, `renew_before_seconds` | How many live offers to keep, and how far ahead of expiry to renew. |
| `minimum_foreign_units`, `maximum_foreign_units`, `offer_ttl_seconds` | Route terms. Give all three and the keeper saves them on the maker; leave all three out and it uses whatever is already saved there and never rewrites it. |
| `withdraw_on_pause`, `replace_stale_offers` | Both default to true. |
| `[route.price]` | Optional. `reference_file` (or fixed `reference_lez_units` + `reference_foreign_units`), `spread_bps`, `foreign_units_per_lot`, `min_change_bps`, `max_change_bps`, `reference_max_age_seconds`. `max_change_bps` is measured from the price on the maker, in either direction; after a real move that large, raise it (0 = no limit) and restart the keeper. |
| `[route.inventory]` | Optional. `warn_below`, `pause_below`, `fee_reserve`, `allow_unknown_balance`. Without it the keeper still requires enough to back the offers. |

The reference file is one JSON object, rewritten by whatever you use as a price
source:

```json
{"lez_units": 100000, "foreign_units": 1000, "observed_at_unix_seconds": 1798293785}
```

The spread rounds in the maker's favour: when the maker pays LEZ the quote is
rounded down, when it receives LEZ it is rounded up.

## The Logos module

The repository root is a Logos module (`metadata.json`, `flake.nix`,
`CMakeLists.txt`, crate in `rust-lib/`), built with
[logos-module-builder](https://github.com/logos-co/logos-module-builder):

```sh
nix build .#lgx -o lgx
logosctl install lgx/*.lgx -y
logosctl module load maker_keeper
logosctl call maker_keeper configure /etc/maker-keeper.toml
logosctl call maker_keeper status
logosctl call maker_keeper start 30
```

The module and the CLI are the same code: both call
[`service.rs`](rust-lib/core/src/service.rs) in the core crate, and read the
same configuration file and state directory. Run one or the other against a
given state directory, not both at once.

| Method | Returns |
|---|---|
| `configure(config_path)` | `{"ok":true,"routes":[...],"state_dir":"..."}` |
| `status()` | `{"ok":..,"running":..,"report":{...}}`; changes nothing |
| `tick()` | Same shape, after applying one pass |
| `start(interval_seconds)` | `true` once the background loop runs; `0` uses `tick_seconds` |
| `stop()` | `true` if it was running |
| `is_running()` | `bool` |
| `pause(pair, direction, reason)` | `{"ok":true,"route":"...","paused":true}` |
| `resume(pair, direction)` | `{"ok":true,"route":"...","paused":false,"was_paused":..}` |
| `report(since_unix_seconds)` | `{"ok":true,"markdown":"..."}` |
| `verify_journal()` | `{"ok":true,"records":N,"first_at":..,"last_at":..}` |
| `flush_events()` | Number of queued events emitted |

A failure is always `{"ok":false,"error":"..."}`.

The module cannot tell which module is calling it. `configure` therefore accepts
one file for as long as the module stays loaded: the one named in
`MAKER_KEEPER_CONFIG` if that is set in the module host's environment, otherwise
the first one loaded. Set the variable, so that no other module can get there
first. `pause`, `resume`, `start`, `stop` and `tick` remain open to any module.

Events: `alert(alert_json)` when an alert is raised or cleared, and
`action(action_json)` for each publish, withdraw or route save. Events from the
background loop are queued and emitted on the module's own thread at the next
call into the module (`flush_events()` does only that). Whether the generated
emitter is safe to call from another thread is not documented, so the module
does not do it.

## Evidence

Everything the keeper sees or does is appended to `journal.jsonl` in the state
directory. Each record carries the SHA-256 of the previous line, so an edited,
removed or reordered record is detected by `journal verify`, and `report`
refuses to build from a journal that does not verify.

The report is written for a maker operator who has to account for a run:

- **Availability** per route: time offering, time not offering, and time the
  keeper has no record for. Unobserved time is never counted as up.
- **Interruptions**: start, end, duration and cause of every period a route was
  not offering.
- **Swap attempts**: one row per swap with its reference, the offer it came
  from, pair, direction, outcome, times and the transaction ids the maker
  reports for it.
- **Swap totals** by pair and outcome.
- **Alerts** and the **keeper's own record**, including its gaps.

The `## Swap attempts` and `## Swap totals` headings match the sections the
Lambda Prize LP-0028 submission asks a maker operator for. Two things the
keeper cannot know and the report does not claim: who the takers were (so no
taker count), and whether a swap was the operator's own. The hash chain shows
the journal was not edited after the fact; it does not prove the records were
true when written. The transaction ids are what a third party can check.

## How a tick works

1. If an earlier change got no definite answer, send it again with the same
   request id and the same body. Only the three methods above are ever sent,
   whatever the state file says. The maker answers a replay with the original
   result, so a lost reply can never produce a second offer.
2. `maker_health`. No answer means an outage: recorded once, with its end.
3. Read routes, prices, offers, swaps and balances.
4. Record swaps that are new, moved or finished.
5. For each configured route, decide whether it should be offering, and make the
   maker match: save terms, withdraw outdated offers, publish what is missing.
6. Raise and clear alerts, write a heartbeat if one is due.

Every change is written to the state file before it is sent and cleared only on
a definite answer. Nothing is remembered about the maker between ticks except
what it cannot report itself.

## Limits

- Monero balances are not exposed by the maker API, so a Monero route is not
  inventory-checked. The report says so.
- A route whose price comes from a Logos price module (`logos_c_api`) is left
  alone: guarded publication needs the local price row.
- Withdrawing an offer and publishing its replacement are two calls. For a
  moment in between the route has no offer, or a taker may reserve the old one;
  that swap then proceeds at the old terms.
- While a tick is waiting on a slow maker, module calls wait too (up to
  `timeout_seconds`).
- The balance check is a point-in-time read, not a reservation.

## Development

```sh
cargo test --workspace --features mock
```

- `rust-lib/core`: the engine, the maker client, the journal and report, the
  mock maker (`--features mock`).
- `rust-lib/src/lib.rs`: the Logos module boundary.
- `cli`: `maker-keeper`, and `maker-keeper-mock` with `--features mock`.

The core sits inside `rust-lib/` because the module builder copies only that
directory into its build sandbox.

## Licence

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your
option.
