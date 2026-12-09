//! Shared plugin state: the logged-in Hyperliquid clients, open-trade
//! bookkeeping, and the Zorro-supplied message/progress callbacks captured
//! in `BrokerOpen`.

use std::collections::HashMap;
use std::ffi::CString;
use std::os::raw::{c_char, c_int};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use alloy::primitives::Address;
use hyperliquid_rust_sdk::{ExchangeClient, InfoClient};
use serde::{Deserialize, Serialize};

use crate::assets::AssetInfo;

pub type ErrorFn = unsafe extern "C" fn(*const c_char) -> c_int;
pub type ProgressFn = unsafe extern "C" fn(c_int) -> c_int;

/// Bookkeeping for one order, keyed by the Zorro trade id we made up.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TradeInfo {
    pub coin: String,
    pub oid: u64,
    pub is_buy: bool,
    pub entry_price: f64,
    pub entry_sz: f64,
    /// Size still open. Drops as partial closes fill; a trade is only
    /// retired when this reaches zero, not when one close fills.
    pub remaining_sz: f64,
    /// Set once closed; order status alone never reports that.
    pub closed: bool,
    /// Fee the entry fill cost, in USDC. Positive is money paid.
    pub entry_fee: f64,
    /// False until `entry_fee` has been read from the fills feed. A fill can
    /// be acknowledged before it is indexed there, so the lookup is retried
    /// rather than losing the fee.
    pub entry_fee_final: bool,
    /// The part of the entry fee paid in the coin bought (spot buys only),
    /// already taken off the size. A spot buy receives that much less than
    /// it filled, so the size Zorro tracks must not include it.
    pub entry_fee_in_coin: f64,
    /// Coins in one Zorro lot for this asset (`AssetInfo::lot_size`), kept
    /// so every later poll and close converts the same way.
    pub lot: f64,
    /// Fees of the closes booked against this trade so far. Kept apart from
    /// `entry_fee` so retrying the entry lookup cannot overwrite them.
    pub close_fees: f64,
    /// Close orders whose fee the fills feed had not indexed yet; added to
    /// `close_fees` once it has.
    pub pending_close_oids: Vec<u64>,
    /// Order id of this trade's stop on the exchange, while one rests there.
    /// Held so closing the trade can cancel it: a stop left behind would
    /// still be live against whatever position comes next.
    pub stop_oid: Option<u64>,
    /// Order id of this trade's take-profit on the exchange, while one
    /// rests there. Cancelled with the trade, like the stop.
    pub tp_oid: Option<u64>,
    /// Price and gross profit of an exit the exchange carried out by itself
    /// (a stop or take-profit firing), for `BrokerTrade` to report: Zorro
    /// sent no close, so it learns the result only from there.
    pub exit_price: Option<f64>,
    pub exit_profit: f64,
    /// Stop and take-profit distances of an entry still resting, placed as
    /// exit orders once it fills; 0 for none. Journalled, so an entry that
    /// fills across a restart is still protected.
    pub deferred_stop: f64,
    pub deferred_tp: f64,
    /// True while the order was last seen resting unfilled. Lets an order
    /// the exchange briefly calls unknown keep its last known state.
    pub pending: bool,
    /// Set for a trade entered as a TWAP: the exchange's id for it. Such a
    /// trade has no order id; it grows as the TWAP's slices fill.
    pub twap_id: Option<u64>,
    /// True while that TWAP is still slicing on the exchange.
    pub twap_running: bool,
}

impl TradeInfo {
    /// A freshly placed order: nothing closed, no fees read yet.
    pub fn new(coin: &str, oid: u64, is_buy: bool, entry_price: f64, entry_sz: f64, lot: f64) -> Self {
        TradeInfo {
            coin: coin.to_string(),
            oid,
            is_buy,
            entry_price,
            entry_sz,
            remaining_sz: entry_sz,
            closed: false,
            entry_fee: 0.0,
            entry_fee_final: false,
            entry_fee_in_coin: 0.0,
            lot,
            close_fees: 0.0,
            pending_close_oids: Vec::new(),
            stop_oid: None,
            tp_oid: None,
            exit_price: None,
            exit_profit: 0.0,
            deferred_stop: 0.0,
            deferred_tp: 0.0,
            pending: false,
            twap_id: None,
            twap_running: false,
        }
    }

