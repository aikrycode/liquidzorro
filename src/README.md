# liquidzorro internals

How the plugin is built, laid out and tested. For installing and using it, see the [main README](../README.md).

## Architecture

```
Zorro.exe (32-bit, Lite-C) or Zorro64.exe
   |  synchronous C ABI calls: BrokerOpen / BrokerLogin / BrokerTime / BrokerAsset /
   |  BrokerHistory2 / BrokerAccount / BrokerBuy2 / BrokerSell2 / BrokerTrade / BrokerCommand
   v
Hyperliquid.dll  (this crate, a Rust cdylib, in Zorro's Plugin\ or Plugin64\ folder)
   +-- ffi      -- the extern "C" exports, checked against Zorro's trading.h
   +-- bridge   -- each call blocks on the Tokio runtime over the SDK's async API
   |    +-- export, twap, deadman -- EXPORT_ASSETS, SET_TWAP, SET_DEADMAN
   +-- feed     -- live prices and books over the WebSocket, HTTP as the fallback
   +-- assets   -- perp or spot, and each asset's lot, price step and rounding
   +-- state    -- the session, the trade book, Zorro's callbacks
   +-- journal  -- the trade book on disk, for a restart of Zorro
   +-- l1       -- signing for exchange actions the SDK has no method for
   +-- runtime  -- the one Tokio runtime, kept for the DLL's lifetime
   +-- hyperliquid-rust-sdk (path dependency) -- InfoClient and ExchangeClient
```

Zorro calls the plugin from one thread and waits for each answer. The SDK is async, so `bridge` runs each request to completion on a runtime the DLL owns (`runtime::get().block_on(...)`). Prices come from the `feed` module's WebSocket subscription while it is up, so the calls Zorro makes every tick do not wait on the network.

Every export is wrapped in a panic guard (`ffi::guard`). A Rust panic unwinding across `extern "C"` is undefined behaviour, so a panic is caught, logged through Zorro's message callback, and turned into the call's failure value instead of crashing Zorro.

## Source layout

| File | Role |
| --- | --- |
| `Cargo.toml` | The crate is a `cdylib`. Depends on `hyperliquid_rust_sdk` (a sibling checkout), `alloy` for keys and signing, `tokio`, and `serde` for the journal. |
| `build.rs` | Stamps the build with its commit, shown in Zorro's "plugin loaded" line. |
| `src/lib.rs` | Crate root: the module tree and the exported functions. |
| `src/ffi.rs` | The exports Zorro calls, and `BrokerCommand`'s commands. |
| `src/bridge/mod.rs` | Login, prices, history, orders, closes, trade status, account, positions, leverage and funding, and the restart check against the exchange. |
| `src/bridge/export.rs` | `EXPORT_ASSETS`: a Zorro asset list from the exchange's own data. |
| `src/bridge/twap.rs` | TWAP entries (`SET_TWAP`): placing, following and stopping them. |
| `src/bridge/deadman.rs` | The dead-man's switch (`SET_DEADMAN`). |
| `src/feed.rs` | The WebSocket price and book feed, with HTTP as the fallback. |
| `src/assets.rs` | Resolves a symbol to the perp or spot universe; its lot, `PIP` and price rounding. |
| `src/state.rs` | The logged-in clients, the trade book (Zorro trade id to exchange order), and Zorro's callbacks. |
| `src/journal.rs` | Writes the trade book after every change and reads it back at the first login of a new process. |
| `src/l1.rs` | Signs actions the SDK does not cover, such as TWAPs. |
| `src/runtime.rs` | The Tokio runtime. |

### Tests

| File | Role |
| --- | --- |
| `src/bridge/mock.rs` | A pretend Hyperliquid API on `localhost:3001`, with orders, fills, stops, positions, balances and API wallets, and an opt-in WebSocket that pushes mids and books. Every figure in it is made up. |
| `src/bridge/mock_tests.rs` | The bridge against that mock: orders, closes, stops, limits, leverage, history, export, cancel-all, restarts, TWAPs, the dead-man's switch, API wallets. |
| `src/feed_tests.rs` | The feed's rules, the feed against the mock's WebSocket (pushes, books, drops, restarts), and a few live ones. |
| `src/ffi_tests.rs` | Every export called as Zorro calls it, against the mock, and before a login. |
| `src/bridge/tests.rs` | `#[ignore]`d live tests against the real testnet; some trade. |
| `tests/ffi_harness.rs` | Loads the built DLL and calls every export through its C signature, with no network. |
| `tests/zorro/` | The unattended Zorro runner, its offline tests, and the scripts only it runs. |

## Building

```powershell
cargo build --release                                  # 64-bit, for Plugin64\
cargo build --release --target i686-pc-windows-msvc    # 32-bit, for Plugin\
```

Both produce `liquidzorro.dll`, which goes into Zorro's folder as `Hyperliquid.dll`.

## Testing

### Offline

```powershell
cargo test
cargo llvm-cov --lib --summary-only     # line coverage
```

