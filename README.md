# liquidzorro

> **Disclaimer.** This software is pre-release, experimental ("beta") software provided for testing and development purposes. It interacts with live financial exchanges and can place real orders and move real funds. It is provided "AS IS", WITHOUT WARRANTY OF ANY KIND, express or implied, including but not limited to warranties of merchantability, fitness for a particular purpose, accuracy, or non-infringement. The authors and contributors assume no liability and disclaim all responsibility for any financial loss, data loss, trading loss, missed trades, erroneous orders, or other damages of any kind arising from the use, misuse, or inability to use this software, whether on testnet or mainnet. By using this code, you acknowledge and accept that you do so entirely at your own risk, and that you are solely responsible for reviewing, testing, and validating its behavior before relying on it with any funds.

A [Zorro](https://zorro-project.com/manual/toc.php) broker plugin for trading Hyperliquid perpetuals and spot, on testnet or mainnet.

- **API wallets**, so the key Zorro holds cannot withdraw.
- **Perps and spot** from one plugin and one asset list, with real shorts, leverage (cross margin) and funding.
- **Market, limit, post-only and TWAP orders**, stop-losses and take-profits held on the exchange, and moving or cancelling resting orders.
- **Live prices** from Hyperliquid's WebSocket feed, and minute history for Zorro's lookback.
- **Trades that survive** a dropped connection and a restart of Zorro.
- **An asset list** for every perp and spot pair, written by the plugin from the exchange's own data.

It is written in Rust on the official [hyperliquid-rust-sdk](https://github.com/hyperliquid-dex/hyperliquid-rust-sdk). How it is built and tested is in [src/README.md](src/README.md).

## Installing

### 1. A Hyperliquid account

This is the exact sequence that worked when setting this project up. It walks through creating a dedicated wallet, getting it recognized by Hyperliquid, and getting testnet funds into it -- the awkward part being that Hyperliquid's testnet faucet will not release funds to a wallet with no mainnet history, so a small real-money step is unavoidable.

1. **Generate a dedicated wallet/private key for this project.** Don't reuse a wallet you use elsewhere. Create one with any wallet tool you trust, e.g. a brand-new account in MetaMask. You need the private key (`0x`-prefixed hex) and the address it corresponds to.
2. **Important mindset shift once you fund it:** the moment you send any real money to this wallet (step 3), it stops being a disposable throwaway secret and becomes a wallet holding real value. Treat the private key accordingly -- don't paste it somewhere it'll be logged or shared if you can avoid it, and if it ever is exposed, treat any funds in it as at risk.
3. **Send a small amount of real USDC to that wallet on Arbitrum One.** A few dollars is enough (this project used ~6 USDC). This is required before Hyperliquid's testnet faucet will cooperate -- see step 5.
4. **Deposit that USDC into Hyperliquid mainnet.** Go to `app.hyperliquid.xyz`, connect the wallet, and deposit the USDC from Arbitrum into Hyperliquid itself (minimum to deposit seems to be 5 USDC). This is real money on a real exchange -- small amount, but real.
5. **Go to the separate testnet app and connect the same wallet.** `app.hyperliquid-testnet.xyz` is a completely separate environment from mainnet -- connecting a wallet there doesn't touch mainnet funds or state. Hyperliquid's testnet faucet is anti-sybil gated: it checks for a real mainnet deposit history (step 4) before it will let a wallet claim test funds, which is why step 3-4 had to happen first.
6. **Claim the testnet faucet.** Once connected on the testnet app, find the "Faucet" option (under the account/portfolio menu, or on the root page if it's not visible from `/trade`) and claim it. This credits ~1000 testnet USDC -- play money with no real value, usable for as much order-placing/cancelling as you like without financial consequence.
7. **Keep the private key handy.** It goes in Zorro's Password field.

### 2. The plugin

A prebuilt plugin is attached to each [release](https://github.com/aikrycode/liquidzorro/releases): unzip it into Zorro's folder, which puts `Hyperliquid.dll` into `Plugin\` and `Plugin64\` and the asset list and examples into `History\` and `Strategy\`, then go on at step 4. To build it yourself instead:

1. **Build it** (Rust toolchain; the SDK checked out beside this repo):
   ```powershell
   cargo build --release --target i686-pc-windows-msvc
   ```
   For 64-bit Zorro, `cargo build --release` instead (see [Known Issues](#known-issues)).
2. **Copy it into Zorro** as `Hyperliquid.dll`: `target\i686-pc-windows-msvc\release\liquidzorro.dll` into `Plugin\`, or the 64-bit `target\release\liquidzorro.dll` into `Plugin64\`.
3. **Copy the asset list.** Put `AssetsHyperliquid.csv` and `Accounts.csv` from `examples\` into `History\`. For every perp and spot pair on the network, have the plugin write a list: see [Exporting the asset list](#exporting-the-asset-list).
4. **In `Zorro.ini`, set `AutoConfirm = 1` and `Security = 1`,** then restart Zorro. The first stops Zorro prompting to close trades when you press `[Stop]`; the second stops it storing your private key and sending it again when the Password field is blank (see [Known Issues](#known-issues)).

### 3. Logging in

Select **Hyperliquid** in Zorro's Broker list. Leave User blank and paste the private key (`0x...`) into Password. **Demo** trades on testnet, **Real** on mainnet: start with Demo. Press `[Trade]` and watch the message window for the login.

**With an API wallet** (recommended for real funds): approve one on Hyperliquid under *API*, put your account's address (`0x...`) in User and the API wallet's private key in Password. The plugin checks at login that the key is an API wallet of that account, then trades and reads the account as if with its own key. An API wallet cannot withdraw, so a leaked key cannot take the funds out.

**With a sub-account** (to keep one strategy's positions apart from another's on the same coin): create one on Hyperliquid under *Sub-Accounts* and move funds to it there, then put the sub-account's address in User and the main account's key, or one of its API wallets' keys, in Password. The plugin checks at login that the sub-account belongs to that account, reads its balance, positions and orders, and sends every order for it.

You can switch between Demo and Real, or paste another key, and press `[Trade]` again without restarting Zorro. When the connection drops, Zorro logs out and back in by itself, and the plugin keeps its open trades across that.

> Verified end to end on the 32-bit `Zorro.exe` with Lite-C, on testnet.

## The example strategies

### Buy/sell demo

`examples/HyperliquidBuySellDemo.c` (32-bit Lite-C; `HyperliquidBuySellDemo+.cpp` for 64-bit) buys a small amount of spot, sells it back in two parts and sweeps what is left, one step a minute. It shows the spot pattern: sizing from `LotAmount`, selling through `enterShort` with `Hedge = 2`, and reading the real position with `GET_POSITION`. Its comments explain each step.

### Stress tests

`examples/HyperliquidStressTest.c` exercises much more of the plugin than the demo. Select it in Zorro and press `[Trade]`; it runs unattended for roughly 20 minutes, logging `PASS`/`FAIL` per check and a tally at the end.

What it covers:

- Account balance, and pricing two different assets.
- 50 bars of candle history, checked for coherence.
- Two market round trips, each selling the position back in three uneven parts.
- A resting limit order placed below market, then cancelled.
- An order under the exchange's $10 minimum, to confirm it is refused cleanly.

It trades PURR/USDC, the testnet spot pair that trades nearly every minute, and holds at most ~$75 at once. PURR trades only in whole coins, and a spot buy pays its fee in the coin, so a buy lands a fraction of a coin short. Closing the trade sells the whole coins it bought, making up the shortfall from PURR the account already holds, so a run costs only spread and fees, a dollar or two. On an account with no PURR the sliver cannot be sold and is written off with the trade, about $5 a cycle. Edit `MIN_BALANCE` (default 600) to set the floor it refuses to trade below, and `CYCLES` to change how many round trips it makes.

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
- **Stops:** a `Stop` on an entry is placed on the exchange as a stop-market order, so it holds if Zorro stops. A resting limit entry gets it once it fills.
- **Take-profits:** `var TP[1]; TP[0] = 50; brokerCommand(2004, TP);` before an entry places a take-profit 50 price units past its fill, on the exchange, beside any stop. It is for that entry only. When a stop or take-profit fires, Zorro learns at its next poll, within about 5 seconds, and books the trade closed at the exit's price; the other exit order is cancelled.
- **Why an order failed:** `char Reason[256]; brokerCommand(2005, Reason);` copies the exchange's reason for the last order that failed, e.g. `Order must have minimum value of $10`.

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
| `SET_TAKEPROFIT` | 2004 | `var[1]`: distance from the fill in price units; 0 off | the distance, -1 if refused. Next entry only |
| `GET_LAST_ERROR` | 2005 | `char[256]` buffer | the length of the reason copied, 0 if no order has failed |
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

## Known Issues

- **Spot leftovers under one size step are lost:** a Hyperliquid spot buy pays its fee in the coin bought, so closing the trade always leaves a fraction of one size step that no order can sell. The plugin closes the trade anyway and books that fraction as a loss, because Hyperliquid sweeps such balances from the wallet -- on testnet within minutes, with nothing returned. On fine-stepped pairs this is a fraction of a cent; on PURR/USDC, which trades in whole coins, it is up to one coin (~$4.50) per trade. If the account already holds some of the coin, the close sells the whole step anyway and the shortfall comes out of those coins, so nothing is lost.
- **The stress tests need $675 (spot) and $630 (perp) on the testnet account:** each refuses to start below its $600 floor plus what it trades. A run costs a dollar or two in fees and spread, and the testnet faucet would not pay out a second time to this account, so the floor sits well under its 1,000 USDC.
- **A market order fails when the book is far from the oracle:** Hyperliquid refuses a perp order priced too far from the asset's oracle price. A market order is sent 5% past the best price; when that is refused it is sent again at 1%, then at the best price itself. If the whole book sits outside the band, which happens on thin testnet markets (kPEPE's book has sat about 12% under its oracle), the order fails with the reason, and a position stays open until the book comes back. The perp stress test's whole-coin section fails then, and its kPEPE position is left for `flattens_leftover_perps`.
- **A resting entry gets its stop and take-profit once it has filled completely:** until then it has neither, so the part of it that filled is unprotected, and so is a partial fill whose rest is cancelled. Stops and take-profits have been tested on perps only.
- **One known advisory in a dependency is accepted:** `crypto-bigint` 0.5 (RUSTSEC-2026-0387, timing variability in constant-time operations) comes in through Alloy's signing code, and only an Alloy release can replace it. The plugin signs with a key on your own machine. CI's dependency audit skips this advisory alone ([.cargo/audit.toml](.cargo/audit.toml)); any other fails the build.
- **An API wallet's expiry is not checked at login:** the login confirms the key is an API wallet of the account, but Hyperliquid does not report when it expires. Once it has, every order is refused with the exchange's reason; approve a new wallet and paste its key.
- **Zorro remembers the Password:** with `Security = 0` in `Zorro.ini`, Zorro's default, it stores the key from the last login and sends it even when the Password field is empty. The plugin then uses that key, not `HL_TESTNET_PRIVKEY`, and on Real it trades whichever account that key belongs to. Set `Security = 1` so Zorro stores no password. The message window says what arrived: `logging in (testnet)... User blank, Password set`.
- **`Security = 1` does not clear a password Zorro already stored:** Zorro keeps one per Login and still sends it for that Login. Log in once with that Login and an empty Password, or use another Login (as with an API wallet), until the login line shows `Password blank`.
- **`HL_TESTNET_PRIVKEY` works on testnet only:** a blank Password falls back to it on Demo, but on Real the login fails with `mainnet needs the key in the Password field`. This keeps a run started with the key in its environment, and the account left on Real, from trading real funds.
- **A trade closed by hand while Zorro was down is only noticed on perps:** at the next start the plugin retires a trade whose stop fired, or a perp trade whose position is flat. A spot trade sold by hand, or a perp position only partly closed, is still reported at its old size until Zorro closes it. See [Restarting Zorro](#restarting-zorro).
- **64-bit Zorro needs Zorro S:** Zorro64 has no Lite-C compiler and runs only C++ strategies, and without a Zorro S licence it refuses to start them ("Error 063: C++ direct start requires Zorro S"), even precompiled. The plugin itself loads there and appears in the Broker dropdown. Without Zorro S, use the 32-bit `Zorro.exe` with Lite-C, which is verified end to end.
- **TWAP entries (`SET_TWAP`) must be sent as GTC:** wrap the entry in `setf(TradeMode, TR_GTC)` ... `resf(TradeMode, TR_GTC)`. A TWAP starts with nothing filled, and Zorro only keeps polling a GTC order; sent any other way it would book 0 lots and never see the slices, so the plugin refuses it. TWAPs are perps only, at least $100, 5-1440 minutes, and carry no stop. A TWAP keeps slicing on the exchange if Zorro stops or crashes.
- **Dead-man's switch (`SET_DEADMAN`) needs $1,000,000 of lifetime volume:** Hyperliquid refuses a scheduled cancel from any account that has traded less, so on most accounts, testnet included, the command returns -1 and logs the exchange's reason. It has only been tested up to that refusal. When it fires it cancels open orders, including the plugin's exchange-side stops, but leaves positions open; Hyperliquid allows 10 firings a day. Whether it also stops a running TWAP is not yet known.
- **`DO_MODIFY` cannot move an order through the book:** Hyperliquid places the modified order as post-only whatever it was, and cancels the original before refusing a replacement that would trade at once. The plugin therefore refuses such a move itself (returns 0, logged) and the order keeps resting; to trade at once, cancel it and send a market order.
- **`LotAmount` depends on the asset:** `0.00001` for assets traded in fractions of a coin, `1` for those traded only in whole coins (PURR/USDC, kPEPE and most coins under a cent). A hand-written asset list with the old `0.00001` for a whole-coin asset gets its entries refused, with the right value in the log; an [exported list](#exporting-the-asset-list) has the right value for every asset. See [Lot size](#lot-size).
- **An exported asset list's spread is rough:** a perp's is the exchange's impact spread, what an order of its impact size pays to cross the book, which is wider than the best bid and ask -- several tenths of a percent on testnet. Spot pairs get no spread. Backtests on the list are pessimistic on perps and optimistic on spot; live trading reads the real spread from the book. HIP-3 perps are not exported.
- **A close fee can arrive late:** Hyperliquid's fills feed indexes a fill a moment after the order reports it. The plugin waits up to about 2 seconds for a close's fee; on a partial close one still missing is added on a later poll, but a trade closed in full is booked without it and the log says so (`the fee of close order ... is not indexed yet`).
- **A quiet market's history is filled with flat bars:** Hyperliquid has no candle for a minute without trades, so the plugin gives every such minute a bar at the last close with zero volume. Those bars show no movement, so an indicator on a pair that rarely trades sees a flat line. A pair with no trade in the 5000 bars before the window gets no bars.
- **`SET_LEVERAGE` with no `SET_SYMBOL` right before it waits for the next order:** Zorro sends `SET_LEVERAGE` by itself before every order, without naming the asset, so the plugin holds it and sets it on the asset of the next order (an entry is not placed if that leverage is refused; a close goes ahead). Right after a `SET_SYMBOL` it is set on that asset at once, and the `SET_SYMBOL` is used up. Until the next order, `BrokerAsset` still reports margin at the old leverage.

## Support

If this project is useful to you, donations are welcome and entirely optional.

```
0xAe6AC0ebC924F8d0E09507aa834b3E23410b4702
```

Accepts **ETH or USDC** on **Ethereum, Arbitrum, Base and Optimism**. Please don't send BTC, SOL, NFTs, or tokens on non-EVM chains -- they can't be recovered.

Donations are voluntary gifts. They buy no warranty, no support obligation, no priority on issues, and no influence over the roadmap; the disclaimer at the top of this README and the licence terms apply unchanged. Nothing here is an investment, and no return of any kind is offered or implied.

This address only ever changes in a signed commit -- before sending, check that the commit which last touched it shows as **Verified** on GitHub. The project will never ask you for funds or for a private key through issues, pull requests, or direct messages.