    /// Adds the fee of each pending close that `lookup` finds, once, and
    /// keeps waiting for the rest.
    pub fn settle_close_fees(&mut self, lookup: impl Fn(u64) -> Option<f64>) {
        let mut found = 0.0;
        self.pending_close_oids.retain(|&oid| match lookup(oid) {
            Some(fee) => {
                found += fee;
                false
            }
            None => true,
        });
        self.close_fees += found;
    }

    /// Books the entry fees read so far: `usd` in all, `in_coin` of it paid
    /// in the coin bought. The coin part comes off the size -- now if the
    /// order has filled, else when it does (`fill_resting`). `done` once the
    /// order has filled completely; until then later pieces add more.
    pub fn book_entry_fees(&mut self, usd: f64, in_coin: f64, done: bool) {
        let new = in_coin - self.entry_fee_in_coin;
        self.entry_fee = usd;
        self.entry_fee_in_coin = in_coin;
        if !self.pending {
            self.entry_sz -= new;
            self.remaining_sz = (self.remaining_sz - new).max(0.0);
        }
        self.entry_fee_final = done;
    }

    /// A resting order has filled: what is held is its size less any fee
    /// paid in the coin.
    pub fn fill_resting(&mut self) {
        if !self.pending {
            return;
        }
        self.pending = false;
        self.entry_sz -= self.entry_fee_in_coin;
        self.remaining_sz = self.entry_sz;
    }

    /// Every fee this trade has paid, entry and closes together.
    pub fn total_fees(&self) -> f64 {
        self.entry_fee + self.close_fees
    }
}

pub struct PluginState {
    pub info_client: InfoClient,
    pub exchange_client: ExchangeClient,
    pub address: Address,
    /// Network of this session; trades carry over a re-login only to the
    /// same account on the same network.
    pub mainnet: bool,
    trades: Mutex<HashMap<i32, TradeInfo>>,
    /// Where `trades` is written after every change, for a restart.
    journal: std::path::PathBuf,
    /// Symbol -> universe/precision, so an order doesn't pay for a `meta()`
    /// round-trip. Cleared with the session, since it is network-specific.
    assets: Mutex<HashMap<String, AssetInfo>>,
    /// Perp symbol -> leverage Hyperliquid has configured for this account.
    /// Keeps `BrokerAsset` off the network on every call; filled on first
    /// read and kept current by `SET_LEVERAGE`.
    leverage: Mutex<HashMap<String, u32>>,
    /// Every perp's funding rate and oracle price from one fetch, with when
    /// it was taken. One request covers the whole universe, so `BrokerAsset`
    /// polling several assets every tick still makes one call a minute.
    funding: Mutex<Option<(Instant, HashMap<String, (f64, f64)>)>>,
}

/// How long a funding snapshot is reused. Hyperliquid's predicted rate
/// drifts slowly and is settled hourly, so a minute old is current enough.
pub const FUNDING_TTL: Duration = Duration::from_secs(60);

static CALLBACKS: OnceLock<Callbacks> = OnceLock::new();
// Holds a leaked `&'static PluginState` rather than the value itself, so
// `get()` can hand out a plain reference (no lock guard held across the
// `.await`s in bridge) while still allowing logout/re-login to replace it.
// Each login leaks one PluginState; a handful per session is negligible,
// and outstanding references from an in-flight call stay valid.
static PLUGIN: RwLock<Option<&'static PluginState>> = RwLock::new(None);

/// The trades of the session that last logged out, for the next login.
/// Zorro logs out and back in by itself when the connection drops, and goes
/// on managing its open trades by the same ids afterwards; dropping them at
/// logout made every later close or poll of those trades fail.
static CARRIED: Mutex<Option<Carried>> = Mutex::new(None);

struct Carried {
    address: Address,
    mainnet: bool,
    trades: HashMap<i32, TradeInfo>,
}

/// What a login does with the trades the last session left.
#[derive(Debug, PartialEq)]
pub enum Carryover {
    /// Nothing was left.
    None,
    /// Same account and network: this many trades are carried over.
    Kept(usize),
    /// Another account or network: they cannot be this session's trades,
    /// so this many are dropped.
    Dropped(usize),
    /// A new process: this many open trades were read back from the journal.
    Restored(usize),
    /// A new process whose journal could not be read.
    Unreadable(String),
}

