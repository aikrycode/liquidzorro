//! Sync-to-async bridge: each call does a short `block_on` over a REST
//! request against the hyperliquid_rust_sdk clients.
//!
//! What `BrokerAsset` asks for every tick comes from memory: prices from
//! the live feed (`crate::feed`), the asset, leverage and funding from the
//! session's caches. Only while the feed is down do prices come over HTTP,
//! and then one request serves every asset for `MIDS_TTL`.

use std::env;

use alloy::primitives::Address;
use alloy::signers::local::PrivateKeySigner;
use hyperliquid_rust_sdk::{
    BaseUrl, CandlesSnapshotResponse, ClientCancelRequest, ClientLimit, ClientModifyRequest, ClientOrder,
    ClientOrderRequest, ClientTrigger, ExchangeClient, ExchangeDataStatus,
    ExchangeResponseStatus, InfoClient,
};

use crate::assets::{self, AssetInfo, Rounding};
use crate::ffi::{T6, NAY};
use crate::{runtime, state};

const TESTNET_PRIVKEY_ENV: &str = "HL_TESTNET_PRIVKEY";
/// The same for an API wallet: used, on testnet only, when User names an
/// account and Password is blank. For unattended runs through Zorro.
const TESTNET_AGENT_ENV: &str = "HL_TESTNET_AGENT_KEY";

/// Logs in with `privkey` (falls back to `HL_TESTNET_PRIVKEY` on testnet,
/// for dev use) against `base_url`. Replaces any previous session, so a `[Stop]` /
/// `[Trade]` cycle within one Zorro process reconnects with whatever
/// credentials and network are set at that point.
pub fn login(privkey: Option<&str>, base_url: BaseUrl) -> Result<alloy::primitives::Address, String> {
    login_as(privkey, None, base_url)
}

/// `login`, trading `account` when one is given: the key is then an API
/// wallet ("agent") the account has approved, or the account is a
/// sub-account of the key's account (or of the account whose API wallet
/// the key is). The key signs the orders, a sub-account's with its address
/// as the vault address, and every balance, position and order is read
/// from the account. An API wallet cannot withdraw, so a leaked key cannot
/// take the funds out; a sub-account keeps its positions apart from the
/// master's, so two strategies on one coin do not net.
pub fn login_as(
    privkey: Option<&str>,
    account: Option<&str>,
    base_url: BaseUrl,
) -> Result<alloy::primitives::Address, String> {
    let mainnet = matches!(base_url, BaseUrl::Mainnet);
    let account = account.map(str::trim).filter(|a| !a.is_empty());
    let from_env = env::var(if account.is_some() { TESTNET_AGENT_ENV } else { TESTNET_PRIVKEY_ENV }).ok();
    let privkey = choose_key(privkey, mainnet, from_env)?;
    let wallet: PrivateKeySigner = privkey
        .parse()
        .map_err(|e| format!("invalid private key: {e}"))?;
    let signer = wallet.address();
    let address = match account {
        Some(a) => a
            .parse::<alloy::primitives::Address>()
            .map_err(|_| format!("User must be the account's address (0x and 40 hex digits), not {a:?}"))?,
        None => signer,
    };

    let (info_client, exchange_client, how) = runtime::get().block_on(async {
        let info_client = InfoClient::new(None, Some(base_url))
            .await
            .map_err(|e| format!("InfoClient connect failed: {e}"))?;
        // sanity-check connectivity
        info_client
            .spot_meta()
            .await
            .map_err(|e| format!("spot_meta probe failed: {e}"))?;
        let how = if address == signer {
            Trading::Own
        } else {
            let role = |who: Address| {
                let body = format!(r#"{{"type":"userRole","user":"{who:#x}"}}"#);
                let info = &info_client;
                async move {
                    info.http_client
                        .post("/info", body)
                        .await
                        .map_err(|e| format!("cannot ask the exchange what {who} is: {e}"))
                }
            };
            let of_key = role(signer).await?;
            let of_account = role(address).await?;
            trading(&of_key, &of_account, signer, address)?
        };
        let vault = matches!(how, Trading::SubAccount).then_some(address);
        let exchange_client = ExchangeClient::new(None, wallet, Some(base_url), None, vault)
            .await
            .map_err(|e| format!("ExchangeClient connect failed: {e}"))?;
        Ok::<_, String>((info_client, exchange_client, how))
    })?;
    match how {
        Trading::Own => {}
        Trading::ApiWallet => {
            state::log_message(&format!("Hyperliquid: trading {address} with its API wallet {signer}"));
        }
        Trading::SubAccount => {
            state::log_message(&format!("Hyperliquid: trading sub-account {address}, signed by {signer}"));
        }
    }

    match state::init(info_client, exchange_client, address, mainnet) {
        state::Carryover::None => {}
        state::Carryover::Kept(n) => state::log_message(&format!(
            "Hyperliquid: {n} trade(s) of the last session carried over"
        )),
        state::Carryover::Dropped(n) => state::log_message(&format!(
            "Hyperliquid: {n} trade(s) of the last session dropped: they belong to another account or network"
        )),
        state::Carryover::Restored(n) => {
            state::log_message(&format!("Hyperliquid: {n} open trade(s) read back from the trade journal"));
            reconcile_restored();
        }
        state::Carryover::Unreadable(e) => state::log_message(&format!(
            "Hyperliquid: {e}; trades opened before this start are not tracked"
        )),
    }
    // Live prices are an optimisation: without them every price comes over
    // HTTP as before, so a failed feed is logged, not a failed login.
    if let Err(e) = crate::feed::start(base_url) {
        state::log_message(&format!("Hyperliquid: {e}; prices will be polled instead"));
    }
    Ok(address)
}

/// Checks the trades read back from the journal against the exchange,
/// since it went on trading while Zorro was not running: a stop may have
/// closed a trade, or someone may have closed it by hand. Such a trade is
/// retired, so Zorro's next poll books it as closed instead of managing a
/// position that is gone. A trade it cannot settle is left as it was.
fn reconcile_restored() {
    let Some(plugin) = state::get() else { return };
    let open: Vec<(i32, state::TradeInfo)> = state::trade_ids()
        .into_iter()
        .filter_map(|id| state::get_trade(id).map(|t| (id, t)))
        .filter(|(_, t)| !t.closed && t.twap_id.is_none())
        .collect();

    // An entry that was resting when the book was written, and has since
    // been cancelled or refused, is no trade: without this the journal
    // carried such entries from run to run.
    for (id, t) in open.iter().filter(|(_, t)| t.pending) {
        let Ok(status) = runtime::get().block_on(plugin.info_client.query_order_by_oid(plugin.address, t.oid)) else {
            continue;
        };
        if matches!(status.order.as_ref().map(|o| o.status.as_str()), Some(s) if s != "open" && s != "filled") {
            state::mark_closed(*id);
        }
    }

    for (id, t) in &open {
        let exits = [(t.stop_oid, "stop", true), (t.tp_oid, "take-profit", false)];
        for (oid, name, is_stop) in exits {
            let Some(oid) = oid else { continue };
            let Ok(status) = runtime::get().block_on(plugin.info_client.query_order_by_oid(plugin.address, oid)) else {
                continue;
            };
            match stop_outcome(status.order.as_ref().map(|o| o.status.as_str())) {
                StopOutcome::Resting | StopOutcome::Unknown => {}
                StopOutcome::Fired => {
                    book_exit(*id, t, oid);
                    state::log_message(&format!("Hyperliquid: trade {id} ({}) was closed by its {name} while Zorro was away", t.coin));
                }
                StopOutcome::Gone if state::get_trade(*id).is_some_and(|n| !n.closed) => {
                    if is_stop {
                        state::forget_stop(*id);
                    } else {
                        state::forget_tp(*id);
                    }
                    state::log_message(&format!("Hyperliquid: the {name} of trade {id} ({}) is no longer on the exchange", t.coin));
                }
                StopOutcome::Gone => {}
            }
        }
    }

    // A filled perp trade whose position is now flat was closed on the
    // exchange. Only when every open trade of that coin points the same
    // way: a long and a short of one coin net to flat while both are open.
    let mut coins: Vec<&str> = open.iter().map(|(_, t)| t.coin.as_str()).collect();
    coins.sort_unstable();
    coins.dedup();
    for coin in coins {
        let trades: Vec<i32> = open
            .iter()
            .filter(|(id, t)| t.coin == coin && !t.pending && state::get_trade(*id).is_some_and(|n| !n.closed))
            .map(|(id, _)| *id)
            .collect();
        let one_way = open.iter().filter(|(_, t)| t.coin == coin).map(|(_, t)| t.is_buy).collect::<Vec<_>>();
        let is_perp = state::cached_asset(coin).map_or_else(
            || runtime::get().block_on(resolve_asset(&plugin.info_client, coin)).is_ok_and(|a| a.is_perp()),
            |a| a.is_perp(),
        );
        if trades.is_empty() || !is_perp || one_way.windows(2).any(|w| w[0] != w[1]) {
            continue;
        }
        if net_position(coin) == Some(0.0) {
            for id in trades {
                state::mark_closed(id);
                state::log_message(&format!("Hyperliquid: trade {id} ({coin}) was closed on the exchange while Zorro was away"));
            }
        }
    }
}

/// What became of a restored trade's stop, from its order status.
#[derive(Debug, PartialEq)]
enum StopOutcome {
    /// Still waiting on the exchange.
    Resting,
    /// It triggered: the position it guarded was closed.
    Fired,
    /// Cancelled or refused without firing.
    Gone,
    /// The exchange did not say; ask again another time.
    Unknown,
}

fn stop_outcome(status: Option<&str>) -> StopOutcome {
    match status {
        Some("open") => StopOutcome::Resting,
        Some("triggered" | "filled") => StopOutcome::Fired,
        Some(_) => StopOutcome::Gone,
        None => StopOutcome::Unknown,
    }
}

#[cfg(test)]
mod reconcile_tests {
    use super::{stop_outcome, StopOutcome};

    #[test]
    fn a_stop_that_fired_closes_its_trade() {
        assert_eq!(stop_outcome(Some("open")), StopOutcome::Resting);
        assert_eq!(stop_outcome(Some("triggered")), StopOutcome::Fired);
        assert_eq!(stop_outcome(Some("filled")), StopOutcome::Fired);
        assert_eq!(stop_outcome(Some("canceled")), StopOutcome::Gone);
        assert_eq!(stop_outcome(Some("reduceOnlyCanceled")), StopOutcome::Gone);
        assert_eq!(stop_outcome(None), StopOutcome::Unknown);
    }
}

/// How the key trades the account User names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trading {
    /// User blank or the key's own address.
    Own,
    /// The key is an API wallet the account approved.
    ApiWallet,
    /// The account is a sub-account of the key's account, or of the account
    /// whose API wallet the key is: orders carry it as the vault address.
    SubAccount,
}

/// How `signer` may trade `account`, from the exchange's `userRole` replies
/// for each: an API wallet of the account, or a sub-account
/// (`{"role":"subAccount","data":{"master":...}}`) of the key's account or
/// of the account the key is an API wallet of. Anything else fails at
/// login, with the reason, instead of at the first order.
fn trading(of_key: &str, of_account: &str, signer: Address, account: Address) -> Result<Trading, String> {
    if check_agent(of_key, signer, account).is_ok() {
        return Ok(Trading::ApiWallet);
    }
    let read = |reply: &str| serde_json::from_str::<serde_json::Value>(reply).ok();
    let master = read(of_account)
        .filter(|r| r["role"].as_str() == Some("subAccount"))
        .and_then(|r| r["data"]["master"].as_str().and_then(|m| m.parse::<Address>().ok()));
    let Some(master) = master else {
        return check_agent(of_key, signer, account).map(|()| Trading::ApiWallet);
    };
    let key_owner = read(of_key)
        .filter(|r| r["role"].as_str() == Some("agent"))
        .and_then(|r| r["data"]["user"].as_str().and_then(|u| u.parse::<Address>().ok()));
    if master == signer || key_owner == Some(master) {
        Ok(Trading::SubAccount)
    } else {
        Err(format!(
            "{account} is a sub-account of {master}: log in with that account's key or one of its API wallets"
        ))
    }
}

/// Whether `signer` is an API wallet of `account`, from the exchange's
/// `userRole` reply for `signer`: `{"role":"agent","data":{"user":...}}`.
/// Checked at login so a wrong key fails there, with a reason, instead of
/// at the first order. (`extraAgents` would not do: it leaves out the
/// unnamed wallet.)
fn check_agent(reply: &str, signer: Address, account: Address) -> Result<(), String> {
    let role: serde_json::Value =
        serde_json::from_str(reply).map_err(|e| format!("unreadable role of the key: {e}"))?;
    let owner = role["data"]["user"].as_str().and_then(|u| u.parse::<Address>().ok());
    match (role["role"].as_str(), owner) {
        (Some("agent"), Some(owner)) if owner == account => Ok(()),
        (Some("agent"), Some(owner)) => Err(format!(
            "the key's address {signer} is an API wallet of {owner}, not of {account}"
        )),
        _ => Err(format!(
            "the key's address {signer} is not an API wallet of {account}: approve it on Hyperliquid under API, or leave User blank to trade the key's own account"
        )),
    }
}

#[cfg(test)]
mod trading_tests {
    use super::{trading, Trading};
    use alloy::primitives::Address;

