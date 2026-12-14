//! Zorro broker-plugin C ABI exports, verified against a real `trading.h`
//! and `Simulation.cpp` (Zorro S 2026).
//!
//! Every export is wrapped in `guard()`: a panic crossing the FFI boundary
//! is UB, so panics are caught and turned into a safe default return.

use std::ffi::{c_void, CStr};
use std::os::raw::{c_char, c_int};
use std::panic::{self, AssertUnwindSafe};

use crate::{bridge, state};

/// Zorro's `DATE`: OLE automation date, not defined in trading.h itself.
pub type Date = f64;

/// trading.h's `T6`. No `repr(packed)` needed -- natural alignment already
/// matches the lite-C side's `pack(4)` for this field set.
#[repr(C)]
#[derive(Debug)]
pub struct T6 {
    pub time: Date,
    pub f_high: f32,
    pub f_low: f32,
    pub f_open: f32,
    pub f_close: f32,
    pub f_val: f32,
    pub f_vol: f32,
}

const PLUGIN_NAME: &[u8] = b"Hyperliquid\0";
const PLUGIN_VERSION: c_int = 2;

/// trading.h's `NAY` sentinel ("no value"), used by `BrokerTrade`.
pub const NAY: i32 = -999_997;

/// Reads a Zorro `char*` as `&str`; `None` for null/invalid UTF-8.
unsafe fn read_cstr<'a>(ptr: *const c_char) -> Option<&'a str> {
    if ptr.is_null() {
        return None;
    }
    CStr::from_ptr(ptr).to_str().ok()
}