/// Decides whether the trades `carried` left by the last session belong to
/// a login to `address` on `mainnet`.
fn carry_over(
    carried: Option<Carried>,
    address: Address,
    mainnet: bool,
) -> (HashMap<i32, TradeInfo>, Carryover) {
    match carried {
        Some(c) if c.trades.is_empty() => (HashMap::new(), Carryover::None),
        Some(c) if c.address == address && c.mainnet == mainnet => {
            let n = c.trades.len();
            (c.trades, Carryover::Kept(n))
        }
        Some(c) => (HashMap::new(), Carryover::Dropped(c.trades.len())),
        None => (HashMap::new(), Carryover::None),
    }
}
// Zorro wants a 6-digit-minimum trade id.
static NEXT_TRADE_ID: AtomicI32 = AtomicI32::new(100_000);
// Last SET_ORDERTYPE from Zorro: 0 = FOK, 1 = IOC, 2 = GTC, 4 = post-only
// GTC (plugin-specific, see bridge::ORDER_TYPE_POST_ONLY). Defaults to IOC
// so an order placed before Zorro sets one still behaves as a market order.
static ORDER_TYPE: AtomicI32 = AtomicI32::new(1);

pub fn set_order_type(order_type: i32) {
    ORDER_TYPE.store(order_type, Ordering::Relaxed);
}

pub fn order_type() -> i32 {
    ORDER_TYPE.load(Ordering::Relaxed)
}

// Asset named by the last SET_SYMBOL, which scopes commands like
// SET_LEVERAGE that carry no symbol of their own. A SET_LEVERAGE uses it
// up: Zorro sends SET_LEVERAGE by itself before every order, with no
// SET_SYMBOL, and a scope left over from an earlier asset would send that
// leverage to the wrong one.
static SYMBOL: Mutex<Option<String>> = Mutex::new(None);

pub fn set_symbol(symbol: &str) {
    *SYMBOL.lock().unwrap_or_else(|e| e.into_inner()) = Some(symbol.to_string());
}

/// The SET_SYMBOL asset, which this call uses up.
pub fn take_symbol() -> Option<String> {
    SYMBOL.lock().unwrap_or_else(|e| e.into_inner()).take()
}

// A SET_LEVERAGE with no SET_SYMBOL before it, held for the asset of the
// next order.
static LEVERAGE_REQUEST: Mutex<Option<u32>> = Mutex::new(None);

pub fn request_leverage(leverage: u32) {
    *LEVERAGE_REQUEST.lock().unwrap_or_else(|e| e.into_inner()) = Some(leverage);
}

pub fn take_leverage_request() -> Option<u32> {
    LEVERAGE_REQUEST.lock().unwrap_or_else(|e| e.into_inner()).take()
}

// The LotAmount Zorro sent with SET_AMOUNT, held for the next order.
static LOT_AMOUNT: Mutex<Option<f64>> = Mutex::new(None);

pub fn set_lot_amount(lot_amount: f64) {
    *LOT_AMOUNT.lock().unwrap_or_else(|e| e.into_inner()) = Some(lot_amount);
}

pub fn take_lot_amount() -> Option<f64> {
    LOT_AMOUNT.lock().unwrap_or_else(|e| e.into_inner()).take()
}

struct Callbacks {
    error: Option<ErrorFn>,
    #[allow(dead_code)] // wired up once long-running calls report progress
    progress: Option<ProgressFn>,
}

pub fn set_callbacks(error: Option<ErrorFn>, progress: Option<ProgressFn>) {
    let _ = CALLBACKS.set(Callbacks { error, progress });
}

/// Reports a message via the `fpError` callback -- real plugins use this
/// for ordinary status too, not just errors; it's the only channel to
/// Zorro's message window. Falls back to stderr if not yet opened.
pub fn log_message(msg: &str) {
    match CALLBACKS.get().and_then(|c| c.error) {
        Some(cb) => {
            if let Ok(c_msg) = CString::new(msg) {
                unsafe { cb(c_msg.as_ptr()) };
            }
        }
        None => eprintln!("liquidzorro: {msg}"),
    }
}

pub fn get() -> Option<&'static PluginState> {
    *PLUGIN.read().unwrap_or_else(|e| e.into_inner())
}