    #[test]
    fn a_sub_account_is_traded_by_its_master_or_the_masters_api_wallet() {
        let (key, master, sub, other) =
            (Address::repeat_byte(1), Address::repeat_byte(2), Address::repeat_byte(3), Address::repeat_byte(4));
        let agent_of = |owner: Address| format!(r#"{{"role":"agent","data":{{"user":"{owner:#x}"}}}}"#);
        let sub_of = |m: Address| format!(r#"{{"role":"subAccount","data":{{"master":"{m:#x}"}}}}"#);
        let user = r#"{"role":"user"}"#;
        // The master's own key, and an API wallet of the master.
        assert_eq!(trading(user, &sub_of(key), key, sub), Ok(Trading::SubAccount));
        assert_eq!(trading(&agent_of(master), &sub_of(master), key, sub), Ok(Trading::SubAccount));
        // An API wallet of the account itself, as before.
        assert_eq!(trading(&agent_of(sub), user, key, sub), Ok(Trading::ApiWallet));
        // Another master's sub-account, or a plain account the key has no part in.
        assert!(trading(user, &sub_of(other), key, sub).unwrap_err().contains("sub-account of"));
        assert!(trading(&agent_of(other), &sub_of(master), key, sub).is_err());
        assert!(trading(user, user, key, sub).unwrap_err().contains("not an API wallet"));
        assert!(trading("oops", "oops", key, sub).is_err());
    }
}

#[cfg(test)]
mod agent_tests {
    use super::check_agent;
    use alloy::primitives::Address;

    #[test]
    fn only_the_accounts_own_api_wallet_may_trade_it() {
        let (signer, account, other) = (Address::repeat_byte(1), Address::repeat_byte(2), Address::repeat_byte(3));
        let of = |owner: Address| format!(r#"{{"role":"agent","data":{{"user":"{owner:#x}"}}}}"#);
        assert_eq!(check_agent(&of(account), signer, account), Ok(()));
        assert!(check_agent(&of(other), signer, account).unwrap_err().contains("not of"));
        assert!(check_agent(r#"{"role":"user"}"#, signer, account).unwrap_err().contains("not an API wallet"));
        assert!(check_agent(r#"{"role":"missing"}"#, signer, account).is_err());
        assert!(check_agent("oops", signer, account).is_err());
    }
}

/// The key to log in with: the Password field's, or else, on testnet only,
/// `HL_TESTNET_PRIVKEY`. A run started with the key in its environment and
/// the account left on Real would otherwise trade real funds with nobody
/// having typed a key; on mainnet a blank password fails instead.
fn choose_key(typed: Option<&str>, mainnet: bool, from_env: Option<String>) -> Result<String, String> {
    match typed {
        Some(k) if !k.is_empty() => Ok(k.to_string()),
        _ if mainnet => Err("no password supplied; mainnet needs the key in the Password field".to_string()),
        _ => from_env
            .filter(|k| !k.is_empty())
            .ok_or_else(|| "no password supplied and HL_TESTNET_PRIVKEY is not set".to_string()),
    }
}

#[cfg(test)]
mod key_tests {
    use super::choose_key;

    #[test]
    fn a_typed_key_is_used_on_either_network() {
        assert_eq!(choose_key(Some("typed"), true, Some("env".into())).unwrap(), "typed");
        assert_eq!(choose_key(Some("typed"), false, Some("env".into())).unwrap(), "typed");
    }

    #[test]
    fn the_environment_key_is_used_on_testnet_only() {
        assert_eq!(choose_key(None, false, Some("env".into())).unwrap(), "env");
        assert_eq!(choose_key(Some(""), false, Some("env".into())).unwrap(), "env");
        let refused = choose_key(None, true, Some("env".into())).unwrap_err();
        assert!(refused.contains("mainnet"), "{refused}");
        assert!(choose_key(Some(""), true, Some("env".into())).is_err());
    }

    #[test]
    fn no_key_at_all_is_an_error() {
        assert!(choose_key(None, false, None).is_err());
        assert!(choose_key(None, false, Some(String::new())).is_err());
    }
}

/// `Amount` is a plain C `int`, so it can't hold a fraction of a base-asset
/// unit (e.g. BTC). Instead it counts lots: `1/AMOUNT_SCALE` of a coin for
/// assets traded in fractions, one coin for those traded only in whole
/// coins (`AssetInfo::lot_size`). Scripts read it as Zorro's `LotAmount`.
pub const AMOUNT_SCALE: f64 = 100_000.0;

/// Coins in one Zorro lot of `symbol`.
pub fn lot_size(symbol: &str) -> Result<f64, String> {
    let plugin = state::get().ok_or("not logged in")?;
    let asset = runtime::get().block_on(resolve_asset(&plugin.info_client, symbol))?;
    Ok(asset.lot_size())
}

/// The finest price step of `symbol`, reported to Zorro as its PIP.
pub fn pip(symbol: &str) -> Result<f64, String> {
    let plugin = state::get().ok_or("not logged in")?;
    let asset = runtime::get().block_on(resolve_asset(&plugin.info_client, symbol))?;
    Ok(asset.pip())
}

/// A size in coins as a Zorro lot count.
fn to_lots(sz: f64, lot: f64) -> i32 {
    (sz / lot).round() as i32
}

/// Checks the LotAmount Zorro sent (SET_AMOUNT) against the plugin's lot
/// for `symbol`. They must agree: Zorro sizes orders in lots of LotAmount
/// and the plugin reads them as lots of its own, so a mismatch scales the
/// order -- by 100,000 between the two sizes in use.
pub fn check_lot_amount(symbol: &str, lot_amount: f64) -> Result<(), String> {
    let lot = lot_size(symbol)?;
    lot_amount_matches(lot_amount, lot).then_some(()).ok_or_else(|| {
        format!(
            "the asset list has LotAmount {lot_amount} for {symbol}, but one lot of it is {lot} coins: \
set LotAmount {lot} in the asset list"
        )
    })
}

/// Zorro keeps LotAmount at float precision, so 0.00001 arrives as
/// 0.0000099999997.
fn lot_amount_matches(lot_amount: f64, lot: f64) -> bool {
    (lot_amount / lot - 1.0).abs() < 1e-4
}

/// Zorro's SET_ORDERTYPE value for a good-till-cancelled (resting) order.
pub const ORDER_TYPE_GTC: i32 = 2;

/// Plugin-specific SET_ORDERTYPE value: good-till-cancelled and post-only,
/// Hyperliquid's "Alo" (add liquidity only). Zorro defines only 0-2; 4
/// keeps clear of the flag bits some plugins add to those.
pub const ORDER_TYPE_POST_ONLY: i32 = 4;

/// Hyperliquid time-in-force for an order under `order_type`.
///
/// Hyperliquid has no fill-or-kill, so FOK degrades to IOC: immediate like
/// FOK, but it may fill partially instead of killing. A market order is
/// always IOC, except post-only: an order that may only rest needs a price
/// to rest at, and quietly sending IOC would take liquidity, the one thing
/// post-only was asked never to do.
fn time_in_force(order_type: i32, has_limit: bool) -> Result<&'static str, String> {
    match (order_type, has_limit) {
        (ORDER_TYPE_POST_ONLY, false) => {
            Err("a post-only order needs a limit price; it cannot be sent at market".to_string())
        }
        (ORDER_TYPE_POST_ONLY, true) => Ok("Alo"),
        (ORDER_TYPE_GTC, true) => Ok("Gtc"),
        _ => Ok("Ioc"),
    }
}

#[cfg(test)]
mod tif_tests {
    use super::*;

    #[test]
    fn market_orders_are_ioc() {
        for order_type in [0, 1, ORDER_TYPE_GTC] {
            assert_eq!(time_in_force(order_type, false), Ok("Ioc"));
        }
    }

    #[test]
    fn limit_orders_follow_the_order_type() {
        assert_eq!(time_in_force(0, true), Ok("Ioc"), "no FOK on Hyperliquid");
        assert_eq!(time_in_force(1, true), Ok("Ioc"));
        assert_eq!(time_in_force(ORDER_TYPE_GTC, true), Ok("Gtc"));
        assert_eq!(time_in_force(ORDER_TYPE_POST_ONLY, true), Ok("Alo"));
    }

    /// Sent as IOC, it would cross the book and pay the taker fee.
    #[test]
    fn a_post_only_market_order_is_refused() {
        assert!(time_in_force(ORDER_TYPE_POST_ONLY, false).is_err());
    }
}

/// Market order if `limit == 0.0`, else a limit order that rests (GTC) or
/// fills immediately depending on Zorro's SET_ORDERTYPE. Positive `amount`
/// buys, negative sells -- there is no separate close export.
///
/// `closing` is Zorro's `StopDist == -1` flag, meaning "this call is closing
/// a position". On perps that becomes `reduce_only`, so an oversized close
/// flattens instead of silently flipping into an opposing position. Spot has
/// no position to reduce, so the flag is inert there.
///
/// `stop_dist` is Zorro's stop-loss distance from the fill price, in price
/// units. Above zero it rests a stop on the exchange once the entry fills,
/// so the position stays protected even with Zorro shut down.
///
/// Returns `(zorro_trade_id, fill_price, fill_amount)`, the fill in lots.
pub fn place_order(
    symbol: &str,
    amount: i32,
    limit: f64,
    closing: bool,
    stop_dist: f64,
) -> Result<(i32, f64, i32), String> {
    let plugin = state::get().ok_or("not logged in")?;
    // SET_TAKEPROFIT holds for the next entry only, filled or not.
    let take_profit = if closing { None } else { state::take_take_profit() };
    if amount == 0 {
        return Err("amount must be nonzero".to_string());
    }
    let is_buy = amount > 0;
    let lot = lot_size(symbol)?;
    let raw_sz = amount.unsigned_abs() as f64 * lot;

    // Closes never go out as a TWAP: they fall through and fill now.
    if twap::minutes() > 0 && !closing {
        if stop_dist > 0.0 {
            return Err("a TWAP entry cannot carry a stop: it fills over minutes, and a stop \
needs the filled size; place the stop once the TWAP is done".to_string());
        }
        if !twap::entry_is_tracked(state::order_type()) {
            return Err("a TWAP entry needs setf(TradeMode, TR_GTC): it starts with nothing \
filled, and Zorro only keeps polling a GTC order, so it would never see the slices fill"
                .to_string());
        }
        return twap::place(symbol, is_buy, raw_sz);
    }

    let (sz, limit_px, is_perp, response) = runtime::get().block_on(async {
        // Rounding rules depend on which universe the symbol lives in --
        // notably prices, where perps allow fewer decimals than spot.
        let asset = resolve_asset(&plugin.info_client, symbol).await?;
        // Sizes that reduce a holding are floored, never rounded up. Spot has
        // no reduce-only flag, so asking for more than the balance holds is
        // rejected outright with "Insufficient spot balance" and the position
        // is left open. That is routine, not an edge case: spot fees come out
        // of the base asset, so buying 3 PURR leaves 2.9979 to sell, and
        // 2.9979 rounds up to 3.
        //
        // Keyed on the order itself rather than on `closing`, because a spot
        // sell reduces the balance whether or not the caller said so -- a
        // safety rule that depends on the caller passing the right flag is
        // not a safety rule. Perp closes are covered by `reduce_only`, but
        // flooring them too costs nothing.
        let reduces_a_holding = closing || (!asset.is_perp() && !is_buy);
        let sz = if reduces_a_holding {
            assets::floor_size(raw_sz, asset.sz_decimals)
        } else {
            assets::round_size(raw_sz, asset.sz_decimals)
        };
        // Rounding an order smaller than one size step leaves nothing to
        // send, and the exchange answers only "Order has zero size", which
        // says nothing about why. Name the step and what it costs instead:
        // a market that has run up can price a whole budget below one step.
        if sz <= 0.0 {
            let step = 10f64.powi(-(asset.sz_decimals as i32));
            return Err(format!(
                "{raw_sz} {symbol} rounds to zero at {} decimals; one step is {step} (about {:.2} USDC at the current price)",
                asset.sz_decimals,
                step * mid_price(&plugin.info_client, symbol).await.unwrap_or(0.0)
            ));
        }

        // SDK's market_open() only checks the perp universe for price, 404s
        // on spot pairs -- build the order ourselves so one path serves both.
        // A close is never post-only: it has to happen, and one refused for
        // crossing the book would leave the position open. It keeps the
        // rest of the setting, so a limit close still rests.
        let order_type = match state::order_type() {
            ORDER_TYPE_POST_ONLY if closing => ORDER_TYPE_GTC,
            other => other,
        };
        let tif = time_in_force(order_type, limit > 0.0)?;
        // A market order is sent at a price past the book by the slippage.
        // Hyperliquid also refuses a perp order priced too far from its
        // oracle, and a testnet book can sit well off the oracle: kPEPE's
        // bid ran 10% under it, so a sell 5% under the bid could not close.
        // Such an order is sent again closer to the book, last at the best
        // price itself.
        let slippages: &[f64] = if limit > 0.0 { &[0.0] } else { &MARKET_SLIPPAGES };
        let mut sent = None;
        for (attempt, &slippage) in slippages.iter().enumerate() {
            let limit_px = if limit > 0.0 {
                // An unrounded price straight from Zorro is rejected as invalid.
                // Rounded away from the book, so a post-only order rounding into
                // the other side is not refused for it.
                assets::round_price(limit, &asset, Rounding::passive(is_buy))
            } else {
                marketable_price(&plugin.info_client, symbol, &asset, is_buy, slippage).await?
            };
            let order = ClientOrderRequest {
                asset: symbol.to_string(),
                is_buy,
                reduce_only: closing && asset.is_perp(),
                limit_px,
                sz,
                cloid: None,
                order_type: ClientOrder::Limit(ClientLimit {
                    tif: tif.to_string(),
                }),
            };
            let response = plugin
                .exchange_client
                .order(order, None)
                .await
                .map_err(|e| format!("order request failed: {e}"))?;
            let retry = attempt + 1 < slippages.len() && too_far_from_oracle(&response);
            sent = Some((limit_px, response));
            if !retry {
                break;
            }
            state::log_message(&format!(
                "{symbol}: price too far from the oracle at {:.1}% slippage; trying closer to the book",
                slippage * 100.0
            ));
        }
        let (limit_px, response) = sent.ok_or("no order was sent")?;
        if limit <= 0.0 && too_far_from_oracle(&response) {
            return Err(format!(
                "{symbol}'s book is too far from its oracle price for Hyperliquid to take a market order, even at the best price; nothing was sent through. Try again once the book is back near the oracle, or use a limit order"
            ));
        }
        Ok::<_, String>((sz, limit_px, asset.is_perp(), response))
    })?;

    let exchange_response = match response {
        ExchangeResponseStatus::Err(e) => return Err(format!("order rejected: {e}")),
        ExchangeResponseStatus::Ok(r) => r,
    };
    let status = exchange_response
        .data
        .and_then(|d| d.statuses.into_iter().next())
        .ok_or("exchange response carried no order status")?;

    match status {
        ExchangeDataStatus::Filled(order) => {
            let price: f64 = order.avg_px.parse().unwrap_or(limit_px);
            let gross_sz: f64 = order.total_sz.parse().unwrap_or(sz);
            // A spot buy pays its fee in the coin bought, so the account
            // receives less than the order filled: 10 PURR bought is 9.993
            // held. Zorro must track the 9.993, or the last 0.007 of every
            // trade is a close that can never fill.
            let spot_buy = is_buy && !is_perp;
            let fees = if spot_buy { settled_fees(order.oid, 4) } else { order_fees(order.oid) };
            let fill_sz = gross_sz - fees.map_or(0.0, |f| f.in_base);
            if spot_buy && fees.is_none() {
                state::log_message(&format!(
                    "{symbol} buy {}: fee not indexed yet, tracking the gross {gross_sz}",
                    order.oid
                ));
            }
            let zorro_id = state::register_trade(symbol, order.oid, is_buy, price, gross_sz);
            if let Some(fees) = fees {
                state::book_entry_fees(zorro_id, fees.usd, fees.in_base, true);
            }
            // A stop only means something once there is a fill to protect.
            if stop_dist > 0.0 {
                match place_exit(symbol, is_buy, fill_sz, price, stop_dist, Exit::Stop) {
                    Ok(stop_oid) => {
                        state::set_stop_oid(zorro_id, stop_oid);
                        state::log_message(&format!(
                            "stop for trade {zorro_id}: {symbol} {stop_dist} away from {price}"
                        ));
                    }
                    // The entry is already on the exchange, so refusing to
                    // report it would lose the position. Say so loudly
                    // instead: the trade is live and unprotected.
                    Err(e) => {
                        state::log_message(&format!("!! trade {zorro_id} has NO STOP: {e}"))
                    }
                }
            }
            if let Some(distance) = take_profit {
                match place_exit(symbol, is_buy, fill_sz, price, distance, Exit::TakeProfit) {
                    Ok(tp_oid) => {
                        state::set_tp_oid(zorro_id, tp_oid);
                        state::log_message(&format!(
                            "take-profit for trade {zorro_id}: {symbol} {distance} away from {price}"
                        ));
                    }
                    Err(e) => state::log_message(&format!("!! trade {zorro_id} has NO TAKE-PROFIT: {e}")),
                }
            }
            Ok((zorro_id, price, to_lots(fill_sz, lot)))
        }
        // Resting: accepted but unfilled. Zorro reads fill 0 as a pending
        // trade and polls BrokerTrade until it fills or it cancels it.
        ExchangeDataStatus::Resting(order) => {
            let zorro_id = state::register_trade(symbol, order.oid, is_buy, limit_px, sz);
            state::set_pending(zorro_id, true);
            // Nothing to protect yet: the exits go on once it fills.
            let tp = take_profit.unwrap_or(0.0);
            if stop_dist > 0.0 || tp > 0.0 {
                state::defer_exits(zorro_id, stop_dist.max(0.0), tp);
            }
            Ok((zorro_id, limit_px, 0))
        }
        // Post-only refusals read "Post only order would have immediately
        // matched"; name the cause so the log says what to change.
        ExchangeDataStatus::Error(e) if e.to_lowercase().contains("post only") => {
            Err(format!("post-only order refused, it would have crossed the book: {e}"))
        }
        ExchangeDataStatus::Error(e) => Err(format!("order error: {e}")),
        other => Err(format!("unexpected order status: {other:?}")),
    }
}

/// Moves a resting order to `new_limit`, and to `new_amount` lots if that is
/// above zero, in one step. Backs the plugin's `DO_MODIFY` command.
///
/// One modify instead of cancel-and-replace: there is no moment with no
/// order on the book, and it is one signed request instead of two. Only an
/// order with nothing filled can be modified. A partial fill has already
/// become a position, and resizing what is left of it would leave the
/// trade's size meaning two different things.
///
/// Returns lots filled by the modify itself: 0 while the order rests, more
/// if the new price crossed the book and it filled on the spot.
pub fn modify_order(zorro_id: i32, new_limit: f64, new_amount: i32) -> Result<i32, String> {
    let plugin = state::get().ok_or("not logged in")?;
    let info = state::get_trade(zorro_id).ok_or("unknown trade id")?;
    if info.closed {
        return Err("the trade is closed".to_string());
    }
    if new_limit <= 0.0 {
        return Err("a modify needs a limit price".to_string());
    }

    let (sz, limit_px, response) = runtime::get().block_on(async {
        // An order placed a moment ago can be accepted before the order
        // lookup has indexed it, and then reads as unknown; give it a second.
        let mut order = None;
        for attempt in 0..5 {
            if attempt > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            let status = plugin
                .info_client
                .query_order_by_oid(plugin.address, info.oid)
                .await
                .map_err(|e| format!("order lookup failed: {e}"))?;
            if status.order.is_some() {
                order = status.order;
                break;
            }
        }
        let order = order.ok_or("the exchange no longer knows this order")?;
        if order.status != "open" {
            return Err(format!("the order is {}, nothing to modify", order.status));
        }
        if order.order.sz != order.order.orig_sz {
            return Err(format!(
                "{} of {} has filled; cancel and place a new order instead",
                order.order.orig_sz.parse::<f64>().unwrap_or(0.0)
                    - order.order.sz.parse::<f64>().unwrap_or(0.0),
                order.order.orig_sz
            ));
        }

        let asset = resolve_asset(&plugin.info_client, &info.coin).await?;
        let sz = if new_amount > 0 {
            assets::round_size(new_amount as f64 * info.lot, asset.sz_decimals)
        } else {
            info.entry_sz
        };
        if sz <= 0.0 {
            return Err(format!("{new_amount} lots rounds to zero size"));
        }
        let limit_px = assets::round_price(new_limit, &asset, Rounding::passive(info.is_buy));
        // Keeps what the order was: a post-only order stays post-only, and
        // a reduce-only close stays reduce-only.
        let tif = order.order.tif.clone().unwrap_or_else(|| "Gtc".to_string());
        // Hyperliquid carries out a modify by cancelling the order and then
        // placing the new one, and it places that one post-only whatever
        // the order was: a GTC order moved through the book is refused with
        // "Post only order would have immediately matched" (live, perp and
        // spot alike), leaving no order at all. So refuse any move through
        // the book here, while the original is still safely resting.
        if let Some(opposite) = best_offer(&plugin.info_client, &info.coin, info.is_buy).await {
            if would_cross(info.is_buy, limit_px, opposite) {
                return Err(format!(
                    "cannot move the order to {limit_px}: the best {} is {opposite}, and Hyperliquid refuses a modify that would trade at once (cancelling the original). The order still rests where it was; to trade now, cancel it and send a market order",
                    if info.is_buy { "ask" } else { "bid" }
                ));
            }
        }
        let request = ClientModifyRequest {
            oid: info.oid,
            order: ClientOrderRequest {
                asset: info.coin.clone(),
                is_buy: info.is_buy,
                reduce_only: order.order.reduce_only,
                limit_px,
                sz,
                cloid: None,
                order_type: ClientOrder::Limit(ClientLimit { tif }),
            },
        };
        let response = plugin
            .exchange_client
            .modify(request, None)
            .await
            .map_err(|e| format!("modify request failed: {e}"))?;
        Ok::<_, String>((sz, limit_px, response))
    })?;

    let status = match response {
        ExchangeResponseStatus::Err(e) => return Err(format!("modify rejected: {e}")),
        ExchangeResponseStatus::Ok(r) => r
            .data
            .and_then(|d| d.statuses.into_iter().next())
            .ok_or("exchange response carried no order status")?,
    };
    // A modify can hand the order a new id; follow it, or BrokerTrade
    // would go on polling an order that no longer exists.
    match status {
        ExchangeDataStatus::Resting(order) => {
            state::set_resting(zorro_id, order.oid, limit_px, sz);
            Ok(0)
        }
        ExchangeDataStatus::Filled(order) => {
            let price = order.avg_px.parse().unwrap_or(limit_px);
            state::set_resting(zorro_id, order.oid, price, sz);
            Ok(to_lots(sz, info.lot))
        }
        // The original was cancelled before the replacement was refused.
        // Say so: a script that believes it still has an order working
        // will wait for a fill that cannot come. BrokerTrade reports the
        // order as cancelled, so Zorro's own book catches up as well.
        ExchangeDataStatus::Error(e) => Err(format!(
            "modify refused ({e}); {}",
            if order_still_open(info.oid) {
                "the original order still rests"
            } else {
                "the exchange cancelled the original order, so nothing rests now"
            }
        )),
        other => Err(format!("unexpected modify status: {other:?}")),
    }
}

/// Whether a limit at `limit` would trade against the best opposite price:
/// a buy at or above the ask, a sell at or below the bid.
fn would_cross(is_buy: bool, limit: f64, opposite: f64) -> bool {
    if is_buy {
        limit >= opposite
    } else {
        limit <= opposite
    }
}

fn order_still_open(oid: u64) -> bool {
    let Some(plugin) = state::get() else { return false };
    matches!(
        runtime::get().block_on(plugin.info_client.query_order_by_oid(plugin.address, oid)),
        Ok(status) if status.order.as_ref().is_some_and(|o| o.status == "open")
    )
}

#[cfg(test)]
mod cross_tests {
    use super::would_cross;

    #[test]
    fn a_buy_crosses_at_or_above_the_ask() {
        assert!(would_cross(true, 2245.8, 2245.8));
        assert!(would_cross(true, 2300.0, 2245.8));
        assert!(!would_cross(true, 2245.7, 2245.8));
    }

    #[test]
    fn a_sell_crosses_at_or_below_the_bid() {
        assert!(would_cross(false, 2245.5, 2245.5));
        assert!(would_cross(false, 2200.0, 2245.5));
        assert!(!would_cross(false, 2245.6, 2245.5));
    }
}

/// Resolves `symbol` to its universe and precision, caching the result --
/// otherwise every order pays for a `meta()`/`spot_meta()` round-trip.
pub(crate) async fn resolve_asset(info: &InfoClient, symbol: &str) -> Result<AssetInfo, String> {
    if let Some(cached) = state::cached_asset(symbol) {
        return Ok(cached);
    }
    let resolved = assets::fetch(info, symbol).await?;
    state::cache_asset(symbol, resolved.clone());
    Ok(resolved)
}

/// Slippage-adjusted price for an IOC "market" order, rounded to whatever
/// the asset's universe allows.
///
/// Priced off the far side of the book rather than the mid. The mid is not a
/// price anyone is offering, so on a wide book even a generous slippage
/// margin lands inside the spread and the IOC is rejected outright with
/// "could not immediately match against any resting orders" -- which is how
/// a market buy failed on a pair quoting 3323 / 3390. Crossing the best
/// offer and then adding slippage is what makes the order marketable; the
/// slippage only has to cover the book moving between the read and the fill.
/// Slippages a market order is tried at, in turn, while the exchange
/// refuses its price as too far from the oracle.
const MARKET_SLIPPAGES: [f64; 3] = [0.05, 0.01, 0.0];

/// Whether the exchange refused an order for its distance from the oracle.
fn too_far_from_oracle(response: &ExchangeResponseStatus) -> bool {
    match response {
        ExchangeResponseStatus::Ok(r) => r.data.as_ref().is_some_and(|d| {
            d.statuses
                .iter()
                .any(|s| matches!(s, ExchangeDataStatus::Error(e) if e.contains("too far from oracle")))
        }),
        ExchangeResponseStatus::Err(e) => e.contains("too far from oracle"),
    }
}

async fn marketable_price(
    info: &InfoClient,
    symbol: &str,
    asset: &AssetInfo,
    is_buy: bool,
    slippage: f64,
) -> Result<f64, String> {
    let reference = match best_offer(info, symbol, is_buy).await {
        Some(px) => px,
        // An empty or unreadable book is not fatal: the mid still produces an
        // order, and one that may rest is better than none at all.
        None => {
            state::log_message(&format!(
                "marketable_price({symbol}): no book, falling back to the mid"
            ));
            mid_price(info, symbol).await?
        }
    };
    let slipped = reference * if is_buy { 1.0 + slippage } else { 1.0 - slippage };
    Ok(assets::round_price(slipped, asset, Rounding::aggressive(is_buy)))
}

/// Best price currently offered to the side we are about to take: the lowest
/// ask when buying, the highest bid when selling. `None` if that side of the
/// book is empty or unreadable.
async fn best_offer(info: &InfoClient, symbol: &str, is_buy: bool) -> Option<f64> {
    let book = info.l2_snapshot(symbol.to_string()).await.ok()?;
    // levels[0] is bids, levels[1] is asks, each sorted best-first.
    let side = book.levels.get(if is_buy { 1 } else { 0 })?;
    side.first()?.px.parse().ok()
}

async fn mid_price(info: &InfoClient, symbol: &str) -> Result<f64, String> {
    let mids = info
        .all_mids()
        .await
        .map_err(|e| format!("all_mids failed: {e}"))?;
    mids.get(symbol)
        .ok_or_else(|| format!("no mid price for {symbol}"))?
        .parse()
        .map_err(|_| format!("bad mid price for {symbol}"))
}

/// Cancels a resting order by its Zorro trade id. Backs DO_CANCEL.
pub fn cancel_order(zorro_id: i32) -> Result<(), String> {
    let info = state::get_trade(zorro_id).ok_or_else(|| format!("unknown trade id {zorro_id}"))?;
    if info.twap_id.is_some() {
        return twap::stop(zorro_id, &info);
    }

    cancel_exits(&info.coin, zorro_id);
    cancel_oid(&info.coin, info.oid)
}

/// Cancels every order the account has open on the exchange, the plugin's
/// or not, and returns how many. The stops of trades still open are kept:
/// they are what protects those positions while Zorro is not watching.
/// A resting entry cancelled here is reported cancelled at its next poll.
pub fn cancel_all() -> Result<usize, String> {
    let plugin = state::get().ok_or("not logged in")?;
    let open = runtime::get()
        .block_on(plugin.info_client.open_orders(plugin.address))
        .map_err(|e| format!("open orders: {e}"))?;
    let guarding: Vec<u64> = state::trade_ids()
        .into_iter()
        .filter_map(state::get_trade)
        .filter(|t| !t.closed)
        .flat_map(|t| [t.stop_oid, t.tp_oid])
        .flatten()
        .collect();
    let mut cancelled = 0;
    let mut failed = Vec::new();
    for order in open.iter().filter(|o| !guarding.contains(&o.oid)) {
        match cancel_oid(&order.coin, order.oid) {
            Ok(()) => cancelled += 1,
            Err(e) => failed.push(format!("{} {}: {e}", order.coin, order.oid)),
        }
    }
    if failed.is_empty() {
        Ok(cancelled)
    } else {
        Err(format!("{cancelled} cancelled, {} not: {}", failed.len(), failed.join("; ")))
    }
}

/// Cancels one order by its exchange id.
fn cancel_oid(symbol: &str, oid: u64) -> Result<(), String> {
    let plugin = state::get().ok_or("not logged in")?;
    let response = runtime::get()
        .block_on(plugin.exchange_client.cancel(
            ClientCancelRequest {
                asset: symbol.to_string(),
                oid,
            },
            None,
        ))
        .map_err(|e| format!("cancel request failed: {e}"))?;

    match response {
        ExchangeResponseStatus::Err(e) => Err(format!("cancel rejected: {e}")),
        ExchangeResponseStatus::Ok(r) => match r.data.and_then(|d| d.statuses.into_iter().next()) {
            Some(ExchangeDataStatus::Error(e)) => Err(format!("cancel error: {e}")),
            // Success comes back as a bare "success" status; anything else
            // that isn't an explicit error means the order is no longer open,
            // which is what the caller wanted either way.
            _ => Ok(()),
        },
    }
}

/// Rests a stop-loss on the exchange for a position just opened, and
/// returns its order id.
///
/// The stop sells a long and buys back a short, so it goes on the opposite
/// side of the entry at `entry +/- stop_dist`. It triggers as a market
/// order: a stop that cannot fill is not a stop. On perps it is
/// reduce-only, so it can only ever shrink the position it protects.
///
/// Why this matters: Zorro's own stops are virtual. It watches the price
/// and sends a close when the level is hit, which protects nothing if Zorro
/// is not running. This one lives on the exchange.
fn place_exit(
    symbol: &str,
    entry_is_buy: bool,
    sz: f64,
    entry_price: f64,
    stop_dist: f64,
    exit: Exit,
) -> Result<u64, String> {
    let plugin = state::get().ok_or("not logged in")?;
    let name = exit.name();
    // A stop sits on the losing side of the entry, a take-profit on the
    // winning side.
    let toward_loss = if exit == Exit::Stop { entry_is_buy } else { !entry_is_buy };
    let response = runtime::get().block_on(async {
        let asset = resolve_asset(&plugin.info_client, symbol).await?;
        let raw_trigger = if toward_loss {
            entry_price - stop_dist
        } else {
            entry_price + stop_dist
        };
        if raw_trigger <= 0.0 {
            return Err(format!(
                "{name} distance {stop_dist} puts the trigger at or below zero"
            ));
        }
        let trigger_px = assets::round_price(raw_trigger, &asset, Rounding::Nearest);

        // Triggering is what decides the fill, so the limit only has to be
        // loose enough not to block it. Past the trigger by the same
        // distance leaves room for the gap that set the stop off.
        // The limit only has to be loose enough not to block the fill. A
        // stop's goes past the trigger by the same distance again, for the
        // gap that set it off; a take-profit's is the entry price, so it
        // never closes at a loss.
        let limit_px = assets::round_price(
            match (exit, entry_is_buy) {
                (Exit::Stop, true) => raw_trigger - stop_dist,
                (Exit::Stop, false) => raw_trigger + stop_dist,
                (Exit::TakeProfit, _) => entry_price,
            }
            .max(0.0),
            &asset,
            // the stop's own order trades at once, so toward the book
            Rounding::aggressive(!entry_is_buy),
        );

        let order = ClientOrderRequest {
            asset: symbol.to_string(),
            is_buy: !entry_is_buy,
            reduce_only: asset.is_perp(),
            limit_px,
            sz: assets::round_size(sz, asset.sz_decimals),
            cloid: None,
            order_type: ClientOrder::Trigger(ClientTrigger {
                is_market: true,
                trigger_px,
                tpsl: exit.tpsl().to_string(),
            }),
        };
        plugin
            .exchange_client
            .order(order, None)
            .await
            .map_err(|e| format!("{name} request failed: {e}"))
    })?;

    let data = match response {
        ExchangeResponseStatus::Err(e) => return Err(format!("{name} rejected: {e}")),
        ExchangeResponseStatus::Ok(r) => r.data,
    };
    match data.and_then(|d| d.statuses.into_iter().next()) {
        // A stop rests until it triggers, which is the expected outcome.
        Some(ExchangeDataStatus::Resting(order)) => Ok(order.oid),
        // Already past the level when it landed, so it fired immediately.
        Some(ExchangeDataStatus::Filled(order)) => Ok(order.oid),
        Some(ExchangeDataStatus::Error(e)) => Err(format!("{name} error: {e}")),
        other => Err(format!("unexpected {name} status: {other:?}")),
    }
}

/// Places the stop and take-profit a resting entry was sent with, now that
/// it has filled, from its price and the size it holds.
fn place_deferred_exits(zorro_id: i32) {
    let (stop, tp) = state::take_deferred_exits(zorro_id);
    let Some(t) = state::get_trade(zorro_id) else { return };
    for (distance, exit) in [(stop, Exit::Stop), (tp, Exit::TakeProfit)] {
        if distance <= 0.0 {
            continue;
        }
        match place_exit(&t.coin, t.is_buy, t.remaining_sz, t.entry_price, distance, exit) {
            Ok(oid) => {
                if exit == Exit::Stop {
                    state::set_stop_oid(zorro_id, oid);
                } else {
                    state::set_tp_oid(zorro_id, oid);
                }
                state::log_message(&format!(
                    "{} for trade {zorro_id} now it filled: {} {distance} away from {}",
                    exit.name(),
                    t.coin,
                    t.entry_price
                ));
            }
            Err(e) => state::log_message(&format!("!! trade {zorro_id} has NO {}: {e}", exit.name().to_uppercase())),
        }
    }
}

/// The exit orders the plugin rests on the exchange for a trade.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Exit {
    Stop,
    TakeProfit,
}

impl Exit {
    fn name(self) -> &'static str {
        match self {
            Exit::Stop => "stop",
            Exit::TakeProfit => "take-profit",
        }
    }

    fn tpsl(self) -> &'static str {
        match self {
            Exit::Stop => "sl",
            Exit::TakeProfit => "tp",
        }
    }
}

/// How often a filled trade's exit orders are checked for having fired.
/// `BrokerTrade` is polled every tick for every trade, and each check is a
/// request per exit order.
const EXIT_CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// When each trade's exits were last checked. Not journalled: a new
/// process checks at once.
static EXIT_CHECKED: std::sync::Mutex<Option<std::collections::HashMap<i32, std::time::Instant>>> =
    std::sync::Mutex::new(None);

/// The account's resting order ids and when they were read; shared by
/// every trade's exit check.
static RESTING: std::sync::Mutex<Option<(std::time::Instant, std::collections::HashSet<u64>)>> =
    std::sync::Mutex::new(None);

/// Forgets when exits were last checked, and the resting orders read then,
/// so the next poll checks at once.
#[cfg(test)]
pub(crate) fn forget_exit_checks() {
    *EXIT_CHECKED.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *RESTING.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// The account's resting order ids, from one `openOrders` request reused
/// by every trade's exit check for `EXIT_CHECK_EVERY`. Without it each
/// open trade cost a request per exit every few seconds, which many trades
/// at once would run into the exchange's rate limit with. `None` when the
/// request fails: then each exit is asked about on its own.
fn resting_oids() -> Option<std::collections::HashSet<u64>> {
    let mut guard = RESTING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, oids)) = guard.as_ref() {
        if at.elapsed() < EXIT_CHECK_EVERY {
            return Some(oids.clone());
        }
    }
    let plugin = state::get()?;
    let open = runtime::get().block_on(plugin.info_client.open_orders(plugin.address)).ok()?;
    let oids: std::collections::HashSet<u64> = open.iter().map(|o| o.oid).collect();
    *guard = Some((std::time::Instant::now(), oids.clone()));
    Some(oids)
}

/// Whether a stop or take-profit of the open trade `zorro_id` has fired on
/// the exchange, and if so retires the trade at the exit's fill. Zorro did
/// not send that close, so `BrokerTrade` is the only way it learns of it.
fn check_exits(zorro_id: i32, info: &state::TradeInfo) {
    if info.pending || (info.stop_oid.is_none() && info.tp_oid.is_none()) {
        return;
    }
    {
        let mut guard = EXIT_CHECKED.lock().unwrap_or_else(|e| e.into_inner());
        let last = guard.get_or_insert_with(Default::default);
        if last.get(&zorro_id).is_some_and(|at| at.elapsed() < EXIT_CHECK_EVERY) {
            return;
        }
        last.insert(zorro_id, std::time::Instant::now());
    }
    let Some(plugin) = state::get() else { return };
    let resting = resting_oids();
    for (oid, name) in [(info.stop_oid, "stop"), (info.tp_oid, "take-profit")] {
        let Some(oid) = oid else { continue };
        // Still on the book: nothing to ask. Only an exit that has left it
        // costs a request of its own, to learn whether it fired.
        if resting.as_ref().is_some_and(|r| r.contains(&oid)) {
            continue;
        }
        let Ok(status) = runtime::get().block_on(plugin.info_client.query_order_by_oid(plugin.address, oid)) else {
            continue;
        };
        if stop_outcome(status.order.as_ref().map(|o| o.status.as_str())) == StopOutcome::Fired {
            book_exit(zorro_id, info, oid);
            state::log_message(&format!("Hyperliquid: trade {zorro_id} ({}) was closed by its {name}", info.coin));
            // The other exit goes with the position; cancel it if it lingers.
            cancel_exits(&info.coin, zorro_id);
            return;
        }
    }
}

/// Retires a trade at the fill of its exit order `oid`: price, gross profit
/// and fee from the fills feed, or the last price if it has none yet.
fn book_exit(zorro_id: i32, info: &state::TradeInfo, oid: u64) {
    let fills = state::get()
        .and_then(|p| runtime::get().block_on(p.info_client.user_fills(p.address)).ok())
        .unwrap_or_default();
    let (mut sz, mut notional, mut fee) = (0.0, 0.0, 0.0);
    for f in fills.iter().filter(|f| f.oid == oid) {
        let (s, px) = (f.sz.parse::<f64>().unwrap_or(0.0), f.px.parse::<f64>().unwrap_or(0.0));
        sz += s;
        notional += s * px;
        fee += fee_split(f.fee.parse().unwrap_or(0.0), px, &f.fee_token).0;
    }
    let price = if sz > 0.0 {
        notional / sz
    } else {
        asset_price(&info.coin).unwrap_or(info.entry_price)
    };
    let direction = if info.is_buy { 1.0 } else { -1.0 };
    let closed = if sz > 0.0 { sz.min(info.remaining_sz) } else { info.remaining_sz };
    state::mark_exited(zorro_id, price, direction * (price - info.entry_price) * closed, fee);
}

/// Cancels a trade's stop, if it still has one resting.
///
/// A stop outliving its position is not harmless: reduce-only or not, it
/// stays live on the exchange and would act on whatever position exists
/// when it triggers.
fn cancel_exits(symbol: &str, zorro_id: i32) {
    for (oid, name) in [(state::take_stop_oid(zorro_id), "stop"), (state::take_tp_oid(zorro_id), "take-profit")] {
        let Some(oid) = oid else { continue };
        match cancel_oid(symbol, oid) {
            Ok(()) => state::log_message(&format!("{name} for trade {zorro_id} cancelled")),
            // Normal for a reduce-only exit: the exchange retires it with
            // the position it protected, so there is nothing left to cancel.
            Err(e) => state::log_message(&format!("{name} for trade {zorro_id} already gone ({e})")),
        }
    }
}

/// What closing part of a trade did, ready for `BrokerSell2`'s out-params.
pub struct CloseOutcome {
    pub symbol: String,
    pub price: f64,
    /// Signed as `place_order` reported it.
    pub fill: i32,
    pub profit: f64,
    /// Negative is money paid: this trade's fees so far plus its funding.
    pub cost: f64,
    /// Fee of this close alone, for logging.
    pub fee: f64,
    /// Size of the trade still open afterwards.
    pub remaining: f64,
}

/// Closes `amount` of a tracked trade and books what it cost against it.
///
/// Lives here rather than in `BrokerSell2` so the fee attribution is
/// reachable without going through the C ABI: the close is placed as its
/// own order, and its fee would otherwise be stranded on a bookkeeping
/// entry Zorro never sees.
pub fn close_trade(trade_id: i32, amount: i32, limit: f64) -> Result<CloseOutcome, String> {
    let mut info = state::get_trade(trade_id).ok_or("unknown trade id")?;
    if amount == 0 {
        return Err("nothing to close".to_string());
    }
    // A TWAP still slicing would keep adding to the position being closed,
    // so stop it first. Zorro asks for the size it last saw, and a slice
    // can fill between its poll and the stop: close everything that filled,
    // or that slice is left open with no trade to close it.
    let mut amount = amount;
    if info.twap_running {
        twap::stop(trade_id, &info)?;
        info = state::get_trade(trade_id).ok_or("unknown trade id")?;
        if info.remaining_sz <= 0.0 {
            return Err("the TWAP filled nothing; it is stopped and there is nothing to close".to_string());
        }
        amount = amount.signum() * to_lots(info.remaining_sz, info.lot);
    }
    let symbol = info.coin.clone();
    let requested = amount.unsigned_abs() as f64 * info.lot;
    let closes_whole_trade = requested >= info.remaining_sz - 1e-9;

    let plan = spot_close_plan(&symbol, requested, closes_whole_trade, limit)?;
    let (close_id, price, mut fill) = match &plan {
        // A perp: reduce-only takes care of oversized closes.
        None => place_order(&symbol, -amount, limit, true, 0.0)?,
        Some(SpotClose::Sell(sz)) => {
            place_order(&symbol, -to_lots(*sz, info.lot), limit, true, 0.0)?
        }
        Some(SpotClose::Unsellable { price, reason }) => {
            if !closes_whole_trade {
                return Err(format!("cannot close {requested} {symbol}: {reason}"));
            }
            return Ok(retire_as_dust(trade_id, &info, &symbol, *price, amount, reason));
        }
    };

    let closed_qty = fill.unsigned_abs() as f64 * info.lot;
    let direction = if info.is_buy { 1.0 } else { -1.0 };
    let mut profit = direction * (price - info.entry_price) * closed_qty;

    // The fills feed can index a fill a moment after the exchange reports
    // it. Read once, a missing fee was booked as zero and never again:
    // Zorro does not know the close order, so nothing polled it.
    settle_pending_close_fees(trade_id);
    let close = state::get_trade(close_id);
    let (fee, unindexed) = match close {
        Some(c) if c.entry_fee_final => (c.entry_fee, None),
        Some(c) => match settled_fees(c.oid, CLOSE_FEE_ATTEMPTS) {
            Some(fees) => (fees.usd, None),
            None => (0.0, Some(c.oid)),
        },
        None => (0.0, None),
    };
    state::add_close_fee(trade_id, fee);
    if let Some(oid) = unindexed {
        state::add_pending_close_fee(trade_id, oid);
    }
    let cost = -(state::get_trade(trade_id).map_or(fee, |t| t.total_fees())
        + trade_funding(&symbol, closed_qty));

    // Measured against what is left of the trade, not against the amount
    // asked for: a chunk can fill in full while the trade still holds more.
    let mut remaining = state::reduce_trade(trade_id, closed_qty);
    if let Some(oid) = unindexed {
        state::log_message(&format!(
            "trade {trade_id}: the fee of close order {oid} is not indexed yet; {}",
            if remaining > 0.0 {
                "it is added on a later poll"
            } else {
                "the trade is closed and was booked without it"
            }
        ));
    }
    // A whole-trade spot close can sell everything sellable and still leave
    // a sliver the exchange will not take. Retire it with the trade, or
    // Zorro retries a close that cannot fill for as long as it runs.
    if closes_whole_trade && remaining > 0.0 && matches!(plan, Some(SpotClose::Sell(_))) {
        state::log_message(&format!(
            "trade {trade_id}: {remaining} {symbol} left after the close cannot be sold; \
retired with the trade as lost ({})",
            DUST_NOTE
        ));
        profit += retired_profit(info.entry_price, remaining);
        state::reduce_trade(trade_id, remaining);
        remaining = 0.0;
        fill = -amount.abs();
    }
    // Flat now, so its stop has nothing left to protect.
    if remaining <= 0.0 {
        cancel_exits(&symbol, trade_id);
    }

    Ok(CloseOutcome { symbol, price, fill, profit, cost, fee, remaining })
}

/// How a spot close will be carried out.
enum SpotClose {
    /// Sell this size: capped at the balance, whole steps, over the minimum.
    Sell(f64),
    /// Nothing sellable. `price` values what is left for Zorro's P&L.
    Unsellable { price: f64, reason: String },
}

/// For a spot close, what can actually be sold; `None` for a perp, whose
/// close is reduce-only and needs none of this.
///
/// A spot close cannot sell what is not held, nor less than one size step,
/// nor less than $10. Each of those is a hard rejection, and Zorro answers
/// a rejected close by retrying it every few seconds for as long as it
/// runs -- one live run logged dozens of them. Sizing the close to what the
/// exchange will take, here, is what stops that.
fn spot_close_plan(
    symbol: &str,
    requested: f64,
    closes_whole_trade: bool,
    limit: f64,
) -> Result<Option<SpotClose>, String> {
    let plugin = state::get().ok_or("not logged in")?;
    runtime::get().block_on(async {
        let asset = resolve_asset(&plugin.info_client, symbol).await?;
        if asset.is_perp() {
            return Ok(None);
        }
        let held = spot_balance(&plugin.info_client, plugin.address, symbol).await?;
        // The minimum is checked against the price the order will carry,
        // which for a market sell sits under the bid by the slippage margin.
        let price = if limit > 0.0 {
            assets::round_price(limit, &asset, Rounding::passive(false))
        } else {
            marketable_price(&plugin.info_client, symbol, &asset, false, 0.05).await?
        };
        let sz = assets::spot_close_size(requested, held, asset.sz_decimals, closes_whole_trade);
        if assets::meets_minimum(sz, price) {
            return Ok(Some(SpotClose::Sell(sz)));
        }
        let reason = if sz <= 0.0 {
            format!("{held} held, under one size step")
        } else {
            format!(
                "{sz} is all that can be sold and is worth {:.2}, under the {} USDC minimum",
                sz * price,
                assets::MIN_ORDER_USD
            )
        };
        Ok(Some(SpotClose::Unsellable { price, reason }))
    })
}

/// Why retired coins are booked as worth nothing, for the log.
const DUST_NOTE: &str = "Hyperliquid sweeps unsellable spot balances from the wallet";

/// What Zorro is told a retired remainder earned: its entry cost, lost.
///
/// A spot balance under one size step can never be sold, and Hyperliquid
/// sweeps it away -- on testnet a leftover of nearly one PURR went within
/// minutes, with no fill, transfer or USDC in return. Booking it at market
/// instead told Zorro each PURR cycle cost far less than the account
/// lost. Only spot buys are retired, so the trade is always long.
fn retired_profit(entry_price: f64, qty: f64) -> f64 {
    -entry_price * qty
}

/// Marks the rest of a trade closed without an order, because no order for
/// it can fill. Zorro stops tracking the coins and books them as lost.
fn retire_as_dust(
    trade_id: i32,
    info: &state::TradeInfo,
    symbol: &str,
    price: f64,
    amount: i32,
    reason: &str,
) -> CloseOutcome {
    let qty = info.remaining_sz;
    state::log_message(&format!(
        "trade {trade_id}: retiring the last {qty} {symbol} unsold ({reason}); booked as lost ({})",
        DUST_NOTE
    ));
    state::reduce_trade(trade_id, qty);
    let total_fees = state::get_trade(trade_id).map_or(info.total_fees(), |t| t.total_fees());
    CloseOutcome {
        symbol: symbol.to_string(),
        price,
        fill: -amount.abs(),
        profit: retired_profit(info.entry_price, qty),
        cost: -total_fees,
        fee: 0.0,
        remaining: 0.0,
    }
}

/// Free balance of `symbol`'s base coin -- the most a spot sell can take.
async fn spot_balance(info: &InfoClient, address: alloy::primitives::Address, symbol: &str) -> Result<f64, String> {
    let spot_meta = info.spot_meta().await.map_err(|e| format!("spot_meta failed: {e}"))?;
    let pair = spot_meta
        .universe
        .iter()
        .find(|a| a.name == symbol)
        .ok_or_else(|| format!("{symbol} is not a spot pair"))?;
    let base = spot_meta
        .tokens
        .iter()
        .find(|t| t.index == pair.tokens[0])
        .ok_or_else(|| format!("no base token for {symbol}"))?;
    let balances = info
        .user_token_balances(address)
        .await
        .map_err(|e| format!("balance read failed: {e}"))?;
    Ok(balances.balances.iter().find(|b| b.coin == base.name).map_or(0.0, |b| {
        let total: f64 = b.total.parse().unwrap_or(0.0);
        let hold: f64 = b.hold.parse().unwrap_or(0.0);
        (total - hold).max(0.0)
    }))
}

/// What an order's fills cost in fees.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OrderFees {
    /// Every fee in USDC, whatever it was paid in. This is what Zorro books.
    pub usd: f64,
    /// The part paid in the coin bought, in that coin. The account received
    /// this much less than the order filled.
    pub in_base: f64,
}

/// How often a close asks for its fee: 9 tries, 250 ms apart, about 2 s.
/// Zorro waits only when the fills feed lags.
const CLOSE_FEE_ATTEMPTS: u32 = 9;

/// Adds the fees of this trade's earlier closes that the fills feed has
/// indexed since.
fn settle_pending_close_fees(zorro_id: i32) {
    let pending = state::get_trade(zorro_id).is_some_and(|t| !t.pending_close_oids.is_empty());
    if pending {
        state::settle_close_fees(zorro_id, |oid| order_fees(oid).map(|f| f.usd));
    }
}

/// Fees the exchange charged for order `oid`, summed over its fills.
/// `None` when the order has no fills in the feed yet -- a fill can be
/// acknowledged before it is indexed, so the caller retries rather than
/// booking zero.
pub fn order_fees(oid: u64) -> Option<OrderFees> {
    let plugin = state::get()?;
    let fills = runtime::get()
        .block_on(plugin.info_client.user_fills(plugin.address))
        .ok()?;
    let mut total = OrderFees { usd: 0.0, in_base: 0.0 };
    let mut seen = false;
    for fill in fills.iter().filter(|f| f.oid == oid) {
        let fee = fill.fee.parse::<f64>().unwrap_or(0.0);
        let px = fill.px.parse::<f64>().unwrap_or(0.0);
        let (usd, in_base) = fee_split(fee, px, &fill.fee_token);
        total.usd += usd;
        total.in_base += in_base;
        seen = true;
    }
    if seen { Some(total) } else { None }
}

/// `order_fees`, asking up to `attempts` times 250 ms apart while the fills
/// feed catches up. For a spot buy, whose size depends on the fee, and for
/// a close, whose fee Zorro books when the trade closes.
fn settled_fees(oid: u64, attempts: u32) -> Option<OrderFees> {
    for attempt in 0..attempts {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        if let Some(fees) = order_fees(oid) {
            return Some(fees);
        }
    }
    None
}

/// `(fee in USDC, fee in the traded coin)` for one fill.
///
/// Perps and spot sells pay in USDC. A spot buy pays in the coin bought,
/// and booking that number as USDC undercounted it by the coin's price:
/// a fee of 0.01 PURR went into Zorro as $0.01 rather than $0.05.
fn fee_split(fee: f64, px: f64, fee_token: &str) -> (f64, f64) {
    if fee_token == "USDC" {
        (fee, 0.0)
    } else {
        (fee * px, fee)
    }
}

/// Funding this trade has paid, pro-rated by its share of the position.
///
/// Hyperliquid reports funding per position, not per order, so a position
/// built from several Zorro trades would otherwise charge each of them the
/// whole amount. Spot has no funding and reports zero.
pub fn trade_funding(coin: &str, trade_sz: f64) -> f64 {
    let Some(plugin) = state::get() else { return 0.0 };
    // Spot pays no funding, so skip the round-trip that would find nothing.
    if matches!(state::cached_asset(coin), Some(asset) if !asset.is_perp()) {
        return 0.0;
    }
    let Ok(user_state) = runtime::get().block_on(plugin.info_client.user_state(plugin.address))
    else {
        return 0.0;
    };
    let Some(position) = user_state
        .asset_positions
        .iter()
        .find(|p| p.position.coin == coin)
    else {
        return 0.0;
    };
    let since_open: f64 = position.position.cum_funding.since_open.parse().unwrap_or(0.0);
    let position_sz = position.position.szi.parse::<f64>().unwrap_or(0.0).abs();
    prorate_funding(since_open, position_sz, trade_sz)
}

/// This trade's share of a position's funding. Split out so the rule can be
/// tested without a session.
fn prorate_funding(since_open: f64, position_sz: f64, trade_sz: f64) -> f64 {
    if position_sz <= 0.0 || trade_sz <= 0.0 {
        return 0.0;
    }
    // Capped at the whole amount: a close can report more size than the
    // position still shows once the reduce has settled.
    since_open * (trade_sz / position_sz).min(1.0)
}

#[cfg(test)]
mod fee_tests {
    use super::fee_split;