/// Catches a panic from `f` and returns `default` instead of unwinding.
fn guard<R>(label: &str, default: R, f: impl FnOnce() -> R) -> R {
    match panic::catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(_) => {
            state::log_message(&format!("liquidzorro: panic in {label}, returning a safe default"));
            default
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn BrokerOpen(
    name: *mut c_char,
    fp_error: *const c_void,
    fp_progress: *const c_void,
) -> c_int {
    guard("BrokerOpen", 0, || {
        if !name.is_null() {
            std::ptr::copy_nonoverlapping(PLUGIN_NAME.as_ptr(), name as *mut u8, PLUGIN_NAME.len());
        }
        let error_cb = (!fp_error.is_null())
            .then(|| std::mem::transmute::<*const c_void, state::ErrorFn>(fp_error));
        let progress_cb = (!fp_progress.is_null())
            .then(|| std::mem::transmute::<*const c_void, state::ProgressFn>(fp_progress));
        state::set_callbacks(error_cb, progress_cb);
        state::log_message(concat!(
            "Hyperliquid plugin loaded (liquidzorro ",
            env!("CARGO_PKG_VERSION"),
            ", build ",
            env!("LIQUIDZORRO_BUILD"),
            ")"
        ));
        PLUGIN_VERSION
    })
}

#[no_mangle]
pub unsafe extern "C" fn BrokerLogin(
    user: *mut c_char,
    pwd: *mut c_char,
    kind: *mut c_char,
    _accounts: *mut c_char,
) -> c_int {
    guard("BrokerLogin", 0, || {
        // NULL user = logout. Drop the session so the next login actually
        // reconnects instead of silently reusing these clients -- otherwise
        // switching Demo/Real or pasting a different key mid-session would
        // keep talking to the old one.
        if user.is_null() {
            crate::feed::stop();
            // A TWAP already running keeps slicing on the exchange; only
            // the switch for new entries is reset, so the next session
            // starts filling entries at once.
            bridge::set_twap_minutes(0);
            // Leaving on purpose: orders Zorro left resting are meant to
            // stay, so the dead-man's schedule is cleared, not left to fire.
            if let Err(e) = bridge::deadman_off() {
                state::log_message(&format!("Hyperliquid: dead-man's switch not cleared at logout: {e}"));
            }
            bridge::forget_deadman();
            // a SET_SYMBOL scope or held SET_LEVERAGE/SET_AMOUNT is this session's only
            state::take_symbol();
            state::take_leverage_request();
            state::take_lot_amount();
            state::clear();
            state::log_message("Hyperliquid: logged out");
            return 1;
        }
        // Password field = private key; Real/Demo toggle = mainnet/testnet.
        // User = the account's address when the key is its API wallet.
        let privkey = read_cstr(pwd);
        let account = read_cstr(user);
        let is_mainnet = matches!(read_cstr(kind), Some(k) if k.eq_ignore_ascii_case("real"));
        let base_url = if is_mainnet {
            hyperliquid_rust_sdk::BaseUrl::Mainnet
        } else {
            hyperliquid_rust_sdk::BaseUrl::Testnet // default: never land on mainnet by accident
        };
        // Whether each field arrived, never what it holds: a support log
        // can then tell a blank field from a wrong one.
        let given = |f: Option<&str>| if f.is_some_and(|v| !v.trim().is_empty()) { "set" } else { "blank" };
        state::log_message(&format!(
            "Hyperliquid: logging in ({})... User {}, Password {}",
            if is_mainnet { "mainnet" } else { "testnet" },
            given(account),
            given(privkey)
        ));
        match bridge::login_as(privkey, account, base_url) {
            Ok(address) => {
                state::log_message(&format!(
                    "Hyperliquid: login OK ({}), address={address}",
                    if is_mainnet { "mainnet" } else { "testnet" }
                ));
                1
            }
            Err(e) => {
                state::log_message(&format!("Hyperliquid: login FAILED: {e}"));
                0
            }
        }
    })
}

#[no_mangle]
pub unsafe extern "C" fn BrokerTime(p_time_gmt: *mut Date) -> c_int {
    guard("BrokerTime", 0, || {
        if state::get().is_none() {
            return 0;
        }
        bridge::renew_deadman();
        if !p_time_gmt.is_null() {
            let unix_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            *p_time_gmt = unix_ms as f64 / 86_400_000.0 + 25569.0;
        }
        2 // online
    })
}

#[no_mangle]
pub unsafe extern "C" fn BrokerAsset(
    asset: *mut c_char,
    p_price: *mut f64,
    p_spread: *mut f64,
    p_volume: *mut f64,
    p_pip: *mut f64,
    p_pip_cost: *mut f64,
    p_min_amount: *mut f64,
    p_margin_cost: *mut f64,
    p_roll_long: *mut f64,
    p_roll_short: *mut f64,
) -> c_int {
    guard("BrokerAsset", 0, || {
        let Some(symbol) = read_cstr(asset) else {
            state::log_message("BrokerAsset: invalid/missing asset name");
            return 0;
        };
        if state::get().is_none() {
            state::log_message(&format!("BrokerAsset({symbol}): not logged in"));
            return 0;
        }
        let (price, spread) = match bridge::quote_why(symbol) {
            Ok(q) => {
                if let Some(line) = bridge::price_line(symbol, Ok(())) {
                    state::log_message(&line);
                }
                q
            }
            Err(why) => {
                if let Some(line) = bridge::price_line(symbol, Err(&why)) {
                    state::log_message(&line);
                }
                return 0;
            }
        };
        let (lot, pip) = match bridge::lot_size(symbol).and_then(|lot| Ok((lot, bridge::pip(symbol)?))) {
            Ok(v) => v,
            Err(e) => {
                state::log_message(&format!("BrokerAsset({symbol}): {e}"));
                return 0;
            }
        };

        if !p_price.is_null() {
            *p_price = price;
        }
        if !p_spread.is_null() {
            *p_spread = spread;
        }
        // Placeholder until 24h volume is read from the asset contexts.
        if !p_volume.is_null() {
            *p_volume = 0.0;
        }
        if !p_pip.is_null() {
            // The exchange's finest price step. Zorro rounds the limit
            // prices it sends to the pip, so a pip of 1 sent a 2.7477 limit
            // out at 3.
            *p_pip = pip;
        }
        if !p_pip_cost.is_null() {
            // Value of one pip per lot. Zorro computes profit as
            // priceDiff * Lots * PipCost / Pip, so PipCost / Pip has to be
            // the lot size in coins. It also feeds Leverage = price /
            // MarginCost * PipCost / Pip, which Zorro sends straight back
            // via SET_LEVERAGE.
            *p_pip_cost = pip * lot;
        }
        if !p_min_amount.is_null() {
            // Zorro's LotAmount: coins in one lot. In live trading Zorro
            // takes it from here over the asset list, so a list with the
            // wrong value no longer gets entries refused.
            *p_min_amount = lot;
        }
        if !p_margin_cost.is_null() {
            // Margin required per lot. Spot is fully collateralized; a perp
            // needs price/leverage, so Zorro sizes leveraged positions right
            // instead of assuming they cost their full notional.
            *p_margin_cost = bridge::margin_cost_per_lot(symbol, price);
        }
        if !p_roll_long.is_null() || !p_roll_short.is_null() {
            // Daily funding per lot at the current rate. Zorro only uses it
            // as an estimate: what a trade actually paid comes back through
            // BrokerTrade's cost.
            let (roll_long, roll_short) = bridge::rollover_per_lot(symbol);
            if !p_roll_long.is_null() {
                *p_roll_long = roll_long;
            }
            if !p_roll_short.is_null() {
                *p_roll_short = roll_short;
            }
        }
        1
    })
}

#[no_mangle]
pub unsafe extern "C" fn BrokerHistory2(
    asset: *mut c_char,
    t_start: Date,
    t_end: Date,
    n_tick_minutes: c_int,
    n_ticks: c_int,
    ticks: *mut T6,
) -> c_int {
    guard("BrokerHistory2", 0, || {
        let Some(symbol) = read_cstr(asset) else {
            state::log_message("BrokerHistory2: invalid/missing asset name");
            return 0;
        };
        if ticks.is_null() || n_ticks <= 0 {
            return 0;
        }
        let Some(candles) = bridge::history(symbol, t_start, t_end, n_tick_minutes, n_ticks) else {
            state::log_message(&format!("BrokerHistory2({symbol}): history unavailable"));
            return 0;
        };
        for (i, candle) in candles.iter().enumerate() {
            std::ptr::write(
                ticks.add(i),
                T6 {
                    time: candle.time,
                    f_high: candle.f_high,
                    f_low: candle.f_low,
                    f_open: candle.f_open,
                    f_close: candle.f_close,
                    f_val: candle.f_val,
                    f_vol: candle.f_vol,
                },
            );
        }
        candles.len() as c_int
    })
}

#[no_mangle]
pub unsafe extern "C" fn BrokerAccount(
    _account: *mut c_char,
    p_balance: *mut f64,
    p_trade_val: *mut f64,
    p_margin_val: *mut f64,
) -> c_int {
    guard("BrokerAccount", 0, || {
        let Some((balance, trade_val, margin_val)) = bridge::account_balance() else {
            state::log_message("BrokerAccount: balance unavailable (not logged in?)");
            return 0;
        };
        if !p_balance.is_null() {
            *p_balance = balance;
        }
        if !p_trade_val.is_null() {
            *p_trade_val = trade_val;
        }
        if !p_margin_val.is_null() {
            *p_margin_val = margin_val;
        }
        1
    })
}

/// Positive `Amount` buys, negative sells -- no separate close export.
#[no_mangle]
pub unsafe extern "C" fn BrokerBuy2(
    asset: *mut c_char,
    amount: c_int,
    stop_dist: f64,
    limit: f64,
    p_price: *mut f64,
    p_fill: *mut c_int,
) -> c_int {
    guard("BrokerBuy2", 0, || {
        let Some(symbol) = read_cstr(asset) else {
            state::log_message("BrokerBuy2: invalid/missing asset name");
            return 0;
        };
        // Zorro signals "this call closes a position" with StopDist == -1;
        // the sign of Amount alone can't distinguish closing a long from
        // opening a short. Above zero it is the stop's distance from the
        // fill price, and zero means no stop.
        let closing = stop_dist == -1.0;
        let stop = if closing { 0.0 } else { stop_dist.max(0.0) };
        let side = match (amount > 0, closing) {
            (true, false) => "buy",
            (false, false) => "sell",
            (true, true) => "close short",
            (false, true) => "close long",
        };
        // Zorro sized this order in lots of its LotAmount. An entry that
        // disagrees with the plugin's lot would go out scaled, so it is not
        // placed; a close is sized from the trade, so it goes ahead.
        if let Some(lot_amount) = state::take_lot_amount() {
            if let Err(e) = bridge::check_lot_amount(symbol, lot_amount) {
                if !closing {
                    state::set_last_error(&e);
                    state::log_message(&format!("BrokerBuy2: {side} {symbol} FAILED: {e}"));
                    return 0;
                }
                state::log_message(&format!("BrokerBuy2: {e}; closing anyway"));
            }
        }
        // A SET_LEVERAGE with no SET_SYMBOL is meant for this order's asset.
        // An entry at a leverage that could not be set is not placed; a
        // close goes ahead, since it only frees margin.
        match bridge::apply_leverage_request(symbol) {
            Ok(Some(leverage)) => state::log_message(&format!(
                "BrokerCommand(SET_LEVERAGE): {symbol} set to {leverage}x cross"
            )),
            Ok(None) => {}
            Err(e) if closing => {
                state::log_message(&format!("BrokerBuy2: SET_LEVERAGE {e}; closing anyway"));
            }
            Err(e) => {
                state::log_message(&format!("BrokerBuy2: {side} {symbol} FAILED: SET_LEVERAGE {e}"));
                return 0;
            }
        }
        match bridge::place_order(symbol, amount, limit, closing, stop) {
            Ok((zorro_id, price, fill)) => {
                if !p_price.is_null() {
                    *p_price = price;
                }
                if !p_fill.is_null() {
                    *p_fill = fill;
                }
                state::log_message(&format!(
                    "BrokerBuy2: {side} {symbol} OK, filled={fill} @ {price}, trade id {zorro_id}"
                ));
                zorro_id
            }
            Err(e) => {
                state::set_last_error(&e);
                state::log_message(&format!("BrokerBuy2: {side} {symbol} FAILED: {e}"));
                0
            }
        }
    })
}

/// Closes one trade. Zorro requires this on non-NFA accounts; without it it
/// refuses to close at all ("Error 075"). `amount` is signed by the trade's
/// direction, so the closing order goes the other way. Returns the trade id,
/// or 0 if unknown or the close failed.
#[no_mangle]
pub unsafe extern "C" fn BrokerSell2(
    trade_id: c_int,
    amount: c_int,
    limit: f64,
    p_close: *mut f64,
    p_cost: *mut f64,
    p_profit: *mut f64,
    p_fill: *mut c_int,
) -> c_int {
    guard("BrokerSell2", 0, || match bridge::close_trade(trade_id, amount, limit) {
        Ok(outcome) => {
            if !p_close.is_null() {
                *p_close = outcome.price;
            }
            if !p_cost.is_null() {
                *p_cost = outcome.cost;
            }
            if !p_profit.is_null() {
                *p_profit = outcome.profit;
            }
            if !p_fill.is_null() {
                *p_fill = outcome.fill.abs();
            }
            state::log_message(&format!(
                "BrokerSell2: {} trade {trade_id}, filled={} @ {}, profit={:.4}, fee={:.4}, {} left",
                outcome.symbol, outcome.fill, outcome.price, outcome.profit, outcome.fee,
                outcome.remaining
            ));
            trade_id
        }
        Err(e) => {
            state::set_last_error(&e);
            state::log_message(&format!("BrokerSell2({trade_id}) FAILED: {e}"));
            0
        }
    })
}

#[no_mangle]
pub unsafe extern "C" fn BrokerTrade(
    trade_id: c_int,
    p_open: *mut f64,
    p_close: *mut f64,
    p_cost: *mut f64,
    p_profit: *mut f64,
) -> c_int {
    guard("BrokerTrade", NAY, || {
        let Some((open, close, cost, profit, fill)) = bridge::trade_status(trade_id) else {
            state::log_message(&format!("BrokerTrade({trade_id}): unknown trade id"));
            return NAY;
        };
        if !p_open.is_null() {
            *p_open = open;
        }
        if !p_close.is_null() {
            *p_close = close;
        }
        if !p_cost.is_null() {
            *p_cost = cost;
        }
        if !p_profit.is_null() {
            *p_profit = profit;
        }
        fill
    })
}

/// GET_COMPLIANCE: restriction bitmask -- 1 no partial closing, 2 no
/// hedging, 4 FIFO, 8 no closing, 15 full NFA. Hyperliquid imposes none.
const GET_COMPLIANCE: c_int = 51;

/// GET_POSITION: real held balance for the symbol in `parameter` (`char*`),
/// read from Hyperliquid directly rather than Zorro's local (process-only)
/// trade bookkeeping -- survives a full restart. In lots of the asset.
const GET_POSITION: c_int = 53;

/// GET_BROKERZONE: time zone of the broker's timestamps. `0` = UTC, which
/// is what Hyperliquid returns.
const GET_BROKERZONE: c_int = 40;

/// GET_MAXTICKS: cap on ticks per `BrokerHistory2` call. Hyperliquid's
/// `candles_snapshot` tops out at 5000 per request.
const GET_MAXTICKS: c_int = 43;

/// SET_ORDERTYPE: 0 = fill-or-kill, 1 = immediate-or-cancel, 2 = GTC, and
/// plugin-specific 4 = post-only GTC (Hyperliquid "Alo"), Zorro's slot for
/// a broker-specific type. (Zorro's +8 stop flag is not used.)
/// Echoing the value back is how a plugin tells Zorro it honours order
/// types at all -- returning 0 makes Zorro assume limit orders are
/// unsupported and skip them entirely.
const SET_ORDERTYPE: c_int = 157;

/// DO_CANCEL: cancel the resting order with the Zorro trade id in
/// `parameter`; 0 cancels every open order of the account, except the
/// stops of trades still open.
const DO_CANCEL: c_int = 301;

/// DO_MODIFY (plugin-specific): move a resting order in place. `parameter`
/// points at three `var`s: the Zorro trade id, the new limit price, and the
/// new size in lots (0 keeps the size). Returns 1 if the order rests at the
/// new price, 0 if it was refused. A move through the book is always
/// refused, and the order keeps resting: Hyperliquid would refuse it too,
/// after cancelling the original. (2, filled at once, is kept for an
/// exchange reply that has not been seen.)
const DO_MODIFY: c_int = 2001;

/// SET_TWAP (plugin-specific): enter perps as TWAPs over this many
/// minutes (5-1440) from now on, or 0 to fill entries at once again (the
/// default). The entry must be GTC (`setf(TradeMode, TR_GTC)`) so Zorro
/// keeps polling its fills; any other entry is refused. Closes always fill
/// at once. Returns the minutes set, 0 for
/// off, or -1 if out of range.
const SET_TWAP: c_int = 2002;

/// SET_DEADMAN (plugin-specific): if the plugin hears nothing from Zorro
/// for this many seconds (30-86400), the exchange cancels every open order
/// on the account; 0 switches it off (also done at logout). Positions stay
/// open. Returns the seconds set, 0 for off, or -1 if out of range or
/// refused by the exchange, which takes it only from accounts that have
/// traded $1,000,000.
const SET_DEADMAN: c_int = 2003;

/// SET_AMOUNT: the asset's LotAmount, passed by address. Zorro sends it
/// before every order; the plugin refuses an entry whose LotAmount does not
/// match its own lot for the asset (see `AssetInfo::lot_size`).
const SET_AMOUNT: c_int = 139;

/// SET_SYMBOL: the asset subsequent commands apply to.
const SET_SYMBOL: c_int = 132;

/// SET_LEVERAGE: leverage for perp trades. Right after a SET_SYMBOL it is
/// set on that asset at once; otherwise -- as when Zorro sends it by itself
/// before an order -- it is held and set on the asset of the next order.
/// Returns the leverage, or 0 if refused (logged).
const SET_LEVERAGE: c_int = 140;

/// SET_TAKEPROFIT (plugin-specific): `parameter` points at a `var`, the
/// take-profit distance from the fill price in price units, for the next
/// entry only. 0 clears it. Returns the distance, -1 if refused.
const SET_TAKEPROFIT: c_int = 2004;

/// GET_LAST_ERROR (plugin-specific): copies the exchange's reason for the
/// last order that failed into the `char*` buffer in `parameter` (at least
/// 256 bytes), and returns its length; 0 if no order has failed.
const GET_LAST_ERROR: c_int = 2005;
const LAST_ERROR_BUFFER: usize = 256;

/// EXPORT_ASSETS (plugin-specific): write an asset list of every perp and
/// spot pair on the network logged in to, from the exchange's own data, to
/// the file named in `parameter` (`char*`, relative to Zorro's folder).
/// Returns the number of assets written, 0 on failure (logged).
const EXPORT_ASSETS: c_int = 4001;

/// Unhandled codes return 0, which Zorro reads as "unsupported".
#[no_mangle]
pub unsafe extern "C" fn BrokerCommand(command: c_int, parameter: isize) -> f64 {
    guard("BrokerCommand", 0.0, || match command {
        GET_COMPLIANCE => 0.0,
        GET_BROKERZONE => 0.0, // UTC
        GET_MAXTICKS => 5000.0,
        SET_ORDERTYPE => {
            let order_type = parameter as i32;
            state::set_order_type(order_type);
            order_type as f64
        }
        SET_TWAP => match bridge::set_twap_minutes(parameter as i32) {
            Some(minutes) => minutes as f64,
            None => {
                state::log_message(&format!(
                    "BrokerCommand(SET_TWAP): {parameter} minutes is outside 5-1440; kept {}",
                    bridge::twap_minutes()
                ));
                -1.0
            }
        },
        SET_DEADMAN => match bridge::set_deadman(parameter as i32) {
            Ok(seconds) => seconds as f64,
            Err(e) => {
                state::log_message(&format!(
                    "BrokerCommand(SET_DEADMAN): {e}; kept {}s",
                    bridge::deadman_seconds()
                ));
                -1.0
            }
        },
        SET_AMOUNT => {
            // Zorro passes the address of the asset's LotAmount.
            let ptr = parameter as *const f64;
            if ptr.is_null() {
                return 0.0;
            }
            let lot_amount = unsafe { ptr.read_unaligned() };
            if !(lot_amount.is_finite() && lot_amount > 0.0) {
                state::log_message(&format!("BrokerCommand(SET_AMOUNT): {lot_amount} is not a lot amount"));
                return 0.0;
            }
            state::set_lot_amount(lot_amount);
            1.0
        }
        SET_SYMBOL => match read_cstr(parameter as *const c_char) {
            Some(symbol) => {
                state::set_symbol(symbol);
                1.0
            }
            None => 0.0,
        },
        SET_LEVERAGE => {
            let leverage = parameter as i32;
            if leverage < 1 {
                state::log_message(&format!(
                    "BrokerCommand(SET_LEVERAGE): {leverage} refused, leverage must be at least 1"
                ));
                return 0.0;
            }
            let Some(symbol) = state::take_symbol() else {
                state::request_leverage(leverage as u32);
                return leverage as f64;
            };
            match bridge::set_leverage(&symbol, leverage.max(0) as u32) {
                Ok(applied) => {
                    if applied {
                        state::log_message(&format!(
                            "BrokerCommand(SET_LEVERAGE): {symbol} set to {leverage}x cross"
                        ));
                    }
                    leverage as f64
                }
                Err(e) => {
                    state::log_message(&format!("BrokerCommand(SET_LEVERAGE, {symbol}) FAILED: {e}"));
                    0.0
                }
            }
        }
        DO_CANCEL if parameter as i32 == 0 => match bridge::cancel_all() {
            Ok(n) => {
                state::log_message(&format!("BrokerCommand(DO_CANCEL, 0): cancelled {n} order(s)"));
                n as f64
            }
            Err(e) => {
                state::log_message(&format!("BrokerCommand(DO_CANCEL, 0) FAILED: {e}"));
                0.0
            }
        },
        DO_CANCEL => {
            let trade_id = parameter as i32;
            match bridge::cancel_order(trade_id) {
                Ok(()) => {
                    state::log_message(&format!("BrokerCommand(DO_CANCEL): cancelled {trade_id}"));
                    1.0
                }
                Err(e) => {
                    state::log_message(&format!(
                        "BrokerCommand(DO_CANCEL, {trade_id}) FAILED: {e}"
                    ));
                    0.0
                }
            }
        }
        DO_MODIFY => {
            let args = parameter as *const f64;
            if args.is_null() {
                state::log_message("BrokerCommand(DO_MODIFY): no arguments");
                return 0.0;
            }
            let (trade_id, limit, lots) = (*args as i32, *args.add(1), *args.add(2) as i32);
            match bridge::modify_order(trade_id, limit, lots) {
                Ok(0) => {
                    state::log_message(&format!(
                        "BrokerCommand(DO_MODIFY): {trade_id} now rests at {limit}"
                    ));
                    1.0
                }
                Ok(filled) => {
                    state::log_message(&format!(
                        "BrokerCommand(DO_MODIFY): {trade_id} filled {filled} lots at the new price"
                    ));
                    2.0
                }
                Err(e) => {
                    state::log_message(&format!(
                        "BrokerCommand(DO_MODIFY, {trade_id}) FAILED: {e}"
                    ));
                    0.0
                }
            }
        }
        SET_TAKEPROFIT => {
            let ptr = parameter as *const f64;
            if ptr.is_null() {
                return -1.0;
            }
            let distance = ptr.read_unaligned();
            if !(distance.is_finite() && distance >= 0.0) {
                state::log_message(&format!("BrokerCommand(SET_TAKEPROFIT): {distance} is not a distance"));
                return -1.0;
            }
            state::set_take_profit((distance > 0.0).then_some(distance));
            distance
        }
        GET_LAST_ERROR => {
            let buffer = parameter as *mut u8;
            if buffer.is_null() {
                return 0.0;
            }
            let reason = state::last_error();
            // Cut on a character boundary, leaving room for the terminator.
            let mut n = reason.len().min(LAST_ERROR_BUFFER - 1);
            while !reason.is_char_boundary(n) {
                n -= 1;
            }
            std::ptr::copy_nonoverlapping(reason.as_ptr(), buffer, n);
            *buffer.add(n) = 0;
            n as f64
        }
        EXPORT_ASSETS => {
            let Some(path) = read_cstr(parameter as *const c_char).filter(|p| !p.is_empty()) else {
                state::log_message("BrokerCommand(EXPORT_ASSETS): no file name");
                return 0.0;
            };
            match bridge::export_assets(path) {
                Ok(n) => n as f64,
                Err(e) => {
                    state::log_message(&format!("BrokerCommand(EXPORT_ASSETS) FAILED: {e}"));
                    0.0
                }
            }
        }
        GET_POSITION => {
            let Some(symbol) = read_cstr(parameter as *const c_char) else {
                return 0.0;
            };
            match (bridge::net_position(symbol), bridge::lot_size(symbol)) {
                // Rounded off the float noise of the division: 0.0075 ETH
                // came back as 749.99999 lots, which a strategy taking it
                // as an int reads as 749. A real fraction of a lot stays.
                (Some(qty), Ok(lot)) => (qty / lot * 1e6).round() / 1e6,
                _ => {
                    state::log_message(&format!(
                        "BrokerCommand(GET_POSITION, {symbol}): unavailable (not logged in?)"
                    ));
                    0.0
                }
            }
        }
        _ => 0.0,
    })
}

#[cfg(test)]
#[path = "ffi_tests.rs"]
mod tests;