/// Stores the logged-in clients, replacing any previous session. Takes
/// over the trades the last session left if it was the same account on the
/// same network.
pub fn init(
    info_client: InfoClient,
    exchange_client: ExchangeClient,
    address: Address,
    mainnet: bool,
) -> Carryover {
    let carried = CARRIED.lock().unwrap_or_else(|e| e.into_inner()).take();
    let first_login = carried.is_none();
    let (mut trades, mut carryover) = carry_over(carried, address, mainnet);
    let journal = crate::journal::path(address, mainnet);
    // Only a new process reads the journal: a re-login within one already
    // holds the book, and a switch of account must not pick up the old one's.
    if first_login {
        match crate::journal::load(&journal) {
            Ok((next_id, found)) => {
                let top = found.keys().max().map_or(0, |m| m + 1);
                NEXT_TRADE_ID.fetch_max(next_id.max(top), Ordering::Relaxed);
                if !found.is_empty() {
                    carryover = Carryover::Restored(found.len());
                }
                trades = found;
            }
            Err(e) => carryover = Carryover::Unreadable(e),
        }
    }
    let state: &'static PluginState = Box::leak(Box::new(PluginState {
        info_client,
        exchange_client,
        address,
        mainnet,
        trades: Mutex::new(trades),
        journal,
        assets: Mutex::new(HashMap::new()),
        leverage: Mutex::new(HashMap::new()),
        funding: Mutex::new(None),
    }));
    *PLUGIN.write().unwrap_or_else(|e| e.into_inner()) = Some(state);
    persist();
    carryover
}

/// Writes the trade book to the journal. A failed write is reported, not
/// fatal: trading goes on, only a restart would lose track of the trades.
fn persist() {
    let Some(plugin) = get() else { return };
    let trades = plugin.trades.lock().unwrap_or_else(|e| e.into_inner());
    let next_id = NEXT_TRADE_ID.load(Ordering::Relaxed);
    if let Err(e) = crate::journal::save(&plugin.journal, next_id, &trades) {
        drop(trades);
        log_message(&format!("Hyperliquid: {e}"));
    }
}

/// Every trade of this session, for checking against the exchange.
pub fn trade_ids() -> Vec<i32> {
    let Some(plugin) = get() else { return Vec::new() };
    let mut ids: Vec<i32> = plugin.trades.lock().unwrap_or_else(|e| e.into_inner()).keys().copied().collect();
    ids.sort_unstable();
    ids
}

/// Retires a trade that closed on the exchange while nobody was watching,
/// such as by its stop while Zorro was not running.
pub fn mark_closed(zorro_id: i32) {
    with_trade(zorro_id, |info| {
        info.remaining_sz = 0.0;
        info.closed = true;
        info.stop_oid = None;
        info.tp_oid = None;
    });
}

/// Forgets a stop the exchange no longer holds.
pub fn forget_stop(zorro_id: i32) {
    with_trade(zorro_id, |info| info.stop_oid = None);
}

/// Forgets a take-profit the exchange no longer holds.
pub fn forget_tp(zorro_id: i32) {
    with_trade(zorro_id, |info| info.tp_oid = None);
}

/// Retires a trade one of its exit orders closed on the exchange, at
/// `price`, with `profit` gross and `fee` paid for the exit.
pub fn mark_exited(zorro_id: i32, price: f64, profit: f64, fee: f64) {
    with_trade(zorro_id, |info| {
        info.remaining_sz = 0.0;
        info.closed = true;
        info.exit_price = Some(price);
        info.exit_profit = profit;
        info.close_fees += fee;
    });
}

/// Holds a resting entry's exit distances until it fills.
pub fn defer_exits(zorro_id: i32, stop: f64, tp: f64) {
    with_trade(zorro_id, |info| {
        info.deferred_stop = stop;
        info.deferred_tp = tp;
    });
}

/// Hands back the distances held for a resting entry, once.
pub fn take_deferred_exits(zorro_id: i32) -> (f64, f64) {
    let Some(plugin) = get() else { return (0.0, 0.0) };
    let taken = plugin
        .trades
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_mut(&zorro_id)
        .map_or((0.0, 0.0), |t| (std::mem::take(&mut t.deferred_stop), std::mem::take(&mut t.deferred_tp)));
    persist();
    taken
}

pub fn set_tp_oid(zorro_id: i32, oid: u64) {
    with_trade(zorro_id, |info| info.tp_oid = Some(oid));
}

/// Hands back this trade's take-profit order id and forgets it.
pub fn take_tp_oid(zorro_id: i32) -> Option<u64> {
    let plugin = get()?;
    let oid = plugin.trades.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&zorro_id)?.tp_oid.take();
    persist();
    oid
}