    #[test]
    fn a_usdc_fee_is_booked_as_is() {
        assert_eq!(fee_split(0.01, 5.0, "USDC"), (0.01, 0.0));
    }

    /// The undercount: 0.01 PURR at $5 is $0.05, not $0.01,
    /// and it also comes off the size the buy delivered.
    #[test]
    fn a_fee_paid_in_the_coin_is_priced_and_taken_off_the_size() {
        let (usd, in_base) = fee_split(0.01, 5.0, "PURR");
        assert!((usd - 0.05).abs() < 1e-9, "got {usd}");
        assert_eq!(in_base, 0.01);
    }
}

#[cfg(test)]
mod funding_tests {
    use super::prorate_funding;

    #[test]
    fn a_whole_position_pays_all_of_its_funding() {
        assert_eq!(prorate_funding(0.42, 1.5, 1.5), 0.42);
    }

    /// Two trades sharing one position must not each be charged the full
    /// amount -- that is double counting, not a rounding difference.
    #[test]
    fn trades_sharing_a_position_split_it() {
        let a = prorate_funding(0.40, 2.0, 1.5);
        let b = prorate_funding(0.40, 2.0, 0.5);
        assert!((a - 0.30).abs() < 1e-12, "got {a}");
        assert!((b - 0.10).abs() < 1e-12, "got {b}");
        assert!((a + b - 0.40).abs() < 1e-12);
    }

