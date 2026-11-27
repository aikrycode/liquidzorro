# liquidzorro

> **Disclaimer.** This software is pre-release, experimental ("beta") software provided for testing and development purposes. It interacts with live financial exchanges and can place real orders and move real funds. It is provided "AS IS", WITHOUT WARRANTY OF ANY KIND, express or implied, including but not limited to warranties of merchantability, fitness for a particular purpose, accuracy, or non-infringement. The authors and contributors assume no liability and disclaim all responsibility for any financial loss, data loss, trading loss, missed trades, erroneous orders, or other damages of any kind arising from the use, misuse, or inability to use this software, whether on testnet or mainnet. By using this code, you acknowledge and accept that you do so entirely at your own risk, and that you are solely responsible for reviewing, testing, and validating its behavior before relying on it with any funds.

Zorro broker plugin (C/C++ DLL) for trading Hyperliquid perpetuals and spot.

The plugin is written in Rust and compiled as a `cdylib` exposing the plain C
ABI that [Zorro](https://zorro-project.com/manual/toc.php) expects from a
broker plugin (`BrokerOpen`, `BrokerLogin`, `BrokerAsset`, ...). It drives
Hyperliquid's REST/WebSocket API via the official
[hyperliquid-rust-sdk](https://github.com/hyperliquid-dex/hyperliquid-rust-sdk),
bridging Zorro's synchronous, single-threaded calls to that SDK's async
(Tokio-based) API. Initial scope is Hyperliquid **spot** trading; perpetuals
(leverage, margin, funding) follow in a later phase.

## Architecture

```
Zorro64.exe
   |  synchronous C ABI calls: BrokerOpen / BrokerLogin / BrokerTime /
   |  BrokerAsset / BrokerHistory2 / BrokerCommand / BrokerBuy2 / BrokerTrade / ...
   |  (there is no BrokerSell2 -- a negative Amount to BrokerBuy2 sells/closes)
   v
liquidzorro.dll  (Rust cdylib, in Zorro's Plugin64\ folder)
   +-- ffi      -- extern "C" exports, verified against a real trading.h/Simulation.cpp
   +-- runtime  -- single Tokio runtime, owned for the DLL's lifetime
   +-- bridge   -- sync -> async: each FFI call does a short runtime.block_on(...)
   |               over a REST request today; streaming (WS) caching is a later
   |               optimization once polling performance needs it
   +-- hyperliquid-rust-sdk (path dependency) -- InfoClient + ExchangeClient
   +-- assets   -- perp or spot, and each asset's lot, price step and rounding
   +-- state    -- logged-in clients + open-trade bookkeeping + Zorro's callbacks
```

## Source layout

| File | Role |
| --- | --- |
| `Cargo.toml` | Declares the crate as a `cdylib`; depends on `hyperliquid_rust_sdk` (path dependency on the sibling SDK checkout), `alloy` (for `PrivateKeySigner`), and `tokio`. |
| `src/lib.rs` | Crate root; wires up the module tree and re-exports the FFI surface. |
| `src/ffi.rs` | The Zorro-facing C ABI exports: `BrokerOpen`, `BrokerLogin`, `BrokerTime`, `BrokerAsset`, `BrokerHistory2`, `BrokerAccount`, `BrokerBuy2`, `BrokerTrade`, and a stub `BrokerCommand`. Signatures verified against a real Zorro S 2026 install's `trading.h` and `Simulation.cpp` sample plugin. |
| `src/bridge/mod.rs` | Sync-to-async bridge: `login`/`asset_price`/`history`/`place_order`/`trade_status`/`account_balance`, each blocking on the Tokio runtime to drive the async SDK, plus the OLE-date <-> Unix-time conversions Zorro's `DATE` type needs. |
| `src/bridge/tests.rs` | `#[ignore]`d live smoke tests against Hyperliquid testnet, named by what they verify (see Local setup). |
| `src/state.rs` | Shared plugin state: the logged-in `InfoClient`/`ExchangeClient`/wallet address, open-trade bookkeeping (Zorro trade id -> Hyperliquid `oid`), and the `fpError`/`fpProgress` callback pointers captured in `BrokerOpen` (used to report messages back to Zorro instead of stdout). |
| `src/runtime.rs` | Owns the single lazily-started Tokio runtime used to drive the async SDK from Zorro's blocking calls. |
| `src/assets.rs` | Resolves a symbol to the perp or spot universe and derives its lot, price step (`PIP`) and price rounding from the exchange's size decimals. |
| `src/bridge/export.rs` | `EXPORT_ASSETS`: writes a Zorro asset list of every perp and spot pair from the exchange's own data. |
| `src/journal.rs` | The trade book on disk, so a restarted Zorro can go on managing its trades (see [Restarting Zorro](#restarting-zorro)). |
| `src/bridge/mock.rs` | Tests only: a pretend Hyperliquid API on `localhost:3001`, with orders, fills, positions and balances, so the order, account and restart paths run offline. |
| `src/bridge/mock_tests.rs`, `src/ffi_tests.rs` | Offline tests against that mock, of the bridge and of every export as Zorro calls it. |
| `tests/ffi_harness.rs` | Loads the compiled `liquidzorro.dll` dynamically and calls every export through its real C signature with real raw pointers and callback functions -- the only test that exercises the actual FFI boundary the way Zorro will, rather than calling our Rust functions directly. Network-free (runs with `cargo test`, no `--ignored` needed). |

Every exported function in `ffi.rs` is also wrapped in a panic guard: since an unwinding Rust panic crossing an `extern "C"` boundary is undefined behavior, any unexpected panic is caught and turned into an ordinary failure return (logged via the error callback) instead of risking a crash of Zorro's whole process.

## Local setup

### Hyperliquid account setup, step by step

This is the exact sequence that worked when setting this project up. It walks through creating a dedicated wallet, getting it recognized by Hyperliquid, and getting testnet funds into it -- the awkward part being that Hyperliquid's testnet faucet will not release funds to a wallet with no mainnet history, so a small real-money step is unavoidable.

1. **Generate a dedicated wallet/private key for this project.** Don't reuse a wallet you use elsewhere. A throwaway EVM key can be generated locally with `alloy`'s `PrivateKeySigner::random()` (see git history for the one-off helper script used here), or with any wallet tool you trust (e.g. create a brand-new account in MetaMask). You need the private key (`0x`-prefixed hex) and the address it corresponds to.
2. **Important mindset shift once you fund it:** the moment you send any real money to this wallet (step 3), it stops being a disposable throwaway secret and becomes a wallet holding real value. Treat the private key accordingly -- don't paste it somewhere it'll be logged or shared if you can avoid it, and if it ever is exposed, treat any funds in it as at risk.
3. **Send a small amount of real USDC to that wallet on Arbitrum One.** A few dollars is enough (this project used ~6 USDC). This is required before Hyperliquid's testnet faucet will cooperate -- see step 5.
4. **Deposit that USDC into Hyperliquid mainnet.** Go to `app.hyperliquid.xyz`, connect the wallet, and deposit the USDC from Arbitrum into Hyperliquid itself (minimum to deposit seems to be 5 USDC). This is real money on a real exchange -- small amount, but real.
5. **Go to the separate testnet app and connect the same wallet.** `app.hyperliquid-testnet.xyz` is a completely separate environment from mainnet -- connecting a wallet there doesn't touch mainnet funds or state. Hyperliquid's testnet faucet is anti-sybil gated: it checks for a real mainnet deposit history (step 4) before it will let a wallet claim test funds, which is why step 3-4 had to happen first.
6. **Claim the testnet faucet.** Once connected on the testnet app, find the "Faucet" option (under the account/portfolio menu, or on the root page if it's not visible from `/trade`) and claim it. This credits ~1000 testnet USDC -- play money with no real value, usable for as much order-placing/cancelling as you like without financial consequence.
7. **Keep the private key handy.** Inside Zorro, it goes in the Password field (see "Installing and running inside Zorro" below); for the Rust-level dev/test workflow below, set it as an environment variable instead (never commit it -- see `.gitignore`'s `.env` entry):
   ```powershell
   $env:HL_TESTNET_PRIVKEY = "0x..."
   ```

### Running the offline tests

`cargo test` runs the offline suite with no key and no network. Most of it trades against a pretend exchange the tests start on `localhost:3001` (`src/bridge/mock.rs`), so that port must be free. `cargo llvm-cov --lib` measures what the suite covers.

### Running the live smoke tests

With `HL_TESTNET_PRIVKEY` set (step 7 above), the `#[ignore]`d tests in `src/bridge/tests.rs` exercise the real testnet API:

```powershell
cargo test --lib -- --ignored --nocapture
```

`connects_and_reads_market_data` is read-only (spot_meta/all_mids/candles_snapshot) and never spends anything. `logout_then_login_reconnects` checks that logging out actually drops the session and the next login reconnects -- also read-only. `places_and_closes_a_spot_order` places and immediately closes an order sized just above Hyperliquid's $10 minimum notional, sweeping any partial-fill leftover afterward -- it does spend a little testnet USDC, but only slippage is lost (a few cents), since the round trip returns the rest. `flattens_leftover_balance` is a standalone cleanup if a prior run ever leaves a position open. All need a funded testnet wallet per the steps above.

### Running the Zorro tests unattended

`tests/zorro/zorrorun.py` builds the plugin, deploys it into Zorro, runs the checks given, and reads their results (Windows, Python 3.10+, no packages):

```powershell
python tests/zorro/zorrorun.py --deploy unit probe spot:27 perp:58
```

- **Stages**, run in order:
  - `unit` is `cargo test`;
  - `live:<test>` is one of the `#[ignore]`d live tests;
  - `probe` logs in through Zorro and prices one asset, with no orders;
  - `spot` and `perp` are the stress tests, and they trade on testnet;
  - `restart` runs `HyperliquidRestartTest` in two Zorro processes, one after the other: the first opens a trade and quits, and the second resumes it and closes it.

  `:<n>` is the number of checks that must pass. The exit code is 0 only if every stage passed.
- **Settings** come from `.env`: `HL_TESTNET_PRIVKEY`, and `ZORRO_DIR` for the Zorro folder. The key reaches Zorro only through its environment, and keys and addresses are blanked in the output.
- **Free Zorro ignores `-trade`,** so the runner does what you would: it opens Zorro on the script, selects Hyperliquid and Demo, checks that Login and Password are blank, and presses [Trade]. It stops Zorro at once if it sees a mainnet login.
- **Zorro must be closed first,** since it locks the DLL. `--close-zorro` closes it.

## Installing and running inside Zorro

> Verified against a live Zorro 3.1.1.2 session on the 32-bit `Zorro.exe` + Lite-C path: plugin load, login/logout/re-login, price and history reads, and a full buy / sell / sell round trip on Hyperliquid testnet. For the 64-bit path see [Known Issues](#known-issues).

1. **Build the release DLL**:
   ```powershell
   cargo build --release
   ```
   This produces `target\release\liquidzorro.dll`.
2. **Copy it into Zorro's plugin folder**, naming it after the broker (matching the convention every other broker plugin DLL in that folder follows, e.g. `Oanda.dll`, `Bittrex.dll`):
   ```powershell
   Copy-Item target\release\liquidzorro.dll "<ZorroFolder>\Plugin64\Hyperliquid.dll"
   ```
   Zorro64 loads plugins from `Plugin64\`; 32-bit `Zorro.exe` uses `Plugin\` and needs its own 32-bit build (`cargo build --release --target i686-pc-windows-msvc`).
3. **Launch Zorro.** It scans the plugin folder and lists what it finds -- ours appears as `Hyperliquid` in the **Broker** dropdown.
4. **Select "Hyperliquid".** User: blank. Password: your private key (`0x...`); copy-paste it into the Password field as-is, mind its exact length. Demo/Real toggle selects testnet/mainnet directly via `BrokerLogin` -- start with Demo. On Demo only, a blank Password uses `HL_TESTNET_PRIVKEY` from Zorro's environment instead, for unattended test runs; on Real a blank Password fails the login.
5. **Trigger login** (enter Trade or Test mode) and watch the message window -- that's where `BrokerLogin` reports success or failure.
6. **Copy the asset list.** Put `AssetsHyperliquid.csv` and `Accounts.csv` (both in `examples\`) into `History\`. They point the Hyperliquid accounts at the right asset list and login settings. For a list of every perp and spot pair on the network, have the plugin write one: see [Exporting the asset list](#exporting-the-asset-list).
7. **In `Zorro.ini`, set `AutoConfirm = 1`,** then restart Zorro. This stops Zorro prompting to close trades when you press `[Stop]`; the strategies close their own positions, so the prompt is never needed.

You can switch between Demo and Real, or paste a different key, and press `[Trade]` again without restarting Zorro -- the plugin reconnects on each login.

When the connection drops, Zorro logs out and back in by itself and goes on managing its open trades. The plugin keeps them across that re-login, so they can still be polled and closed; a login to another account or network drops them instead, and the log says how many.

### Demo strategy walkthrough

`examples/HyperliquidBuySellDemo.c` (32-bit Lite-C) / `HyperliquidBuySellDemo+.cpp` (64-bit, needs external compilation -- see its header) is a linear state machine, advancing one step per `run()` call (~once a minute, since `BarPeriod = 1`):

- **Setup:**
  - `set(NFA|OFF)` -- lifts Zorro's NFA trading restrictions.
  - `SaveMode = 0` -- starts each run from a clean slate.
  - `Hedge = 2` -- lets a sell stand on its own rather than being treated as a position reversal.
  - `!is(TRADEMODE)` -- restricts the script to `[Trade]`.
- **`Step == -1`:** reads the live Hyperliquid position via `GET_POSITION`. A real position resumes directly into selling; anything under `DUST_THRESHOLD_LOTS` is reported and left alone.
- **`Step == 0`:** waits for a live price, sizes `Lots` from `USD_AMOUNT`, `enterLong()`.
- **`Step == 1`:** waits for the fill, splits the total into `Lots1`/`Lots2`.
- **`Step == 2`/`3`:** sells each half through `sellViaShort()`, a helper around `enterShort()`. Hyperliquid spot has no shorting, so the plugin treats it as a plain sell. The plugin's own `BrokerBuy2` OK/FAILED line records what actually happened.
- **`Step == 4`:** re-reads `GET_POSITION` and sweeps anything above the dust threshold, covering partially filled sells.
- **`AMOUNT_SCALE`:** lots per coin, `1/LotAmount` of the current asset -- see [Lot size](#lot-size).

### Stress test strategy

`examples/HyperliquidStressTest.c` exercises much more of the plugin than the demo. Select it in Zorro and press `[Trade]`; it runs unattended for roughly 20 minutes, logging `PASS`/`FAIL` per check and a tally at the end.

What it covers:

- Account balance, and pricing two different assets.
- 50 bars of candle history, checked for coherence.
- Two market round trips, each selling the position back in three uneven parts.
- A resting limit order placed below market, then cancelled.
- An order under the exchange's $10 minimum, to confirm it is refused cleanly.

It trades PURR/USDC, the testnet spot pair that trades nearly every minute, and holds at most ~$75 at once. PURR trades only in whole coins, and a spot buy pays its fee in the coin, so a buy lands a fraction of a coin short. Closing the trade sells the whole coins it bought, making up the shortfall from PURR the account already holds, so a run costs only spread and fees, a dollar or two. On an account with no PURR the sliver cannot be sold and is written off with the trade, about $5 a cycle. Edit `MIN_BALANCE` (default 750) to set the floor it refuses to trade below, and `CYCLES` to change how many round trips it makes.

`examples/HyperliquidPerpStressTest.c` does the same for perpetuals on ETH, plus a whole-coin perp (kPEPE): leverage, a long and a real short, stops, limit, post-only and modified orders, a TWAP, the dead-man's switch and a refused `LotAmount` mismatch. It runs at 1x with about $15 open at a time.

## Writing a strategy for Hyperliquid

The rules below are what a script needs beyond ordinary Zorro. The example scripts follow all of them.

### Lot size

Zorro passes order sizes as a 32-bit count of lots, so one lot has to be a fraction of a coin for fine sizes and large enough that a cheap coin's order still fits. The plugin uses:

| Asset | One lot | `LotAmount` in the asset list |
|---|---|---|
| traded in fractions of a coin (BTC, ETH, HYPE, FTEST, ...) | 0.00001 coin | `0.00001` |
| traded only in whole coins -- exchange size decimals 0 (kPEPE, PURR, most coins under a cent) | 1 coin | `1` |

- **Size orders from `LotAmount`, never from a constant:** `Lots = ceil(Usd/priceClose()/LotAmount);`. The example scripts define `AMOUNT_SCALE` as `1./LotAmount` for this.
- **Positions and fills are in the same lots:** `GET_POSITION` and Zorro's `TradeLots` count lots of the asset, so divide by `AMOUNT_SCALE` for coins.
- **A wrong `LotAmount` is refused, not traded:** Zorro sends `LotAmount` before every order, and the plugin refuses an entry whose value does not match its own lot. The log names the right value, e.g. `set LotAmount 1 in the asset list`. Closes go ahead, since they are sized from the trade. An [exported asset list](#exporting-the-asset-list) has the right value for every asset, and the plugin also reports it to Zorro through `BrokerAsset`.
- **With 0.00001 a single order holds at most about 21,000 coins** -- ample for coins traded in fractions, which are priced well above a cent.

### Prices

- **`PIP` is the exchange's finest price step:** 10^-(6 - size decimals) for perps, 10^-(8 - size decimals) for spot -- `0.01` for ETH, `0.1` for BTC, `0.000001` for kPEPE, `0.00000001` for PURR/USDC. `PIPCost` is `PIP` times `LotAmount`. The plugin reports both to Zorro, which rounds the limit prices it sends to the `PIP`; the example asset list carries the same values.
- **Prices are rounded to what Hyperliquid accepts:** at most 5 significant figures, or any whole number. A limit price is rounded away from the book (a buy down, a sell up), so rounding never makes a post-only order cross and be refused; a market order's price is rounded toward the book, so it still trades. Above 10,000 prices round to whole numbers, so a BTC limit keeps its dollars.

### Spot and perpetuals

- **Perps close normally:** `exitLong`/`exitShort` close a position; the plugin sends them reduce-only, so an oversized close flattens instead of flipping. Shorts are real.
- **Spot has no shorting:** a sell only reduces what you hold. The spot examples set `Hedge = 2` and sell through `enterShort` so the sale stands on its own.
- **Spot buys pay their fee in the coin bought:** the trade is held net of it, and the last fraction of a size step cannot be sold (see Known Issues).
- **Symbols:** perps by coin name (`ETH`), spot by pair (`PURR/USDC`) or `@<index>`, mapped in the asset list's `Symbol` column.

### Orders

- **`SET_ORDERTYPE`:** `0` and `1` immediate-or-cancel, `2` GTC, `4` post-only GTC (plugin-specific). A market order (no `OrderLimit`) is always immediate-or-cancel.
- **A resting limit order** needs `OrderLimit` and GTC; Zorro then polls it until it fills or is cancelled. Orders under the exchange's $10 minimum are refused.
- **A TWAP entry** must be sent with `setf(TradeMode, TR_GTC)`, or Zorro never sees its slices fill.
- **Stops:** a `Stop` on an entry is placed on the exchange as a stop-market order, so it holds if Zorro stops.

### Plugin commands

| Command | Code | Parameter | Returns |
|---|---|---|---|
| `SET_SYMBOL` | 132 | asset symbol | 1 |
| `SET_LEVERAGE` | 140 | leverage, cross margin | the leverage, 0 if refused. Right after `SET_SYMBOL` it is set on that asset at once; otherwise on the asset of the next order |
| `GET_POSITION` | 53 | asset symbol | signed position in lots, read from the exchange |
| `SET_ORDERTYPE` | 157 | see above | the type |
| `DO_CANCEL` | 301 | trade id; `0` cancels every open order of the account, except the stops of open trades | 1 if cancelled; for `0`, the number cancelled |
| `DO_MODIFY` | 2001 | `var[3]`: trade id, new limit, new lots (0 keeps the size) | 1 if the order rests at the new price, 0 if refused -- always for a move through the book |
| `SET_TWAP` | 2002 | minutes, 5-1440; 0 off | the minutes, -1 if out of range |
| `SET_DEADMAN` | 2003 | seconds, 30-86400; 0 off | the seconds, -1 if refused |
| `EXPORT_ASSETS` | 4001 | file name, relative to Zorro's folder | the number of assets written, 0 on failure |

### Restarting Zorro

Zorro saves its open trades in `Data\<script>.trd` and resumes them when the script is started again. The plugin keeps its own record of the trades the same way, in `Data\Hyperliquid_<network>_<address>.trades.json`, one file per account and network, rewritten after every change. The first login of a new Zorro reads it back, so the resumed trades can be polled, closed and cancelled by the same ids as before.

At that login the plugin checks the trades against the exchange, which kept trading while Zorro was down:

- **A stop that fired** closes its trade, and Zorro books the trade as closed at its next poll.
- **A stop that was cancelled** is dropped from its trade, which stays open.
- **A perp trade whose position is now flat** was closed by hand, and is retired too, but only when every open trade of that coin is on the same side, since a long and a short of one coin net to flat while both are open.

Deleting the file, or logging in to another account or network first, loses this record; the positions stay on the exchange.

### Exporting the asset list

`brokerCommand(4001, "History\\AssetsHyperliquidAll.csv");` after login writes an asset list in Zorro's own format, built from the exchange's data for the network logged in to (Demo: testnet, Real: mainnet). To use it, name it in `Accounts.csv` or with `assetList`. Each row is:

- **Every perp and spot pair with a price:** perps as `ETH-PERP` with symbol `ETH`, spot pairs by their tokens, e.g. `HYPE/USDC` with symbol `@1035`. A name Zorro cannot take -- over 15 characters, blanks, or already used -- becomes `PERP_<index>` or `SPOT_<index>`.
- **`PIP`, `PIPCost` and `LotAmount`** as the plugin trades the asset, so no entry is refused for a wrong lot.
- **`MarginCost` of -100, i.e. 1x:** Zorro derives the leverage it sends (`SET_LEVERAGE`) from it. For leverage, set it per asset, e.g. -20 for 5x.
- **`RollLong`/`RollShort`:** a perp's funding at the current rate, per lot per day; 0 for spot.
- **`Commission`:** the account's taker rate, both ways, as a negative percent of the trade value.
- **`Price`, `Spread`, funding:** a snapshot at the time of the export, for backtests; live trading reads them from the exchange.

### Settings

- `set(NFA|OFF)` -- lifts Zorro's NFA restrictions; Hyperliquid has none.
- `SaveMode` -- the stress tests set `0` to start each run from a clean slate. Leave the default to have Zorro resume its open trades after a restart (see [Restarting Zorro](#restarting-zorro)).
- `BarMode = 0; StartWeek = 10000; EndWeek = 72359;` -- crypto trades through the weekend, which Zorro otherwise treats as market closed.
- 32-bit `Zorro.exe` with Lite-C (see Known Issues for 64-bit).

## Support

If this project is useful to you, donations are welcome and entirely optional.

```
0xAe6AC0ebC924F8d0E09507aa834b3E23410b4702
```

Accepts **ETH or USDC** on **Ethereum, Arbitrum, Base and Optimism**. Please don't send BTC, SOL, NFTs, or tokens on non-EVM chains -- they can't be recovered.

Donations are voluntary gifts. They buy no warranty, no support obligation, no priority on issues, and no influence over the roadmap; the disclaimer at the top of this README and the licence terms apply unchanged. Nothing here is an investment, and no return of any kind is offered or implied.

This address only ever changes in a signed commit -- before sending, check that the commit which last touched it shows as **Verified** on GitHub. The project will never ask you for funds or for a private key through issues, pull requests, or direct messages.

## Known Issues

- **Spot leftovers under one size step are lost:** a Hyperliquid spot buy pays its fee in the coin bought, so closing the trade always leaves a fraction of one size step that no order can sell. The plugin closes the trade anyway and books that fraction as a loss, because Hyperliquid sweeps such balances from the wallet -- on testnet within minutes, with nothing returned. On fine-stepped pairs this is a fraction of a cent; on PURR/USDC, which trades in whole coins, it is up to one coin (~$4.50) per trade. If the account already holds some of the coin, the close sells the whole step anyway and the shortfall comes out of those coins, so nothing is lost.
- **The spot stress test needs $825 on the testnet account:** it refuses to start below its $750 floor plus the $75 it trades. The perp test needs $780. Fees and spot slivers wear the balance down a little each run; top it up from the testnet faucet.
- **`HL_TESTNET_PRIVKEY` works on testnet only:** a blank Password falls back to it on Demo, but on Real the login fails with `mainnet needs the key in the Password field`. This keeps a run started with the key in its environment, and the account left on Real, from trading real funds.
- **A trade closed by hand while Zorro was down is only noticed on perps:** at the next start the plugin retires a trade whose stop fired, or a perp trade whose position is flat. A spot trade sold by hand, or a perp position only partly closed, is still reported at its old size until Zorro closes it. See [Restarting Zorro](#restarting-zorro).
- **64-bit Zorro needs Zorro S:** Zorro64 has no Lite-C compiler and runs only C++ strategies, and without a Zorro S licence it refuses to start them ("Error 063: C++ direct start requires Zorro S"), even precompiled. The plugin itself loads there and appears in the Broker dropdown. Without Zorro S, use the 32-bit `Zorro.exe` with Lite-C, which is verified end to end.
- **TWAP entries (`SET_TWAP`) must be sent as GTC:** wrap the entry in `setf(TradeMode, TR_GTC)` ... `resf(TradeMode, TR_GTC)`. A TWAP starts with nothing filled, and Zorro only keeps polling a GTC order; sent any other way it would book 0 lots and never see the slices, so the plugin refuses it. TWAPs are perps only, at least $100, 5-1440 minutes, and carry no stop. A TWAP keeps slicing on the exchange if Zorro stops or crashes.
- **Dead-man's switch (`SET_DEADMAN`) needs $1,000,000 of lifetime volume:** Hyperliquid refuses a scheduled cancel from any account that has traded less, so on most accounts, testnet included, the command returns -1 and logs the exchange's reason. It has only been tested up to that refusal. When it fires it cancels open orders, including the plugin's exchange-side stops, but leaves positions open; Hyperliquid allows 10 firings a day. Whether it also stops a running TWAP is not yet known.
- **`DO_MODIFY` cannot move an order through the book:** Hyperliquid places the modified order as post-only whatever it was, and cancels the original before refusing a replacement that would trade at once. The plugin therefore refuses such a move itself (returns 0, logged) and the order keeps resting; to trade at once, cancel it and send a market order.
- **`LotAmount` depends on the asset:** `0.00001` for assets traded in fractions of a coin, `1` for those traded only in whole coins (PURR/USDC, kPEPE and most coins under a cent). A hand-written asset list with the old `0.00001` for a whole-coin asset gets its entries refused, with the right value in the log; an [exported list](#exporting-the-asset-list) has the right value for every asset. See [Lot size](#lot-size).
- **An exported asset list's spread is rough:** a perp's is the exchange's impact spread, what an order of its impact size pays to cross the book, which is wider than the best bid and ask -- several tenths of a percent on testnet. Spot pairs get no spread. Backtests on the list are pessimistic on perps and optimistic on spot; live trading reads the real spread from the book. HIP-3 perps are not exported.
- **A close fee can arrive late:** Hyperliquid's fills feed indexes a fill a moment after the order reports it. The plugin waits up to about 2 seconds for a close's fee; on a partial close one still missing is added on a later poll, but a trade closed in full is booked without it and the log says so (`the fee of close order ... is not indexed yet`).
- **A quiet market's history is filled with flat bars:** Hyperliquid has no candle for a minute without trades, and Zorro's bars follow every asset loaded, so one quiet pair used to end the lookback where it stopped trading. The plugin now gives every such minute a bar at the last close with zero volume, up to the last closed bar, and starts a window with no trades from the last close before it. Those bars show no movement, so an indicator on a pair that rarely trades sees a flat line. Long quiet stretches are still logged (`history(...): out of date`, `... min of bars missing`, `no bars in the window`, each with `filled with flat bars at the last close`). A pair with no trade in the 5000 bars before the window gets no bars.
- **`SET_LEVERAGE` with no `SET_SYMBOL` right before it waits for the next order:** Zorro sends `SET_LEVERAGE` by itself before every order, without naming the asset, so the plugin holds it and sets it on the asset of the next order (an entry is not placed if that leverage is refused; a close goes ahead). Right after a `SET_SYMBOL` it is set on that asset at once, and the `SET_SYMBOL` is used up. Until the next order, `BrokerAsset` still reports margin at the old leverage.