// The SET_TAKEPROFIT distance, held for the next entry, which uses it up.
static TAKE_PROFIT: Mutex<Option<f64>> = Mutex::new(None);

pub fn set_take_profit(distance: Option<f64>) {
    *TAKE_PROFIT.lock().unwrap_or_else(|e| e.into_inner()) = distance;
}

pub fn take_take_profit() -> Option<f64> {
    TAKE_PROFIT.lock().unwrap_or_else(|e| e.into_inner()).take()
}

// The exchange's reason for the last order the plugin could not place,
// for GET_LAST_ERROR: Zorro itself only learns that an order failed.
static LAST_ERROR: Mutex<String> = Mutex::new(String::new());

pub fn set_last_error(reason: &str) {
    *LAST_ERROR.lock().unwrap_or_else(|e| e.into_inner()) = reason.to_string();
}

pub fn last_error() -> String {
    LAST_ERROR.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Drops the current session, so the next `BrokerLogin` reconnects from
/// scratch (with whatever credentials/network Zorro supplies then) rather
/// than silently reusing the old one. Its trades are kept aside for that
/// login, which takes them over if it is the same account and network.
pub fn clear() {
    let Some(old) = PLUGIN.write().unwrap_or_else(|e| e.into_inner()).take() else {
        return;
    };
    let trades = std::mem::take(&mut *old.trades.lock().unwrap_or_else(|e| e.into_inner()));
    *CARRIED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Carried {
        address: old.address,
        mainnet: old.mainnet,
        trades,
    });
}

/// Drops the session and anything set aside for a re-login, as a fresh
/// process would start: only the journal is left to find the trades by.
#[cfg(test)]
pub fn forget_process() {
    PLUGIN.write().unwrap_or_else(|e| e.into_inner()).take();
    CARRIED.lock().unwrap_or_else(|e| e.into_inner()).take();
}

/// Records a newly placed order, returns the Zorro-facing trade id.
pub fn register_trade(coin: &str, oid: u64, is_buy: bool, entry_price: f64, entry_sz: f64) -> i32 {
    let id = NEXT_TRADE_ID.fetch_add(1, Ordering::Relaxed);
    if let Some(plugin) = get() {
        // recover from poisoning instead of cascading a panic
        plugin
            .trades
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
            id,
            TradeInfo::new(
                coin,
                oid,
                is_buy,
                entry_price,
                entry_sz,
                // the order was built against the resolved asset, so it is cached
                cached_asset(coin).map_or(DEFAULT_LOT, |a| a.lot_size()),
            ),
        );
        persist();
    }
    id
}

/// Coins in a lot when the asset is not known; what every asset used before
/// whole-coin assets got their own.
pub const DEFAULT_LOT: f64 = 1.0 / crate::bridge::AMOUNT_SCALE;

/// Points a trade at its order as it now stands after a modify: possibly a
/// new order id, a new limit price and a new size, nothing filled yet.
pub fn set_resting(zorro_id: i32, oid: u64, price: f64, sz: f64) {
    with_trade(zorro_id, |info| {
        info.oid = oid;
        info.entry_price = price;
        info.entry_sz = sz;
        info.remaining_sz = sz;
        info.pending = true;
    });
}

/// Records whether a trade's order rests unfilled on the exchange.
pub fn set_pending(zorro_id: i32, pending: bool) {
    with_trade(zorro_id, |info| info.pending = pending);
}

/// Records the exchange order id of the stop now resting for this trade.
pub fn set_stop_oid(zorro_id: i32, oid: u64) {
    with_trade(zorro_id, |info| info.stop_oid = Some(oid));
}

/// Hands back this trade's stop order id and forgets it, so a stop is only
/// ever cancelled once.
pub fn take_stop_oid(zorro_id: i32) -> Option<u64> {
    let plugin = get()?;
    let oid = plugin.trades.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&zorro_id)?.stop_oid.take();
    persist();
    oid
}

/// Records what the entry fill cost, and stops the lookup being retried.
pub fn book_entry_fees(zorro_id: i32, usd: f64, in_coin: f64, done: bool) {
    with_trade(zorro_id, |info| info.book_entry_fees(usd, in_coin, done));
}

pub fn fill_resting(zorro_id: i32) {
    with_trade(zorro_id, |info| info.fill_resting());
}