    #[test]
    fn a_closed_or_empty_position_pays_nothing() {
        assert_eq!(prorate_funding(0.42, 0.0, 1.0), 0.0);
        assert_eq!(prorate_funding(0.42, 1.0, 0.0), 0.0);
    }

    #[test]
    fn a_share_over_the_position_is_capped() {
        assert_eq!(prorate_funding(0.42, 1.0, 5.0), 0.42);
    }

    /// Funding received, not paid, keeps its sign through the split.
    #[test]
    fn received_funding_stays_negative() {
        assert!((prorate_funding(-0.20, 2.0, 1.0) + 0.10).abs() < 1e-12);
    }
}

/// Status of a tracked order: `(open_price, close_price, cost, profit,
/// fill_state)`; `fill_state` follows BrokerTrade's contract.
pub fn trade_status(zorro_id: i32) -> Option<(f64, f64, f64, f64, i32)> {
    let plugin = state::get()?;
    settle_pending_close_fees(zorro_id);
    let info = state::get_trade(zorro_id)?;

    if info.twap_id.is_some() {
        return twap::status(zorro_id, &info);
    }

    // -1 = completely closed. Hyperliquid reports a filled order as "filled"
    // forever, so the flag is the only way Zorro learns the trade is gone.
    if !info.closed {
        check_exits(zorro_id, &info);
    }
    let info = state::get_trade(zorro_id)?;
    if info.closed {
        // Costs survive the close: Zorro books them when it retires the trade.
        // A trade an exit order closed carries that exit's price and profit;
        // one Zorro closed itself was already booked through BrokerSell2.
        let (close, profit) = match info.exit_price {
            Some(px) => (px, info.exit_profit),
            None => (info.entry_price, 0.0),
        };
        return Some((info.entry_price, close, -info.total_fees(), profit, -1));
    }

    let status = runtime::get()
        .block_on(plugin.info_client.query_order_by_oid(plugin.address, info.oid))
        .ok()?;
    let order_state = status.order.as_ref().map(|o| o.status.clone());
    let open_sz = status.order.as_ref().and_then(|o| o.order.sz.parse::<f64>().ok());
    let all_filled = order_state.as_deref() == Some("filled");

    // Fees before sizes: a spot buy's fee is paid in the coin, and comes off
    // the size reported below. Until the order has filled completely, later
    // pieces bring more fees, so the lookup stays open.
    if !info.entry_fee_final && has_filled(order_state.as_deref(), open_sz, info.entry_sz) {
        if let Some(fees) = order_fees(info.oid) {
            state::book_entry_fees(zorro_id, fees.usd, fees.in_base, all_filled);
        }
    }
    if all_filled {
        state::fill_resting(zorro_id);
        if info.pending {
            place_deferred_exits(zorro_id);
        }
    }
    let info = state::get_trade(zorro_id)?;

    let close_price = asset_price(&info.coin).unwrap_or(info.entry_price);
    let direction = if info.is_buy { 1.0 } else { -1.0 };

    // fill_state is in lots, like BrokerBuy2's fill_amount.
    // filled_sz drives profit: an order still resting has none, so it must
    // not accrue P&L just because the market moved away from its limit.
    let (fill_state, filled_sz) = match order_state.as_deref() {
        // Testnet calls a just-placed order unknown for a moment, and an
        // order the exchange accepted is never forgotten: report the last
        // known state and ask again on the next poll. Reading unknown as
        // closed made Zorro drop a freshly resting limit order.
        None => last_known_fill(&info),
        // Report what is still open, not the original fill: partial
        // closes shrink the trade and Zorro tracks it by this number.
        Some("filled") => last_known_fill(&info),
        Some("canceled" | "rejected" | "marginCanceled") => (NAY - 1, 0.0),
        // Partly filled and still resting: what filled, less any fee taken
        // in the coin so far.
        Some(_) => {
            let remaining = open_sz.unwrap_or(info.entry_sz);
            let filled = (info.entry_sz - remaining - info.entry_fee_in_coin).max(0.0);
            (to_lots(filled, info.lot), filled)
        }
    };
    let profit = direction * (close_price - info.entry_price) * filled_sz;
    // pProfit is gross by contract ("without rollover and commission"), so
    // fees and funding go out through pCost instead. Negative is money paid.
    let fees = state::get_trade(zorro_id).map_or_else(|| info.total_fees(), |t| t.total_fees());
    let cost = -(fees + trade_funding(&info.coin, filled_sz));

    Some((info.entry_price, close_price, cost, profit, fill_state))
}

/// Whether an order in `state`, with `open_sz` of its `entry_sz` still
/// resting, has filled any of it -- and so has fees to look up.
fn has_filled(state: Option<&str>, open_sz: Option<f64>, entry_sz: f64) -> bool {
    match state {
        Some("filled") => true,
        None | Some("canceled" | "rejected" | "marginCanceled") => false,
        Some(_) => open_sz.is_some_and(|open| open < entry_sz),
    }
}

/// `(fill_state, filled_sz)` from what the plugin last knew of a trade:
/// nothing filled while it rests, else the size still open.
fn last_known_fill(info: &state::TradeInfo) -> (i32, f64) {
    if info.pending {
        (0, 0.0)
    } else {
        (to_lots(info.remaining_sz, info.lot), info.remaining_sz)
    }
}

#[cfg(test)]
mod unknown_order_tests {
    use super::*;