No key and no network. Most tests trade against the mock on `localhost:3001`, so that port must be free. The mock's state and the plugin's are global, so each test holds a lock for its whole run (`mock::session()`).

### Live, on testnet

With `HL_TESTNET_PRIVKEY` set to a funded testnet key (see the main README's account setup):

```powershell
cargo test --lib -- --ignored --nocapture [name]
```

Each test is named by what it checks. The read-only ones spend nothing; the trading ones place orders a little over Hyperliquid's $10 minimum and close them, losing only spread and fees. `cancels_leftover_orders`, `stops_leftover_twaps`, `flattens_leftover_balance` (spot) and `flattens_leftover_perps` clear what an interrupted run left on the exchange.

### In Zorro, unattended

`tests/zorro/zorrorun.py` builds the plugin, deploys it into Zorro, runs the stages given and reads their results (Windows, Python 3.10+, standard library only):

```powershell
python tests/zorro/zorrorun.py --deploy unit probe restart spot:27 perp:58
```

- **Stages**, run in order:
  - `unit` is `cargo test`;
  - `live:<test>` is one of the live tests;
  - `probe` logs in through Zorro and prices one asset, with no orders;
  - `restart` runs `HyperliquidRestartTest` in two Zorro processes, one after the other: the first opens a trade and quits, the second resumes and closes it;
  - `agent` approves a fresh API wallet for the account and runs the probe logged in through it: the account's address in Login, and only the wallet's key in Zorro's environment (`HL_TESTNET_AGENT_KEY`, used on testnet when Login is set and Password blank);
  - `spot` and `perp` are the stress tests in `examples/`, and they trade on testnet.

  `:<n>` is the number of checks that must pass. The exit code is 0 only if every stage passed.
- **Settings** come from the repo's `.env`: `HL_TESTNET_PRIVKEY`, and `ZORRO_DIR` for the Zorro folder. The key reaches Zorro only through its environment, and keys and addresses are blanked in the output.
- **Free Zorro ignores `-trade`,** so the runner does what a person would: it opens Zorro on the script, selects Hyperliquid and Demo, checks that Login and Password are blank, and presses [Trade]. It stops Zorro at once if it sees a mainnet login.
- **A stored Password fails the run:** Zorro sends the key it stored at an earlier login even with the field blank (`Security = 0` in `Zorro.ini`), and the plugin's login line shows it as `Password set`. The run would then not use the key meant for it, so the runner reports it incomplete; set `Security = 1`.
- **Zorro must be closed first,** since it locks the DLL. `--close-zorro` closes it.
- **A run cut short** is followed by the four cleanup tests above.

`python -m unittest discover -s tests/zorro` tests the runner itself, with no Zorro.

### In CI

`.github/workflows/build.yml` runs on every push and pull request:

- **build:** the offline tests and both DLLs, with the SDK checked out beside the plugin at a pinned commit.
- **codeql:** static analysis (SAST) of the Rust plugin, the Python runner and the workflows, with CodeQL's `security-extended` queries, free for public repositories. Findings show in the repository's Security tab.
- **audit:** `cargo audit` against the RustSec advisory database. Advisories this repository cannot fix are listed, with the reason, in `.cargo/audit.toml`.

A `v*` tag also publishes the DLLs, the asset list and the examples as a release, but only once all three jobs have passed.

## Implementation notes

- **API wallets:** with an address in User, the key signs and everything is read from that address. At login the plugin asks the exchange the key's `userRole`, which must be `agent` for that account; `extraAgents` would not do, as it leaves out the unnamed wallet.
- **Trade ids** start at 100000 (Zorro wants at least six digits) and go on from the journal's last id after a restart, so a new trade never repeats an old one's id.
- **The journal** is `Data\Hyperliquid_<network>_<address>.trades.json`, written to a side file and renamed over the old one, so a crash mid-write leaves the previous book. Only a new process reads it; a re-login within one keeps the book in memory, and a login to another account or network drops it.
- **The restart check** asks the exchange about each restored trade's stop (open, triggered, or gone) and, for perps, whether the position is now flat. It retires a flat perp's trades only when they all point the same way.
- **Stops and take-profits** are reduce-only trigger orders on the exchange (`sl` and `tp`). A close cancels both; the exchange usually retires them with the position first, which the log reports as "already gone". A take-profit's limit is the entry price, so it never closes at a loss.
- **A resting entry's exits** wait in its trade record (`deferred_stop`, `deferred_tp`, journalled) and are placed when `BrokerTrade` first sees the order filled completely.
- **An exit that fired** is found by `BrokerTrade`, which asks about a trade's exit orders at most every 5 seconds and retires the trade at the exit's fills, reporting their price and profit.
- **Spot buys** pay their fee in the coin, so the trade is booked net of it; a close sells whole size steps and books any unsellable sliver as lost with the trade.
- **Fees** come from the fills feed, which can index a fill after the order reports it; the plugin retries the lookup, and books a late close fee on a later poll.
- **Prices without the feed** come from one `all_mids` request a second, shared by every asset.