/// Marks a trade as entered by the TWAP `twap_id`, still running.
pub fn set_twap(zorro_id: i32, twap_id: u64) {
    with_trade(zorro_id, |info| {
        info.twap_id = Some(twap_id);
        info.twap_running = true;
    });
}

/// Brings a TWAP trade up to date with its slices: `filled` so far at
/// `avg_price`, `fees` paid. Once the TWAP has stopped, what filled is the
/// whole trade and its fee is final.
pub fn set_twap_progress(zorro_id: i32, filled: f64, avg_price: f64, fees: f64, running: bool) {
    with_trade(zorro_id, |info| {
        if filled > 0.0 {
            info.entry_price = avg_price;
        }
        info.remaining_sz = filled;
        info.entry_fee = fees;
        info.twap_running = running;
        if !running {
            info.entry_sz = filled;
            info.entry_fee_final = true;
            info.closed = filled <= 0.0;
        }
    });
}

/// Books a close's fee against the trade it closed.
pub fn add_pending_close_fee(zorro_id: i32, close_oid: u64) {
    with_trade(zorro_id, |info| info.pending_close_oids.push(close_oid));
}

/// Adds the fees `lookup` can now find for this trade's pending closes.
pub fn settle_close_fees(zorro_id: i32, lookup: impl Fn(u64) -> Option<f64>) {
    with_trade(zorro_id, |info| info.settle_close_fees(lookup));
}

pub fn add_close_fee(zorro_id: i32, fee: f64) {
    with_trade(zorro_id, |info| info.close_fees += fee);
}

fn with_trade(zorro_id: i32, f: impl FnOnce(&mut TradeInfo)) {
    let Some(plugin) = get() else { return };
    let found = match plugin.trades.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&zorro_id) {
        Some(info) => {
            f(info);
            true
        }
        None => false,
    };
    if found {
        persist();
    }
}

/// Books `qty` as closed and returns what is still open. The trade is
/// marked closed only once nothing remains -- a partial close that fills
/// its requested amount does not retire the trade.
pub fn reduce_trade(zorro_id: i32, qty: f64) -> f64 {
    let Some(plugin) = get() else { return 0.0 };
    let remaining = {
        let mut trades = plugin.trades.lock().unwrap_or_else(|e| e.into_inner());
        let Some(info) = trades.get_mut(&zorro_id) else { return 0.0 };
        let (remaining, flat) = apply_close(info.remaining_sz, info.entry_sz, qty);
        info.remaining_sz = remaining;
        info.closed = flat;
        remaining
    };
    persist();
    remaining
}

/// `(remaining, is_flat)` after closing `qty` of a trade. Split out so the
/// rule can be tested without a session.
fn apply_close(remaining_sz: f64, entry_sz: f64, qty: f64) -> (f64, bool) {
    let remaining = (remaining_sz - qty).max(0.0);
    // tolerance so float dust can't keep a flat trade open forever
    if remaining <= entry_sz * 1e-6 {
        (0.0, true)
    } else {
        (remaining, false)
    }
}

#[cfg(test)]
mod tests {
    use super::{apply_close, request_leverage, set_symbol, take_leverage_request, take_symbol};
    use super::{carry_over, Carried, Carryover, TradeInfo};
    use alloy::primitives::Address;
    use std::collections::HashMap;

    fn trades(ids: &[i32]) -> HashMap<i32, TradeInfo> {
        ids.iter()
            .map(|&id| {
                (id, TradeInfo::new("ETH", id as u64, true, 3000.0, 0.01, super::DEFAULT_LOT))
            })
            .collect()
    }

    fn left(address: Address, mainnet: bool, ids: &[i32]) -> Option<Carried> {
        Some(Carried { address, mainnet, trades: trades(ids) })
    }

    /// Zorro re-logs in by itself after a dropped connection and goes on
    /// closing its trades by their old ids; they must still be there.
    #[test]
    fn a_re_login_to_the_same_account_keeps_its_trades() {
        let me = Address::repeat_byte(1);
        let (kept, outcome) = carry_over(left(me, false, &[100_000, 100_004]), me, false);
        assert_eq!(outcome, Carryover::Kept(2));
        assert!(kept.contains_key(&100_000) && kept.contains_key(&100_004));
    }