    fn trade(pending: bool) -> state::TradeInfo {
        state::TradeInfo {
            coin: "ETH".into(),
            oid: 1,
            is_buy: true,
            entry_price: 1264.0,
            entry_sz: 0.0119,
            remaining_sz: 0.0119,
            closed: false,
            entry_fee: 0.0,
            entry_fee_final: false,
            entry_fee_in_coin: 0.0,
            lot: state::DEFAULT_LOT,
            close_fees: 0.0,
            pending_close_oids: Vec::new(),
            stop_oid: None,
            tp_oid: None,
            exit_price: None,
            exit_profit: 0.0,
            deferred_stop: 0.0,
            deferred_tp: 0.0,
            pending,
            twap_id: None,
            twap_running: false,
        }
    }

    /// A close fee the feed had not indexed is added once it is, exactly
    /// once, while the others keep waiting.
    #[test]
    fn a_late_close_fee_is_added_once_it_turns_up() {
        let mut t = trade(true);
        t.close_fees = 0.01;
        t.pending_close_oids = vec![7, 8];
        t.settle_close_fees(|oid| (oid == 7).then_some(0.02));
        assert!((t.close_fees - 0.03).abs() < 1e-12);
        assert_eq!(t.pending_close_oids, vec![8]);
        t.settle_close_fees(|oid| (oid == 7).then_some(0.02));
        assert!((t.close_fees - 0.03).abs() < 1e-12, "7 must not be added twice");
        t.settle_close_fees(|_| Some(0.04));
        assert!((t.close_fees - 0.07).abs() < 1e-12);
        assert!(t.pending_close_oids.is_empty());
    }

