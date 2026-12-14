# Changelog

## 0.3.1 — 2026-12-14

### Log
- **A missing price says why, and that trading stopped:** when `BrokerAsset` gets no price, the log says once, as a `!!` alert, that trading the asset has stopped and why (no price listed, feed and price request down, not logged in), again only if the reason changes, and once that trading resumes when the price comes back.

## 0.3.0 — 2026-12-13

Trading a sub-account, so two strategies on one coin keep their positions apart. Tested on the plugin's mock exchange; not yet run against a real testnet sub-account.

### Trading
- **Sub-accounts:** the sub-account's address in User and the main account's key (or one of its API wallets') in Password; orders go to the sub-account, whose positions stay apart from the main account's.

## 0.2.0 — 2026-12-09

The first release with prebuilt plugins. Perpetuals and spot on Hyperliquid, tested end to end on testnet through 32-bit Zorro with Lite-C. Not yet run against mainnet: see the Known Issues in the README.

### Trading
- **Perpetuals** next to spot, from one plugin and one asset list: real shorts, leverage (cross margin) and funding.
- **Stop-losses and take-profits held on the exchange** (`Stop`, `SET_TAKEPROFIT`), also for resting limit entries once they fill. A stop or take-profit that fires is reported to Zorro at its next poll, at the exit's price and profit.
- **API wallets:** the account's address in User and an API wallet's key in Password; the key cannot withdraw.
- **Market orders refused near the oracle** are sent again closer to the book, with a plain reason if the whole book is outside the band.
- **Cancel everything** with `DO_CANCEL(0)`, keeping the stops and take-profits of open trades.
- **The last order's error** for scripts (`GET_LAST_ERROR`).
- **Whole-coin assets** (kPEPE, PURR) counted in lots of one coin; a wrong `LotAmount` is refused with the right value.

### Reliability
- **Trades survive a restart of Zorro:** the plugin keeps its trade book on disk and checks it against the exchange at the next login (fired stops and take-profits, positions closed by hand, cancelled entries).
- **Trades survive a dropped connection** and Zorro's own re-login.
- **Prices from the live feed**, with polling as the fallback; quiet markets get flat bars instead of gaps.
- **Fees booked once indexed** instead of as zero; prices rounded to the exchange's real step.
- **Fewer requests:** one open-orders read covers every trade's exit check.

### Assets
- **`EXPORT_ASSETS`** writes a Zorro asset list of every perp and spot pair from the exchange's own data.

### Safety
- `HL_TESTNET_PRIVKEY` works on testnet only.
- The login line says whether User and Password arrived, so a password Zorro stored is visible (`Security = 1` in `Zorro.ini` stops it storing one).

### Development
- Offline test suite against a pretend exchange, about 89% line coverage; live tests on testnet; an unattended Zorro test runner.
- CI: tests, both DLLs, CodeQL and `cargo audit` on every push; a `v*` tag publishes a release once all pass.

## 0.1.0 — 2026-11 (`v0.1.0-spot-baseline`)

Spot trading on Hyperliquid: login, prices, history, market and limit orders, cancellation, account and positions.