    /// Another key, or Demo switched to Real: the old trades are not on
    /// this account, and closing them there would trade the wrong one.
    #[test]
    fn a_login_to_another_account_or_network_drops_them() {
        let me = Address::repeat_byte(1);
        let other = Address::repeat_byte(2);
        let (kept, outcome) = carry_over(left(me, false, &[100_000]), other, false);
        assert_eq!(outcome, Carryover::Dropped(1));
        assert!(kept.is_empty());
        let (kept, outcome) = carry_over(left(me, false, &[100_000]), me, true);
        assert_eq!(outcome, Carryover::Dropped(1));
        assert!(kept.is_empty());
    }

    #[test]
    fn nothing_left_is_nothing_to_report() {
        let me = Address::repeat_byte(1);
        assert_eq!(carry_over(None, me, false).1, Carryover::None);
        assert_eq!(carry_over(left(me, false, &[]), me, false).1, Carryover::None);
        assert_eq!(carry_over(left(me, false, &[]), me, true).1, Carryover::None);
    }

    /// A SET_SYMBOL scopes one SET_LEVERAGE, and a held SET_LEVERAGE one
    /// order: neither may linger and steer a later one to the wrong asset.
    #[test]
    fn a_symbol_scope_and_a_held_leverage_are_used_once() {
        set_symbol("ETH");
        assert_eq!(take_symbol().as_deref(), Some("ETH"));
        assert_eq!(take_symbol(), None, "Zorro's next SET_LEVERAGE must not go to ETH");

        request_leverage(3);
        request_leverage(2); // the later one wins
        assert_eq!(take_leverage_request(), Some(2));
        assert_eq!(take_leverage_request(), None);
    }

    /// Overfilling one chunk must not retire a trade that still holds more:
    /// doing so made Zorro drop a position with a third of it still open.
    #[test]
    fn a_chunk_filling_in_full_does_not_retire_the_trade() {
        let entry = 0.28625;
        let (rem, flat) = apply_close(entry, entry, 0.11);
        assert!(!flat, "trade retired with {rem} still open");
        let (rem, flat) = apply_close(rem, entry, 0.09); // filled more than asked
        assert!(!flat, "trade retired with {rem} still open");
        assert!((rem - 0.08625).abs() < 1e-9, "expected 0.08625, got {rem}");
    }

    #[test]
    fn closing_everything_retires_the_trade() {
        let entry = 0.28625;
        let (rem, flat) = apply_close(entry, entry, entry);
        assert!(flat);
        assert_eq!(rem, 0.0);
    }

    #[test]
    fn overshoot_clamps_at_zero() {
        let entry = 0.5;
        let (rem, flat) = apply_close(entry, entry, 10.0);
        assert!(flat);
        assert_eq!(rem, 0.0);
    }

    #[test]
    fn float_dust_counts_as_flat() {
        let entry = 1.0;
        let (rem, flat) = apply_close(1e-12, entry, 0.0);
        assert!(flat, "a speck left by rounding should not keep it open");
        assert_eq!(rem, 0.0);
    }
}

pub fn cached_asset(symbol: &str) -> Option<AssetInfo> {
    get()?
        .assets
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(symbol)
        .cloned()
}

pub fn cache_asset(symbol: &str, info: AssetInfo) {
    if let Some(plugin) = get() {
        plugin
            .assets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(symbol.to_string(), info);
    }
}

pub fn cached_leverage(symbol: &str) -> Option<u32> {
    get()?
        .leverage
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(symbol)
        .copied()
}

pub fn cache_leverage(symbol: &str, leverage: u32) {
    if let Some(plugin) = get() {
        plugin
            .leverage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(symbol.to_string(), leverage);
    }
}

/// `(hourly funding rate, oracle price)` for a perp, if the snapshot is
/// younger than `FUNDING_TTL`. `None` means fetch again.
pub fn cached_funding(symbol: &str) -> Option<Option<(f64, f64)>> {
    let guard = get()?.funding.lock().unwrap_or_else(|e| e.into_inner());
    let (at, rates) = guard.as_ref()?;
    if at.elapsed() > FUNDING_TTL {
        return None;
    }
    Some(rates.get(symbol).copied())
}

pub fn cache_funding(rates: HashMap<String, (f64, f64)>) {
    if let Some(plugin) = get() {
        *plugin.funding.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), rates));
    }
}

pub fn get_trade(zorro_id: i32) -> Option<TradeInfo> {
    get()?
        .trades
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&zorro_id)
        .cloned()
}