    /// Only an order with something filled has fees to look up.
    #[test]
    fn looks_up_fees_once_anything_filled() {
        assert!(has_filled(Some("filled"), Some(0.0), 1.0));
        assert!(has_filled(Some("open"), Some(0.4), 1.0));
        assert!(!has_filled(Some("open"), Some(1.0), 1.0));
        assert!(!has_filled(Some("canceled"), Some(0.4), 1.0));
        assert!(!has_filled(None, None, 1.0));
    }

    /// A spot buy that rests, then fills in two pieces: the fee is paid in
    /// the coin, so what Zorro is told it holds is the size less that fee,
    /// and the lookup stays open until the order has filled completely.
    #[test]
    fn a_resting_spot_buy_is_held_net_of_its_coin_fee() {
        let mut t = trade(true);
        t.entry_sz = 10.0;
        t.remaining_sz = 10.0;
        t.book_entry_fees(0.02, 0.004, false); // first piece, still resting
        assert_eq!((t.entry_sz, t.remaining_sz, t.entry_fee_final), (10.0, 10.0, false));
        t.book_entry_fees(0.05, 0.01, true); // the rest filled
        t.fill_resting();
        assert!(!t.pending);
        assert!((t.remaining_sz - 9.99).abs() < 1e-12, "{}", t.remaining_sz);
        assert_eq!(t.entry_sz, t.remaining_sz);
        assert_eq!(t.entry_fee, 0.05);
        assert!(t.entry_fee_final);
        // A later poll changes nothing.
        t.fill_resting();
        assert!((t.remaining_sz - 9.99).abs() < 1e-12);
    }

    /// Filled at once but the fee not yet indexed: tracked gross, then
    /// corrected when the fee turns up.
    #[test]
    fn a_late_coin_fee_comes_off_a_filled_trade() {
        let mut t = trade(false);
        t.entry_sz = 10.0;
        t.remaining_sz = 10.0;
        t.book_entry_fees(0.05, 0.01, true);
        assert!((t.remaining_sz - 9.99).abs() < 1e-12);
        assert!((t.entry_sz - 9.99).abs() < 1e-12);
    }

    /// A fee in USDC (perps, spot sells) leaves the size alone.
    #[test]
    fn a_usdc_fee_leaves_the_size_alone() {
        let mut t = trade(true);
        t.book_entry_fees(0.01, 0.0, true);
        t.fill_resting();
        assert_eq!(t.remaining_sz, 0.0119);
    }

    /// A resting order the exchange has not indexed yet stays pending.
    #[test]
    fn an_unknown_resting_order_stays_pending() {
        assert_eq!(last_known_fill(&trade(true)), (0, 0.0));
    }

    /// A filled trade keeps reporting its open size, never -1 (closed).
    #[test]
    fn an_unknown_filled_trade_stays_open() {
        assert_eq!(last_known_fill(&trade(false)), (1190, 0.0119));
    }
}

/// Whether the account runs in a mode where spot USDC backs the perps
/// (`unifiedAccount`, `portfolioMargin`). Asked once per address: the mode
/// rarely changes, and BrokerAccount is polled constantly. A failed query
/// is not remembered, so it is asked again next time.
fn is_unified(plugin: &state::PluginState) -> bool {
    static MODE: std::sync::Mutex<Option<(String, bool)>> = std::sync::Mutex::new(None);
    let address = format!("{:#x}", plugin.address);
    if let Some((known, unified)) = MODE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        if *known == address {
            return *unified;
        }
    }
    let body = format!(r#"{{"type":"userAbstraction","user":"{address}"}}"#);
    let Ok(reply) = runtime::get().block_on(plugin.info_client.http_client.post("/info", body)) else {
        return false;
    };
    let unified = unified_mode(&reply);
    *MODE.lock().unwrap_or_else(|e| e.into_inner()) = Some((address, unified));
    unified
}

/// Reads a `userAbstraction` reply, a bare JSON string such as
/// `"unifiedAccount"`.
fn unified_mode(reply: &str) -> bool {
    matches!(reply.trim().trim_matches('"'), "unifiedAccount" | "portfolioMargin")
}

/// `(balance, trade_val)` from the raw figures. Zorro's balance is cash and
/// trade value is open P&L, so equity is their sum.
///
/// - Unified: one USDC balance, shown in spot, backs everything. The perp
///   account value is a slice of it (spot "hold") plus open P&L, so adding
///   it to spot counted the margin twice: measured on testnet, the
///   balance read high by the margin held, and higher still with a
///   position open.
/// - Classic: spot and perp are separate wallets. Perp account value
///   includes open P&L, so only its cash part goes into the balance.
fn combine_balances(unified: bool, spot_usdc: f64, perp_value: f64, unrealized: f64) -> (f64, f64) {
    if unified {
        (spot_usdc, unrealized)
    } else {
        (spot_usdc + perp_value - unrealized, unrealized)
    }
}

#[cfg(test)]
mod balance_tests {
    use super::*;

    /// Spot cash with a perp open: the perp account value is not added.
    #[test]
    fn a_unified_account_counts_its_margin_once() {
        let (balance, trade_val) = combine_balances(true, 1000.0, 30.0, 0.5);
        assert_eq!(balance, 1000.0);
        assert_eq!(trade_val, 0.5);
    }

    #[test]
    fn a_classic_account_adds_its_perp_cash() {
        let (balance, trade_val) = combine_balances(false, 100.0, 50.5, 0.5);
        assert!((balance - 150.0).abs() < 1e-9, "open P&L is trade value, not cash: {balance}");
        assert_eq!(trade_val, 0.5);
    }

    #[test]
    fn reads_the_abstraction_reply() {
        assert!(unified_mode("\"unifiedAccount\""));
        assert!(unified_mode("\"portfolioMargin\"\n"));
        assert!(!unified_mode("\"disabled\""));
        assert!(!unified_mode("\"dexAbstraction\""));
        assert!(!unified_mode("null"));
    }
}

/// `(balance, trade_val, margin_val)` for `BrokerAccount`: cash, open P&L,
/// and margin in use, which is what limits further trading. How spot and
/// perp figures combine depends on the account mode; see `combine_balances`.
pub fn account_balance() -> Option<(f64, f64, f64)> {
    let plugin = state::get()?;
    let unified = is_unified(plugin);
    let (state_resp, token_resp) = runtime::get().block_on(async {
        let a = plugin.info_client.user_state(plugin.address).await;
        let b = plugin.info_client.user_token_balances(plugin.address).await;
        (a, b)
    });

    let spot_usdc = token_resp
        .ok()
        .and_then(|r| {
            r.balances
                .iter()
                .find(|b| b.coin == "USDC")
                .and_then(|b| b.total.parse::<f64>().ok())
        })
        .unwrap_or(0.0);

    let Ok(user_state) = state_resp else {
        // perp account unreadable -- a spot-only balance is still useful
        return Some((spot_usdc, 0.0, 0.0));
    };
    let account_value: f64 = user_state.margin_summary.account_value.parse().unwrap_or(0.0);
    let margin_used: f64 = user_state
        .margin_summary
        .total_margin_used
        .parse()
        .unwrap_or(0.0);
    let unrealized: f64 = user_state
        .asset_positions
        .iter()
        .filter_map(|p| p.position.unrealized_pnl.parse::<f64>().ok())
        .sum();

    let (balance, trade_val) = combine_balances(unified, spot_usdc, account_value, unrealized);
    Some((balance, trade_val, margin_used))
}

/// Net position for `symbol`, read from Hyperliquid rather than Zorro's
/// process-local bookkeeping, so it survives a restart. Backs GET_POSITION.
///
/// **Signed**: a perp short is negative. Spot holdings cannot go below zero.
/// `0.0` (not `None`) means "no position".
pub fn net_position(symbol: &str) -> Option<f64> {
    let plugin = state::get()?;
    let asset = runtime::get()
        .block_on(resolve_asset(&plugin.info_client, symbol))
        .ok()?;

    if asset.is_perp() {
        let user_state = runtime::get()
            .block_on(plugin.info_client.user_state(plugin.address))
            .ok()?;
        return Some(
            user_state
                .asset_positions
                .iter()
                .find(|p| p.position.coin == symbol)
                .and_then(|p| p.position.szi.parse::<f64>().ok())
                .unwrap_or(0.0),
        );
    }

    // spot: the held quantity of the pair's base token
    let spot_meta = runtime::get().block_on(plugin.info_client.spot_meta()).ok()?;
    let pair = spot_meta.universe.iter().find(|a| a.name == symbol)?;
    let base_token = spot_meta.tokens.iter().find(|t| t.index == pair.tokens[0])?;
    let balances = runtime::get()
        .block_on(plugin.info_client.user_token_balances(plugin.address))
        .ok()?;
    Some(
        balances
            .balances
            .iter()
            .find(|b| b.coin == base_token.name)
            .and_then(|b| b.total.parse::<f64>().ok())
            .unwrap_or(0.0),
    )
}

/// Margin a single lot ties up, for `BrokerAsset`. Spot posts the full
/// notional; a perp posts notional divided by its leverage.
pub fn margin_cost_per_lot(symbol: &str, price: f64) -> f64 {
    let default = price * state::DEFAULT_LOT;
    let Some(plugin) = state::get() else {
        return default;
    };
    let Ok(asset) = runtime::get().block_on(resolve_asset(&plugin.info_client, symbol)) else {
        return default;
    };
    let notional_per_lot = price * asset.lot_size();
    if !asset.is_perp() {
        return notional_per_lot;
    }
    let leverage = current_leverage(symbol).unwrap_or(1).max(1);
    notional_per_lot / leverage as f64
}

/// Leverage Hyperliquid has configured for this account on `symbol`.
///
/// Read from `active_asset_data`, which reports the setting whether or not
/// a position is open -- the clearinghouse state lists only open positions,
/// so sizing the first entry after a leverage change would use the default.
/// Cached, because `BrokerAsset` asks on every call.
fn current_leverage(symbol: &str) -> Option<u32> {
    if let Some(cached) = state::cached_leverage(symbol) {
        return Some(cached);
    }
    let plugin = state::get()?;
    let data = runtime::get()
        .block_on(
            plugin
                .info_client
                .active_asset_data(plugin.address, symbol.to_string()),
        )
        .ok()?;
    state::cache_leverage(symbol, data.leverage.value);
    Some(data.leverage.value)
}

/// Sets leverage for a perp. Backs Zorro's SET_LEVERAGE.
///
/// Returns whether anything changed on the exchange: spot accepts 1x as a
/// no-op, which is not worth a log line before every order.
pub fn set_leverage(symbol: &str, leverage: u32) -> Result<bool, String> {
    let plugin = state::get().ok_or("not logged in")?;
    if leverage == 0 {
        return Err("leverage must be at least 1".to_string());
    }
    // Zorro repeats the same value before every order; one that is
    // already set needs no request.
    if state::cached_leverage(symbol) == Some(leverage) {
        return Ok(false);
    }
    let response = runtime::get().block_on(async {
        let asset = resolve_asset(&plugin.info_client, symbol).await?;
        // Zorro sends this before every order, spot included. Spot is
        // always 1x, so accept that quietly and only object to real
        // leverage being asked of an unleveraged asset.
        if !asset.is_perp() {
            return if leverage <= 1 {
                Ok(None)
            } else {
                Err(format!("{symbol} is spot and cannot use {leverage}x"))
            };
        }
        if leverage > asset.max_leverage {
            return Err(format!(
                "leverage {leverage} exceeds the maximum of {} for {symbol}",
                asset.max_leverage
            ));
        }
        plugin
            .exchange_client
            .update_leverage(leverage, symbol, true, None) // cross margin
            .await
            .map(Some)
            .map_err(|e| format!("update_leverage failed: {e}"))
    })?;

    match response {
        None => Ok(false), // spot: nothing to set
        Some(ExchangeResponseStatus::Err(e)) => Err(format!("leverage rejected: {e}")),
        Some(ExchangeResponseStatus::Ok(_)) => {
            state::cache_leverage(symbol, leverage);
            Ok(true)
        }
    }
}

/// Applies a SET_LEVERAGE that came with no SET_SYMBOL to the asset of the
/// order about to be placed -- Zorro sends one before every order. `Ok`
/// with the leverage set, if one was waiting and changed anything.
pub fn apply_leverage_request(symbol: &str) -> Result<Option<u32>, String> {
    let Some(leverage) = state::take_leverage_request() else {
        return Ok(None);
    };
    match set_leverage(symbol, leverage) {
        Ok(true) => Ok(Some(leverage)),
        Ok(false) => Ok(None),
        Err(e) => Err(format!("{leverage}x on {symbol}: {e}")),
    }
}

/// Daily funding per lot as Zorro's `(RollLong, RollShort)` for a perp;
/// `(0, 0)` for spot or when the rate cannot be read.
///
/// Zorro books a positive roll as money received. Hyperliquid's rate is
/// hourly and a positive one means longs pay shorts, so a long's roll is
/// the negated daily rate times the notional of one lot.
pub fn rollover_per_lot(symbol: &str) -> (f64, f64) {
    match (perp_funding(symbol), lot_size(symbol)) {
        (Some((rate, oracle)), Ok(lot)) => roll_per_lot(rate, oracle, lot),
        _ => (0.0, 0.0),
    }
}

/// The sign and scale rule of `rollover_per_lot`, apart from the network.
fn roll_per_lot(hourly_rate: f64, oracle_px: f64, lot: f64) -> (f64, f64) {
    let daily = hourly_rate * 24.0 * oracle_px * lot;
    (-daily, daily)
}

/// `(hourly funding rate, oracle price)` for a perp, from a snapshot of the
/// whole perp universe refreshed at most once a minute. `None` for spot,
/// which has no funding and is absent from the perp universe.
fn perp_funding(symbol: &str) -> Option<(f64, f64)> {
    if let Some(cached) = state::cached_funding(symbol) {
        return cached;
    }
    let plugin = state::get()?;
    let (meta, contexts) = runtime::get()
        .block_on(plugin.info_client.meta_and_asset_contexts())
        .ok()?;
    let rates = meta
        .universe
        .iter()
        .zip(contexts.iter())
        .filter_map(|(asset, ctx)| {
            let rate = ctx.funding.parse::<f64>().ok()?;
            let oracle = ctx.oracle_px.parse::<f64>().ok()?;
            Some((asset.name.clone(), (rate, oracle)))
        })
        .collect::<std::collections::HashMap<_, _>>();
    let found = rates.get(symbol).copied();
    state::cache_funding(rates);
    found
}

#[cfg(test)]
mod roll_tests {
    use super::{lot_amount_matches, roll_per_lot, AMOUNT_SCALE};

    /// Zorro sends LotAmount at float precision; that must still match,
    /// and the other lot size must not.
    #[test]
    fn a_lot_amount_matches_at_float_precision_only() {
        let fine = 1.0 / AMOUNT_SCALE;
        assert!(lot_amount_matches(0.000009999999747378752, fine));
        assert!(lot_amount_matches(1.0, 1.0));
        assert!(!lot_amount_matches(1.0, fine));
        assert!(!lot_amount_matches(fine, 1.0));
        assert!(!lot_amount_matches(0.0001, fine));
    }

    /// ETH at $2,000 with 0.00125% an hour: a coin costs a long $0.60 a
    /// day, and a lot is 1/AMOUNT_SCALE of a coin.
    #[test]
    fn a_positive_rate_charges_longs_and_pays_shorts() {
        let (long, short) = roll_per_lot(0.0000125, 2000.0, 1.0 / AMOUNT_SCALE);
        let per_coin = 0.6;
        assert!((long + per_coin / AMOUNT_SCALE).abs() < 1e-15, "got {long}");
        assert!((short - per_coin / AMOUNT_SCALE).abs() < 1e-15, "got {short}");
    }

    #[test]
    fn a_negative_rate_pays_longs() {
        let (long, short) = roll_per_lot(-0.00001, 3000.0, 1.0 / AMOUNT_SCALE);
        assert!(long > 0.0 && short < 0.0);
    }

    #[test]
    fn no_rate_no_roll() {
        assert_eq!(roll_per_lot(0.0, 2000.0, 1.0 / AMOUNT_SCALE), (-0.0, 0.0));
    }
}

/// What `BrokerAsset` reports: `(ask, ask - bid)`, as its contract asks.
///
/// From the live feed when it has a book for `symbol`. Otherwise the mid
/// over HTTP with no spread, which is what every poll used to return.
#[cfg(test)]
pub fn quote(symbol: &str) -> Option<(f64, f64)> {
    quote_why(symbol).ok()
}

/// [`quote`], or why there is no price.
pub fn quote_why(symbol: &str) -> Result<(f64, f64), String> {
    crate::feed::maintain();
    for line in crate::feed::take_log() {
        state::log_message(&line);
    }
    if let Some(book) = crate::feed::book(symbol) {
        return Ok((book.ask, book.ask - book.bid));
    }
    asset_price_why(symbol).map(|mid| (mid, 0.0))
}

/// Mid price of `symbol`: from the live feed while it is up, else over
/// HTTP via `all_mids`.
pub fn asset_price(symbol: &str) -> Option<f64> {
    asset_price_why(symbol).ok()
}

/// [`asset_price`], or why there is none.
pub fn asset_price_why(symbol: &str) -> Result<f64, String> {
    if let Some(mid) = crate::feed::mid(symbol) {
        return Ok(mid);
    }
    let plugin = state::get().ok_or("not logged in")?;
    let mut held = MIDS.lock().unwrap_or_else(|e| e.into_inner());
    let fresh = held
        .as_ref()
        .is_some_and(|(at, mainnet, _)| at.elapsed() < MIDS_TTL && *mainnet == plugin.mainnet);
    if !fresh {
        let mids = runtime::get()
            .block_on(plugin.info_client.all_mids())
            .map_err(|e| format!("live feed down, and the price request failed: {e}"))?;
        *held = Some((std::time::Instant::now(), plugin.mainnet, mids));
    }
    let mid = held
        .as_ref()
        .and_then(|h| h.2.get(symbol))
        .ok_or_else(|| format!("the exchange lists no price for {symbol}"))?;
    mid.parse()
        .map_err(|_| format!("the exchange's price for {symbol} is not a number: {mid}"))
}

/// What BrokerAsset last said about each symbol's missing price. Zorro
/// asks every tick: an outage is told once with its reason, again only if
/// the reason changes, and its end once.
static PRICE_TROUBLE: std::sync::Mutex<Option<std::collections::HashMap<String, String>>> =
    std::sync::Mutex::new(None);

/// The line to log for `symbol` after a price request, if any.
pub fn price_line(symbol: &str, outcome: Result<(), &str>) -> Option<String> {
    let mut held = PRICE_TROUBLE.lock().unwrap_or_else(|e| e.into_inner());
    let trouble = held.get_or_insert_with(std::collections::HashMap::new);
    match outcome {
        Ok(()) => trouble
            .remove(symbol)
            .map(|_| format!("BrokerAsset({symbol}): price available again, trading {symbol} resumes")),
        Err(why) => {
            if trouble.get(symbol).map(String::as_str) == Some(why) {
                return None;
            }
            trouble.insert(symbol.to_string(), why.to_string());
            Some(format!(
                "!! BrokerAsset({symbol}): price unavailable, TRADING {symbol} STOPPED: {why} (said once until it changes)"
            ))
        }
    }
}

/// How long one `all_mids` answer serves while the live feed is down.
/// Zorro asks for every asset each tick; a second old is still that tick.
const MIDS_TTL: std::time::Duration = std::time::Duration::from_secs(1);

/// The last `all_mids` answer, when it was taken, and on which network.
static MIDS: std::sync::Mutex<Option<(std::time::Instant, bool, std::collections::HashMap<String, String>)>> =
    std::sync::Mutex::new(None);

/// Historical candles for `symbol`, newest first (BrokerHistory2 contract).
///
/// The window is clamped to the present. Zorro asks for a range that can end
/// after the last closed bar, and may leave `end_ole` at 0 to mean "up to
/// now"; both used to be converted straight through, so the span was measured
/// back from a time that has not happened yet. Only the sliver overlapping
/// real data held candles, which is how a 203-bar lookback returned one bar
/// and left Zorro with an unfillable price series.
pub fn history(
    symbol: &str,
    start_ole: f64,
    end_ole: f64,
    n_tick_minutes: i32,
    n_ticks: i32,
) -> Option<Vec<T6>> {
    let plugin = state::get()?;
    let (interval_minutes, interval) = interval_for_minutes(n_tick_minutes);
    let step_ms = interval_minutes as i64 * 60_000;
    let bar_ms = n_tick_minutes.max(1) as i64 * 60_000;
    let span_ms = n_ticks.max(1) as i64 * bar_ms;

    let (start_ms, end_ms) = history_window(start_ole, end_ole, span_ms, now_unix_millis());

    let candles = runtime::get().block_on(plugin.info_client.candles_snapshot(
        symbol.to_string(),
        interval.to_string(),
        start_ms as u64,
        end_ms as u64,
    ));
    let mut candles = match candles {
        Ok(candles) => candles,
        Err(e) => {
            state::log_message(&format!("history({symbol} {interval}): request failed: {e}"));
            return None;
        }
    };

    let received = candles.len();
    candles.sort_by_key(|c| c.time_open);
    let traded: Vec<Bar> = candles.iter().map(Bar::from_candle).collect();
    // The window may open with quiet bars, or have no trades at all; they
    // are filled from the last close before it, if there is one.
    let first_open = (start_ms + step_ms - 1).div_euclid(step_ms) * step_ms;
    let mut seeded = traded.clone();
    if traded.first().map_or(true, |b| b.open_ms > first_open) {
        if let Some(close) = last_close_before(plugin, symbol, interval, step_ms, start_ms) {
            seeded.insert(0, Bar::quiet(first_open, close));
        }
    }
    let mut bars = fill_quiet_bars(&seeded, step_ms, end_ms);
    let filled = bars.len() - traded.len();
    bars.reverse(); // oldest-first -> newest-first
    bars.truncate(n_ticks.max(0) as usize);
    // Logged because a short history is silent on Zorro's side until the
    // lookback fails, and the window is the only thing that explains it.
    state::log_message(&format!(
        "history({symbol} {interval}): asked {n_ticks} bars in {start_ole:.5}..{end_ole:.5}, used {start_ms}..{end_ms}, got {received}, filled {filled} quiet, returning {}",
        bars.len()
    ));
    // Long quiet stretches are still worth knowing about, even filled: the
    // filled bars carry no price movement, and if the candles were merely
    // behind rather than quiet, the price they hold is old.
    let opens: Vec<i64> = traded.iter().rev().map(|b| b.open_ms).collect();
    let note = if filled > 0 { "; filled with flat bars at the last close" } else { "" };
    for problem in history_problems(&opens, end_ms, bar_ms) {
        state::log_message(&format!("history({symbol} {interval}): {problem}{note}"));
    }
    Some(bars.into_iter().map(|b| b.to_t6(step_ms)).collect())
}

/// Close of the last bar of `interval` that ended before `before_ms`,
/// looked for over the 5000 bars before it (Hyperliquid's most per
/// request; three and a half days of 1-minute bars). Bars of the same
/// interval end before the window starts, so nothing after it leaks in.
fn last_close_before(
    plugin: &state::PluginState,
    symbol: &str,
    interval: &str,
    step_ms: i64,
    before_ms: i64,
) -> Option<f32> {
    let from = before_ms - 5000 * step_ms;
    let candles = runtime::get()
        .block_on(plugin.info_client.candles_snapshot(
            symbol.to_string(),
            interval.to_string(),
            from.max(0) as u64,
            before_ms as u64,
        ))
        .ok()?;
    candles
        .iter()
        .filter(|c| (c.time_open as i64) + step_ms <= before_ms)
        .max_by_key(|c| c.time_open)
        .and_then(|c| c.close.parse().ok())
}

/// One candle, as far as Zorro needs it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Bar {
    open_ms: i64,
    open: f32,
    high: f32,
    low: f32,
    close: f32,
    volume: f32,
}

impl Bar {
    fn from_candle(c: &CandlesSnapshotResponse) -> Self {
        let parse = |s: &str| s.parse::<f32>().unwrap_or(0.0);
        Bar {
            open_ms: c.time_open as i64,
            open: parse(&c.open),
            high: parse(&c.high),
            low: parse(&c.low),
            close: parse(&c.close),
            volume: parse(&c.vlm),
        }
    }

    /// A bar in which nothing traded: flat at the last close, no volume.
    fn quiet(open_ms: i64, close: f32) -> Self {
        Bar { open_ms, open: close, high: close, low: close, close, volume: 0.0 }
    }

    /// Stamped with its close, as Zorro expects; Hyperliquid's close time is
    /// the last millisecond of the bar.
    fn to_t6(self, step_ms: i64) -> T6 {
        T6 {
            time: unix_millis_to_ole(self.open_ms + step_ms - 1),
            f_high: self.high,
            f_low: self.low,
            f_open: self.open,
            f_close: self.close,
            f_val: 0.0,
            f_vol: self.volume,
        }
    }
}

/// `traded` (oldest first, one bar per interval that had trades) with a
/// flat bar at the last close for every interval without any, between
/// them and after the newest up to the last one closed by `end_ms`.
///
/// Hyperliquid has no candle for an interval without trades. Zorro builds
/// one bar timeline across every asset loaded, so a quiet pair's missing
/// bars ended the lookback where it stopped trading and made the bars jump
/// to the present. A real market that does not trade has not moved, so
/// the last close is its price. Nothing is filled before the first bar:
/// there is no price to fill with.
fn fill_quiet_bars(traded: &[Bar], step_ms: i64, end_ms: i64) -> Vec<Bar> {
    let mut out = Vec::with_capacity(traded.len());
    for (i, bar) in traded.iter().enumerate() {
        out.push(*bar);
        let next_open = match traded.get(i + 1) {
            Some(next) => next.open_ms,
            // after the newest: only bars that have closed by the end
            None => (end_ms - step_ms + 1).div_euclid(step_ms) * step_ms + step_ms,
        };
        let mut t = bar.open_ms + step_ms;
        while t < next_open {
            out.push(Bar::quiet(t, bar.close));
            t += step_ms;
        }
    }
    out
}

/// What is wrong with bars opening at `opens_newest_first` for a window
/// ending at `end_ms`: no bars, the newest ending well before the window
/// does, and holes between bars. Lag and holes count from 30 minutes or 10
/// bars, whichever is longer, so a market skipping a quiet minute passes.
fn history_problems(opens_newest_first: &[i64], end_ms: i64, bar_ms: i64) -> Vec<String> {
    let limit = (10 * bar_ms).max(30 * 60_000);
    let minutes = |ms: i64| ms / 60_000;
    let mut problems = Vec::new();
    let Some(&newest) = opens_newest_first.first() else {
        problems.push(format!(
            "no bars in the window ending {}; the market may not have traded in it",
            utc_hhmm(end_ms)
        ));
        return problems;
    };
    let behind = end_ms - (newest + bar_ms);
    if behind >= limit {
        problems.push(format!(
            "out of date: the newest bar ends {} min before the time asked for, {}; \
             Hyperliquid's candles may be behind, or the market has not traded since",
            minutes(behind),
            utc_hhmm(end_ms)
        ));
    }
    let widest = opens_newest_first
        .windows(2)
        .map(|w| (w[0] - w[1] - bar_ms, w[1] + bar_ms, w[0]))
        .max_by_key(|&(missing, _, _)| missing);
    if let Some((missing, from, to)) = widest.filter(|&(missing, _, _)| missing >= limit) {
        problems.push(format!(
            "{} min of bars missing, from {} to {}",
            minutes(missing),
            utc_hhmm(from),
            utc_hhmm(to)
        ));
    }
    problems
}

/// `HH:MM UTC` of a Unix millisecond time.
fn utc_hhmm(unix_ms: i64) -> String {
    let minute_of_day = unix_ms.div_euclid(60_000).rem_euclid(1440);
    format!("{:02}:{:02} UTC", minute_of_day / 60, minute_of_day % 60)
}

/// The millisecond window to request, in `(start, end)`.
///
/// `end` never runs past `now`: a request for candles that do not exist yet
/// comes back empty rather than erroring, so an unclamped end silently
/// starves the series. `start` prefers Zorro's own range start and falls back
/// to counting `span_ms` back from the end when Zorro leaves it unset, which
/// it is free to do.
fn history_window(start_ole: f64, end_ole: f64, span_ms: i64, now_ms: i64) -> (i64, i64) {
    let requested_end = ole_to_unix_millis(end_ole);
    let end_ms = if requested_end <= 0 {
        now_ms
    } else {
        requested_end.min(now_ms)
    };
    let requested_start = ole_to_unix_millis(start_ole);
    let span_start = end_ms - span_ms;
    let start_ms = if requested_start <= 0 || requested_start > end_ms {
        span_start
    } else {
        requested_start.min(span_start)
    };
    (start_ms.max(0), end_ms)
}

fn now_unix_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}


/// Closest Hyperliquid candle interval not longer than the requested bar
/// length, as `(minutes, name)`.
fn interval_for_minutes(minutes: i32) -> (i32, &'static str) {
    const STEPS: &[(i32, &str)] = &[
        (1, "1m"),
        (3, "3m"),
        (5, "5m"),
        (15, "15m"),
        (30, "30m"),
        (60, "1h"),
        (120, "2h"),
        (240, "4h"),
        (480, "8h"),
        (720, "12h"),
        (1440, "1d"),
    ];
    STEPS
        .iter()
        .rev()
        .find(|(step, _)| minutes >= *step)
        .copied()
        .unwrap_or((1, "1m"))
}

/// OLE date -> Unix ms (OLE day 0 = 1899-12-30; epoch is 25569 days later).
fn ole_to_unix_millis(ole: f64) -> i64 {
    ((ole - 25569.0) * 86_400_000.0).round() as i64
}

fn unix_millis_to_ole(unix_millis: i64) -> f64 {
    unix_millis as f64 / 86_400_000.0 + 25569.0
}

#[cfg(test)]
mod fill_quiet_bars_tests {
    use super::{fill_quiet_bars, Bar};

    const MIN: i64 = 60_000;
    const T0: i64 = 1_794_700_800_000; // 00:00 UTC

    fn traded(minute: i64, close: f32) -> Bar {
        Bar { open_ms: T0 + minute * MIN, open: close - 0.5, high: close + 1.0, low: close - 1.0, close, volume: 3.0 }
    }

    fn opens(bars: &[Bar]) -> Vec<i64> {
        bars.iter().map(|b| (b.open_ms - T0) / MIN).collect()
    }

    /// The live failure: PURR did not trade for 44 minutes, and Zorro's
    /// lookback broke there. Every minute must have a bar.
    #[test]
    fn a_hole_between_trades_is_filled_at_the_last_close() {
        let bars = fill_quiet_bars(&[traded(0, 4.5), traded(4, 4.6)], MIN, T0 + 5 * MIN);
        assert_eq!(opens(&bars), vec![0, 1, 2, 3, 4]);
        for quiet in &bars[1..4] {
            assert_eq!(*quiet, Bar::quiet(quiet.open_ms, 4.5));
            assert_eq!(quiet.volume, 0.0);
        }
        assert_eq!(bars[4], traded(4, 4.6), "real bars are untouched");
    }

    /// No trades since minute 2, asked up to 06:30 into minute 6: bars for
    /// minutes 3, 4 and 5, which have closed; not for 6, still open.
    #[test]
    fn quiet_minutes_after_the_last_trade_are_filled_up_to_the_end() {
        let end = T0 + 6 * MIN + 30_000;
        let bars = fill_quiet_bars(&[traded(0, 4.5), traded(2, 4.7)], MIN, end);
        assert_eq!(opens(&bars), vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(bars[5], Bar::quiet(T0 + 5 * MIN, 4.7));
    }

    /// An end exactly on a bar boundary: the bar ending there has closed.
    #[test]
    fn a_bar_ending_exactly_at_the_end_counts_as_closed() {
        let bars = fill_quiet_bars(&[traded(0, 4.5)], MIN, T0 + 3 * MIN);
        assert_eq!(opens(&bars), vec![0, 1, 2]);
    }

    #[test]
    fn an_unbroken_or_empty_history_is_left_alone() {
        let unbroken = [traded(0, 1.0), traded(1, 2.0), traded(2, 3.0)];
        assert_eq!(fill_quiet_bars(&unbroken, MIN, T0 + 3 * MIN), unbroken.to_vec());
        // the newest still open: nothing after it
        assert_eq!(fill_quiet_bars(&unbroken, MIN, T0 + 2 * MIN + 1), unbroken.to_vec());
        assert!(fill_quiet_bars(&[], MIN, T0).is_empty());
    }

    #[test]
    fn longer_bars_fill_in_their_own_steps() {
        let hour = 60 * MIN;
        let bars = fill_quiet_bars(&[traded(0, 4.5), traded(180, 4.6)], hour, T0 + 4 * hour);
        assert_eq!(opens(&bars), vec![0, 60, 120, 180]);
    }

    /// Zorro reads a bar by its close: the last millisecond of the bar, as
    /// Hyperliquid's own close times.
    #[test]
    fn a_bar_is_stamped_with_its_close() {
        let t6 = Bar::quiet(T0, 4.5).to_t6(MIN);
        assert_eq!(super::ole_to_unix_millis(t6.time), T0 + MIN - 1);
    }
}

#[cfg(test)]
mod history_problem_tests {
    use super::history_problems;

    const MIN: i64 = 60_000;
    // 03:18 UTC
    const END: i64 = 1_794_700_800_000 + (3 * 60 + 18) * MIN;

    /// Opens of `count` one-minute bars, newest first, the newest ending at `last_end`.
    fn bars(last_end: i64, count: i64) -> Vec<i64> {
        (1..=count).map(|i| last_end - i * MIN).collect()
    }

    #[test]
    fn current_unbroken_bars_are_fine() {
        assert!(history_problems(&bars(END, 50), END, MIN).is_empty());
        // the newest bar still open, a few minutes of lag, a quiet minute
        let mut opens = bars(END - 5 * MIN, 50);
        opens.remove(10);
        assert!(history_problems(&opens, END, MIN).is_empty());
    }

    #[test]
    fn no_bars_at_all_is_reported() {
        let problems = history_problems(&[], END, MIN);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].starts_with("no bars"), "{}", problems[0]);
    }

    /// The testnet failure: a pair with no trades for two hours.
    #[test]
    fn bars_that_stop_short_are_out_of_date() {
        let problems = history_problems(&bars(END - 121 * MIN, 50), END, MIN);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("121 min before"), "{}", problems[0]);
        assert!(problems[0].contains("03:18 UTC"), "{}", problems[0]);
    }

    #[test]
    fn a_hole_between_bars_is_reported_with_where_it_is() {
        let mut opens = bars(END, 20);
        opens.extend(bars(END - 20 * MIN - 121 * MIN, 30));
        let problems = history_problems(&opens, END, MIN);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0], "121 min of bars missing, from 00:57 UTC to 02:58 UTC");
    }

    /// The limit grows with the bar, so hourly bars are not held to 30 minutes.
    #[test]
    fn the_limit_is_at_least_ten_bars() {
        let hour = 60 * MIN;
        let opens: Vec<i64> = (1..=20).map(|i| END - 2 * hour - i * hour).collect();
        assert!(history_problems(&opens, END, hour).is_empty());
        assert_eq!(history_problems(&opens, END + 9 * hour, hour).len(), 1);
    }
}

#[cfg(test)]
mod history_window_tests {
    use super::{history_window, unix_millis_to_ole};

    const NOW: i64 = 1_793_527_380_000;
    const SPAN: i64 = 203 * 60_000;

    /// The live failure: Zorro asked for a range ending ahead of the last
    /// closed bar, so every candle in the window was still in the future and
    /// 203 bars of lookback came back as one.
    #[test]
    fn a_window_ending_in_the_future_is_pulled_back_to_now() {
        let future = unix_millis_to_ole(NOW + SPAN);
        let (start, end) = history_window(0.0, future, SPAN, NOW);
        assert_eq!(end, NOW, "end should not outrun the present");
        assert_eq!(start, NOW - SPAN, "a full span should still be asked for");
    }

    /// Zorro may leave the end unset to mean "up to now". Converting that 0
    /// gives a large negative instant, which the request casts to an enormous
    /// unsigned end time.
    #[test]
    fn an_unset_end_means_now() {
        let (start, end) = history_window(0.0, 0.0, SPAN, NOW);
        assert_eq!(end, NOW);
        assert_eq!(start, NOW - SPAN);
    }

    #[test]
    fn a_past_window_is_left_alone() {
        let end_ms = NOW - 10 * 86_400_000;
        let (start, end) = history_window(0.0, unix_millis_to_ole(end_ms), SPAN, NOW);
        assert_eq!(end, end_ms);
        assert_eq!(start, end_ms - SPAN);
    }

    /// A start Zorro supplies that reaches further back than the span is
    /// honoured, so a chunked fetch is not cut short of what it asked for.
    #[test]
    fn a_wider_start_from_zorro_wins() {
        let end_ms = NOW - 60_000;
        let start_ms = end_ms - 10 * SPAN;
        let (start, end) = history_window(
            unix_millis_to_ole(start_ms),
            unix_millis_to_ole(end_ms),
            SPAN,
            NOW,
        );
        assert_eq!(end, end_ms);
        assert_eq!(start, start_ms);
    }

    /// Nonsense from Zorro must not produce a window the exchange rejects.
    #[test]
    fn a_start_after_the_end_falls_back_to_the_span() {
        let end_ms = NOW - 60_000;
        let (start, end) = history_window(
            unix_millis_to_ole(NOW + 86_400_000),
            unix_millis_to_ole(end_ms),
            SPAN,
            NOW,
        );
        assert_eq!(end, end_ms);
        assert_eq!(start, end_ms - SPAN);
        assert!(start < end);
    }

    #[test]
    fn the_window_never_goes_negative() {
        let (start, _) = history_window(0.0, unix_millis_to_ole(1_000), SPAN, NOW);
        assert_eq!(start, 0);
    }
}

mod deadman;
pub use deadman::{
    forget as forget_deadman, off as deadman_off, renew as renew_deadman, seconds as deadman_seconds,
    set as set_deadman,
};

mod twap;

mod export;
pub use export::export_assets;
pub use twap::{minutes as twap_minutes, set_minutes as set_twap_minutes};
#[cfg(test)]
use twap::{cancel_by_id as cancel_twap_by_id, running_twaps};

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) mod mock;
#[cfg(test)]
mod mock_tests;

/// Forgets the cached `all_mids` answer, so a test's new price is read.
#[cfg(test)]
pub(crate) fn forget_mids() {
    *MIDS.lock().unwrap_or_else(|e| e.into_inner()) = None;
}
