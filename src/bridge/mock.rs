//! A small stand-in for the Hyperliquid API, for offline tests.
//!
//! It listens where the SDK's `BaseUrl::Localhost` points and answers the
//! `/info` and `/exchange` requests the plugin makes, from a pretend
//! exchange: two perps and one spot pair, a book that fills any market
//! order at the mid, resting limits and stops, positions, balances and
//! fills. Signatures are not checked. Every figure is made up.
//!
//! Tests take `session()`, which holds a lock for the whole test (the
//! plugin's state is global), resets the exchange and logs in to it.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Mutex, MutexGuard, Once};

use hyperliquid_rust_sdk::BaseUrl;
use serde_json::{json, Value};

use crate::state;

pub const PERP: &str = "ETH";
pub const WHOLE_PERP: &str = "kPEPE";
pub const SPOT: &str = "PURR/USDC";
pub const START_USDC: f64 = 1000.0;
/// Taker fee rate the pretend account pays on every fill.
pub const FEE_RATE: f64 = 0.0004;
/// How far from its oracle the mock lets an order be priced. Hyperliquid's
/// own band is not documented; this one only has to be crossable.
pub const ORACLE_BAND: f64 = 0.10;

#[derive(Clone)]
pub struct Order {
    pub coin: String,
    pub is_buy: bool,
    pub px: f64,
    pub sz: f64,
    pub orig_sz: f64,
    pub status: String,
    pub trigger: bool,
    pub reduce_only: bool,
}

pub struct Exchange {
    pub mids: HashMap<String, f64>,
    pub orders: HashMap<u64, Order>,
    pub next_oid: u64,
    /// Signed perp positions, with their entry price.
    pub positions: HashMap<String, (f64, f64)>,
    pub leverage: HashMap<String, u32>,
    /// Spot balances by token.
    pub balances: HashMap<String, f64>,
    pub fills: Vec<Value>,
    /// Replies that override the pretend exchange, by request type
    /// (`allMids`) or exchange action (`exchange:order`).
    pub replies: HashMap<String, String>,
    /// Every request seen, as `(type, body)`.
    pub seen: Vec<(String, Value)>,
    /// Fills are left out of `userFills` while this is set, as when the
    /// exchange has not indexed them yet.
    pub hide_fills: bool,
    pub twaps: Vec<Value>,
    pub twap_fills: Vec<Value>,
    pub unified: bool,
    /// Whether the WebSocket answers. Off by default, so prices come over
    /// HTTP as most tests expect.
    pub ws: bool,
    /// Whether `scheduleCancel` is accepted, as on an account with the
    /// volume for it. Testnet's answer, a refusal, by default.
    pub deadman_ok: bool,
    /// Whether a book subscription gets its first book. On by default.
    pub books: bool,
    /// Oracle prices, where one sits off the mid; orders priced more than
    /// `ORACLE_BAND` from it are refused, as Hyperliquid does.
    pub oracle: HashMap<String, f64>,
    /// API wallets and the account each trades for, as `userRole` answers.
    pub agents: HashMap<String, String>,
    /// Sub-accounts and their masters, as `userRole` answers.
    pub subs: HashMap<String, String>,
}

impl Exchange {
    fn new() -> Self {
        Exchange {
            mids: HashMap::from([(PERP.into(), 2000.0), (WHOLE_PERP.into(), 0.005), (SPOT.into(), 4.5)]),
            orders: HashMap::new(),
            next_oid: 1000,
            positions: HashMap::new(),
            leverage: HashMap::from([(PERP.into(), 20), (WHOLE_PERP.into(), 10)]),
            balances: HashMap::from([("USDC".into(), START_USDC)]),
            fills: Vec::new(),
            replies: HashMap::new(),
            seen: Vec::new(),
            hide_fills: false,
            twaps: Vec::new(),
            twap_fills: Vec::new(),
            unified: false,
            ws: false,
            deadman_ok: false,
            books: true,
            agents: HashMap::new(),
            subs: HashMap::new(),
            oracle: HashMap::new(),
        }
    }

    /// How many requests of `kind` have been seen.
    pub fn count(&self, kind: &str) -> usize {
        self.seen.iter().filter(|(k, _)| k == kind).count()
    }

    pub fn position(&self, coin: &str) -> f64 {
        self.positions.get(coin).map_or(0.0, |p| p.0)
    }

    pub fn open_orders(&self) -> Vec<u64> {
        let mut oids: Vec<u64> = self.orders.iter().filter(|(_, o)| o.status == "open").map(|(k, _)| *k).collect();
        oids.sort_unstable();
        oids
    }
}

static EXCHANGE: Mutex<Option<Exchange>> = Mutex::new(None);
static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Zorro's message callback, as the tests install it: keeps each line.
pub unsafe extern "C" fn capture(msg: *const std::os::raw::c_char) -> std::os::raw::c_int {
    let line = unsafe { std::ffi::CStr::from_ptr(msg) }.to_string_lossy().into_owned();
    LOG.lock().unwrap_or_else(|e| e.into_inner()).push(line);
    1
}

/// The plugin's messages since the session began.
pub fn log() -> Vec<String> {
    LOG.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Whether any message so far contains `text`.
pub fn logged(text: &str) -> bool {
    log().iter().any(|l| l.contains(text))
}
static SESSION: Mutex<()> = Mutex::new(());
static SERVER: Once = Once::new();

/// The pretend exchange, to read or change mid-test.
pub fn exchange() -> MutexGuard<'static, Option<Exchange>> {
    EXCHANGE.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn with<R>(f: impl FnOnce(&mut Exchange) -> R) -> R {
    f(exchange().as_mut().expect("no mock session"))
}

/// Sets a mid price and forgets the cached prices, so the next read sees it.
pub fn set_mid(coin: &str, px: f64) {
    with(|ex| ex.mids.insert(coin.to_string(), px));
    super::forget_mids();
}

/// Holds the test lock with nothing logged in, for tests of what happens
/// before a login.
pub fn logged_out() -> MutexGuard<'static, ()> {
    let guard = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    start_server();
    state::set_callbacks(Some(capture), None);
    LOG.lock().unwrap_or_else(|e| e.into_inner()).clear();
    *exchange() = Some(Exchange::new());
    state::forget_process();
    reset_globals();
    guard
}

/// A fresh pretend exchange and a login to it, held until dropped.
pub fn session() -> MutexGuard<'static, ()> {
    let guard = logged_out();
    let _ = std::fs::remove_file(crate::journal::path(address(), false));
    super::login(Some(&key()), BaseUrl::Localhost).expect("login to the mock");
    guard
}

/// Logs in again as a new process would: only the journal is left.
pub fn restart() {
    state::forget_process();
    super::forget_mids();
    super::login(Some(&key()), BaseUrl::Localhost).expect("login after the restart");
}

/// Logs in with `key` as an API wallet of `account`.
pub fn login_as(key: &str, account: &str) -> Result<alloy::primitives::Address, String> {
    state::forget_process();
    super::forget_mids();
    super::login_as(Some(key), Some(account), BaseUrl::Localhost)
}

/// A second key, for an API wallet.
pub fn agent_key() -> String {
    format!("0x{}", "43".repeat(32))
}

/// A key of no account, built here so no key-shaped string sits in the
/// source.
pub fn key() -> String {
    format!("0x{}", "42".repeat(32))
}

pub fn address() -> alloy::primitives::Address {
    key().parse::<alloy::signers::local::PrivateKeySigner>().unwrap().address()
}

fn reset_globals() {
    state::set_order_type(1);
    super::twap::set_minutes(0);
    let _ = state::take_symbol();
    let _ = state::take_leverage_request();
    let _ = state::take_lot_amount();
    super::deadman::forget();
    super::forget_mids();
    super::forget_exit_checks();
    state::set_take_profit(None);
    state::set_last_error("");
    crate::feed::stop();
    drop_sockets();
}

fn start_server() {
    SERVER.call_once(|| {
        // "localhost" may be tried as IPv6 first; with nothing there, each
        // connection would wait seconds before falling back.
        let v4 = TcpListener::bind("127.0.0.1:3001").expect("port 3001 is taken");
        for listener in [Some(v4), TcpListener::bind("[::1]:3001").ok()].into_iter().flatten() {
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    std::thread::spawn(move || serve(stream));
                }
            });
        }
    });
}

fn serve(mut stream: TcpStream) {
    let mut start = [0u8; 4];
    if stream.peek(&mut start).is_ok() && &start == b"GET " {
        return serve_ws(stream);
    }
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    loop {
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
            return;
        }
        let mut length = 0;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
        }
        let mut body = vec![0; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let path = request_line.split_whitespace().nth(1).unwrap_or("").to_string();
        let (status, reply) = match serde_json::from_slice::<Value>(&body) {
            Ok(body) => answer(&path, body),
            Err(_) => (404, "not found".to_string()),
        };
        let head = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            reply.len()
        );
        if stream.write_all(head.as_bytes()).and_then(|()| stream.write_all(reply.as_bytes())).is_err() {
            return;
        }
    }
}

fn answer(path: &str, body: Value) -> (u16, String) {
    let mut guard = exchange();
    let Some(ex) = guard.as_mut() else {
        return (500, "no session".into());
    };
    let kind = if path == "/exchange" {
        format!("exchange:{}", body["action"]["type"].as_str().unwrap_or("?"))
    } else {
        body["type"].as_str().unwrap_or("?").to_string()
    };
    ex.seen.push((kind.clone(), body.clone()));
    if let Some(reply) = ex.replies.get(&kind) {
        return (200, reply.clone());
    }
    let reply = if path == "/exchange" { act(ex, &kind, &body["action"]) } else { info(ex, &kind, &body) };
    match reply {
        Some(v) => (200, v.to_string()),
        None => (500, format!("the mock does not answer {kind}")),
    }
}

fn s(x: f64) -> String {
    format!("{x}")
}

fn perps() -> [(&'static str, u32, u32); 2] {
    [(PERP, 4, 25), (WHOLE_PERP, 0, 10)]
}

fn meta() -> Value {
    json!({"universe": perps().iter().map(|(n, d, l)| json!({"name": n, "szDecimals": d, "maxLeverage": l})).collect::<Vec<_>>()})
}

fn spot_meta() -> Value {
    json!({
        "universe": [{"tokens": [1, 0], "name": SPOT, "index": 0, "isCanonical": true}],
        "tokens": [
            {"name": "USDC", "szDecimals": 8, "weiDecimals": 8, "index": 0, "tokenId": "0x6d1e7cde53ba9467b783cb7c530ce054", "isCanonical": true},
            {"name": "PURR", "szDecimals": 0, "weiDecimals": 5, "index": 1, "tokenId": "0xc1fb593aeffbeb02f85e0308e9956a90", "isCanonical": true}
        ]
    })
}

/// The coin an exchange asset index names.
fn coin_of(asset: u64) -> String {
    if asset >= 10_000 {
        SPOT.to_string()
    } else {
        perps().get(asset as usize).map_or("?", |p| p.0).to_string()
    }
}

fn order_json(oid: u64, o: &Order) -> Value {
    json!({
        "coin": o.coin, "side": if o.is_buy { "B" } else { "A" }, "limitPx": s(o.px), "sz": s(o.sz),
        "oid": oid, "timestamp": 0, "triggerCondition": "N/A", "isTrigger": o.trigger,
        "triggerPx": s(if o.trigger { o.px } else { 0.0 }), "isPositionTpsl": false, "reduceOnly": o.reduce_only,
        "orderType": if o.trigger { "Stop Market" } else { "Limit" }, "origSz": s(o.orig_sz), "tif": "Gtc", "cloid": null
    })
}

fn info(ex: &mut Exchange, kind: &str, body: &Value) -> Option<Value> {
    Some(match kind {
        "meta" => meta(),
        "spotMeta" => spot_meta(),
        "allMids" => {
            let mut mids = serde_json::Map::new();
            for (k, v) in &ex.mids {
                mids.insert(k.clone(), json!(s(*v)));
            }
            mids.insert("@0".into(), json!(s(ex.mids[SPOT])));
            Value::Object(mids)
        }
        "metaAndAssetCtxs" => {
            let ctxs: Vec<Value> = perps()
                .iter()
                .map(|(n, _, _)| {
                    let px = ex.mids[*n];
                    json!({"dayNtlVlm": "1000", "funding": "0.0000125", "impactPxs": [s(px * 0.999), s(px * 1.001)],
                        "markPx": s(px), "midPx": s(px), "openInterest": "10", "oraclePx": s(px), "premium": "0", "prevDayPx": s(px)})
                })
                .collect();
            json!([meta(), ctxs])
        }
        "clearinghouseState" => {
            let positions: Vec<Value> = ex
                .positions
                .iter()
                .filter(|(_, (szi, _))| *szi != 0.0)
                .map(|(coin, (szi, entry))| {
                    let px = ex.mids[coin];
                    let lev = ex.leverage.get(coin).copied().unwrap_or(1);
                    json!({"type": "oneWay", "position": {
                        "coin": coin, "entryPx": s(*entry), "leverage": {"type": "cross", "value": lev},
                        "liquidationPx": null, "marginUsed": s(szi.abs() * px / lev as f64),
                        "positionValue": s(szi.abs() * px), "returnOnEquity": "0", "szi": s(*szi),
                        "unrealizedPnl": s((px - entry) * szi), "maxLeverage": 25,
                        "cumFunding": {"allTime": "0.02", "sinceOpen": "0.02", "sinceChange": "0.02"}}})
                })
                .collect();
            let used: f64 = ex.positions.iter().map(|(c, (szi, _))| szi.abs() * ex.mids[c]).sum();
            let summary = json!({"accountValue": s(ex.balances["USDC"]), "totalMarginUsed": s(used),
                "totalNtlPos": s(used), "totalRawUsd": s(ex.balances["USDC"])});
            json!({"assetPositions": positions, "crossMarginSummary": summary, "marginSummary": summary,
                "withdrawable": s(ex.balances["USDC"])})
        }
        "spotClearinghouseState" => json!({"balances": ex.balances.iter().map(|(c, t)|
            json!({"coin": c, "hold": "0", "total": s(*t), "entryNtl": "0"})).collect::<Vec<_>>()}),
        "openOrders" | "frontendOpenOrders" => json!(ex
            .open_orders()
            .iter()
            .map(|oid| {
                let o = &ex.orders[oid];
                json!({"coin": o.coin, "limitPx": s(o.px), "oid": oid, "side": if o.is_buy { "B" } else { "A" },
                    "sz": s(o.sz), "timestamp": 0, "cloid": null})
            })
            .collect::<Vec<_>>()),
        "orderStatus" => {
            let oid = body["oid"].as_u64()?;
            match ex.orders.get(&oid) {
                Some(o) => json!({"status": "order", "order": {"order": order_json(oid, o), "status": o.status, "statusTimestamp": 0}}),
                None => json!({"status": "unknownOid"}),
            }
        }
        "userFills" => json!(if ex.hide_fills { Vec::new() } else { ex.fills.clone() }),
        "userFees" => json!({"activeReferralDiscount": "0", "dailyUserVlm": [], "feeSchedule": {"add": "0.0001",
            "cross": "0.0004", "referralDiscount": "0", "tiers": {"mm": [], "vip": []}},
            "userAddRate": "0.0001", "userCrossRate": s(FEE_RATE), "userSpotCrossRate": "0.0007"}),
        "userAbstraction" => json!(if ex.unified { "unifiedAccount" } else { "disabled" }),
        "candleSnapshot" => {
            let req = &body["req"];
            let start = req["startTime"].as_u64()?;
            let end = req["endTime"].as_u64()?;
            let coin = req["coin"].as_str()?.to_string();
            let px = ex.mids.get(&coin).copied().or_else(|| (coin == "@0").then(|| ex.mids[SPOT]))?;
            let minute = 60_000;
            let first = start.div_ceil(minute) * minute;
            json!((0..)
                .map(|i| first + i * minute)
                .take_while(|t| *t <= end)
                .map(|t| json!({"t": t, "T": t + minute - 1, "s": coin, "i": "1m", "o": s(px), "c": s(px),
                    "h": s(px * 1.001), "l": s(px * 0.999), "v": "2", "n": 3}))
                .collect::<Vec<_>>())
        }
        "l2Book" => {
            let coin = body["coin"].as_str()?;
            let px = ex.mids.get(coin).copied()?;
            json!({"coin": coin, "time": 0, "levels": [
                [{"n": 1, "px": s(px * 0.9995), "sz": "10"}],
                [{"n": 1, "px": s(px * 1.0005), "sz": "10"}]]})
        }
        "userRole" => {
            let user = body["user"].as_str()?.to_lowercase();
            match (ex.agents.get(&user), ex.subs.get(&user)) {
                (Some(owner), _) => json!({"role": "agent", "data": {"user": owner}}),
                (None, Some(master)) => json!({"role": "subAccount", "data": {"master": master}}),
                (None, None) => json!({"role": "user"}),
            }
        }
        "twapHistory" => json!(ex.twaps),
        "userTwapSliceFills" => json!(ex.twap_fills),
        _ => return None,
    })
}

fn ok(kind: &str, statuses: Vec<Value>) -> Value {
    json!({"status": "ok", "response": {"type": kind, "data": {"statuses": statuses}}})
}

fn act(ex: &mut Exchange, kind: &str, action: &Value) -> Option<Value> {
    Some(match kind {
        "exchange:order" => {
            let statuses = action["orders"].as_array()?.iter().map(|o| place(ex, o, None)).collect();
            ok("order", statuses)
        }
        "exchange:batchModify" => {
            let statuses = action["modifies"]
                .as_array()?
                .iter()
                .map(|m| {
                    let old = m["oid"].as_u64().unwrap_or(0);
                    match ex.orders.get_mut(&old) {
                        // Hyperliquid places a modified order as post-only,
                        // having cancelled the original first.
                        Some(o) if o.status == "open" => {
                            o.status = "canceled".into();
                            let mut order = m["order"].clone();
                            order["t"] = json!({"limit": {"tif": "Alo"}});
                            place(ex, &order, None)
                        }
                        _ => json!({"error": "Cannot modify canceled or filled order"}),
                    }
                })
                .collect();
            ok("order", statuses)
        }
        "exchange:cancel" => {
            let statuses = action["cancels"]
                .as_array()?
                .iter()
                .map(|c| match ex.orders.get_mut(&c["o"].as_u64().unwrap_or(0)) {
                    Some(o) if o.status == "open" => {
                        o.status = "canceled".into();
                        json!("success")
                    }
                    _ => json!({"error": "Order was never placed, already canceled, or filled."}),
                })
                .collect();
            ok("cancel", statuses)
        }
        "exchange:updateLeverage" => {
            let coin = coin_of(action["asset"].as_u64()?);
            ex.leverage.insert(coin, action["leverage"].as_u64()? as u32);
            json!({"status": "ok", "response": {"type": "default"}})
        }
        "exchange:scheduleCancel" if ex.deadman_ok => json!({"status": "ok", "response": {"type": "default"}}),
        "exchange:scheduleCancel" => json!({"status": "err", "response":
            "Cannot set scheduled cancel time until enough volume traded. Required: $1000000. Traded: $0."}),
        "exchange:twapOrder" => {
            let id = ex.next_oid;
            ex.next_oid += 1;
            let t = &action["twap"];
            ex.twaps.push(json!({"time": 1, "twapId": id, "status": {"status": "activated"},
                "state": {"coin": coin_of(t["a"].as_u64()?), "side": if t["b"].as_bool()? { "B" } else { "A" },
                "sz": t["s"], "executedSz": "0", "executedNtl": "0", "minutes": t["m"], "reduceOnly": t["r"],
                "randomize": false, "timestamp": 1, "user": "0x0"}}));
            json!({"status": "ok", "response": {"type": "twapOrder", "data": {"status": {"running": {"twapId": id}}}}})
        }
        "exchange:twapCancel" => {
            let id = action["t"].as_u64()?;
            match ex.twaps.iter().position(|t| t["twapId"].as_u64() == Some(id)) {
                Some(i) => {
                    let mut done = ex.twaps[i].clone();
                    done["status"] = json!({"status": "terminated"});
                    done["time"] = json!(2);
                    ex.twaps.push(done);
                    json!({"status": "ok", "response": {"type": "twapCancel", "data": {"status": "success"}}})
                }
                None => json!({"status": "ok", "response": {"type": "twapCancel", "data": {"status":
                    {"error": "TWAP was never placed, already canceled, or filled."}}}}),
            }
        }
        _ => return None,
    })
}

/// Places one order in wire form and returns its status.
fn place(ex: &mut Exchange, o: &Value, _: Option<()>) -> Value {
    let coin = coin_of(o["a"].as_u64().unwrap_or(0));
    let is_buy = o["b"].as_bool().unwrap_or(true);
    let px: f64 = o["p"].as_str().and_then(|p| p.parse().ok()).unwrap_or(0.0);
    let mut sz: f64 = o["s"].as_str().and_then(|p| p.parse().ok()).unwrap_or(0.0);
    let reduce_only = o["r"].as_bool().unwrap_or(false);
    let mid = ex.mids[&coin];
    if sz * mid < 10.0 && !reduce_only {
        return json!({"error": "Order must have minimum value of $10."});
    }
    let oid = ex.next_oid;
    ex.next_oid += 1;
    let mut order = Order { coin: coin.clone(), is_buy, px, sz, orig_sz: sz, status: "open".into(), trigger: false, reduce_only };

    if o["t"].get("trigger").is_some() {
        order.trigger = true;
        order.px = o["t"]["trigger"]["triggerPx"].as_str().and_then(|p| p.parse().ok()).unwrap_or(px);
        ex.orders.insert(oid, order);
        return json!({"resting": {"oid": oid}});
    }
    if let Some(oracle) = ex.oracle.get(&coin) {
        if (px / oracle - 1.0).abs() > ORACLE_BAND {
            return json!({"error": "Price too far from oracle asset=12"});
        }
    }
    let tif = o["t"]["limit"]["tif"].as_str().unwrap_or("Gtc");
    let crosses = if is_buy { px >= mid } else { px <= mid };
    if tif == "Alo" && crosses {
        return json!({"error": "Post only order would have immediately matched, bbo was 1@1. asset=0"});
    }
    if !crosses {
        if tif == "Ioc" {
            return json!({"error": "Order could not immediately match against any resting orders. asset=0"});
        }
        ex.orders.insert(oid, order);
        return json!({"resting": {"oid": oid}});
    }
    if reduce_only && coin != SPOT {
        let held = ex.position(&coin);
        if held == 0.0 || (held > 0.0) == is_buy {
            return json!({"error": "Reduce only order would increase position. asset=0"});
        }
        sz = sz.min(held.abs());
    }
    fill(ex, &coin, is_buy, sz, mid, oid);
    order.status = "filled".into();
    order.sz = 0.0;
    ex.orders.insert(oid, order);
    json!({"filled": {"totalSz": s(sz), "avgPx": s(mid), "oid": oid}})
}

/// Books a fill at `px`: the position or balances, and its fee.
fn fill(ex: &mut Exchange, coin: &str, is_buy: bool, sz: f64, px: f64, oid: u64) {
    let sign = if is_buy { 1.0 } else { -1.0 };
    let (fee, fee_token) = if coin == SPOT {
        if is_buy {
            let fee = sz * FEE_RATE;
            *ex.balances.entry("USDC".into()).or_default() -= sz * px;
            *ex.balances.entry("PURR".into()).or_default() += sz - fee;
            (fee, "PURR")
        } else {
            let fee = sz * px * FEE_RATE;
            *ex.balances.entry("PURR".into()).or_default() -= sz;
            *ex.balances.entry("USDC".into()).or_default() += sz * px - fee;
            (fee, "USDC")
        }
    } else {
        let fee = sz * px * FEE_RATE;
        *ex.balances.entry("USDC".into()).or_default() -= fee;
        let (szi, entry) = ex.positions.get(coin).copied().unwrap_or((0.0, 0.0));
        let next = szi + sign * sz;
        let entry = if next.abs() > szi.abs() { px } else { entry };
        ex.positions.insert(coin.to_string(), (if next.abs() < 1e-9 { 0.0 } else { next }, entry));
        if next.abs() < 1e-9 {
            // A reduce-only stop goes with the position it guarded.
            for o in ex.orders.values_mut().filter(|o| o.coin == coin && o.reduce_only && o.status == "open") {
                o.status = "reduceOnlyCanceled".into();
            }
        }
        (fee, "USDC")
    };
    let tid = ex.fills.len() as u64 + 1;
    ex.fills.push(json!({"closedPnl": "0", "coin": coin, "crossed": true, "dir": "Open Long", "hash": "0x0",
        "oid": oid, "px": s(px), "side": if is_buy { "B" } else { "A" }, "startPosition": "0", "sz": s(sz),
        "time": 1, "fee": s(fee), "tid": tid, "feeToken": fee_token}));
}

/// Fires a resting stop as the exchange would when the price crosses it.
pub fn trigger(oid: u64) {
    with(|ex| {
        let Some(o) = ex.orders.get(&oid).cloned() else { return };
        let mid = ex.mids[&o.coin];
        let sz = ex.position(&o.coin).abs().min(o.sz);
        fill(ex, &o.coin, o.is_buy, sz, mid, oid);
        let o = ex.orders.get_mut(&oid).unwrap();
        o.status = "triggered".into();
    });
}

// --------------------------------------------------------------------------
// The WebSocket: all-mids and book pushes, as the live feed subscribes them
// --------------------------------------------------------------------------

/// Outgoing lines for each open connection; `None` closes it.
static SOCKETS: Mutex<Vec<std::sync::mpsc::Sender<Option<String>>>> = Mutex::new(Vec::new());

fn sockets() -> MutexGuard<'static, Vec<std::sync::mpsc::Sender<Option<String>>>> {
    SOCKETS.lock().unwrap_or_else(|e| e.into_inner())
}

fn mids_push(ex: &Exchange) -> String {
    let mids: serde_json::Map<String, Value> = ex.mids.iter().map(|(k, v)| (k.clone(), json!(s(*v)))).collect();
    json!({"channel": "allMids", "data": {"mids": mids}}).to_string()
}

/// A book push for `coin`, a hair either side of its mid; `two_sided`
/// false leaves the asks empty.
fn book_push(ex: &Exchange, coin: &str, two_sided: bool) -> String {
    let px = ex.mids.get(coin).copied().unwrap_or(1.0);
    let asks = if two_sided { json!([{"px": s(px * 1.0005), "sz": "10", "n": 1}]) } else { json!([]) };
    json!({"channel": "l2Book", "data": {"coin": coin, "time": 0,
        "levels": [[{"px": s(px * 0.9995), "sz": "10", "n": 1}], asks]}})
    .to_string()
}

/// Sends a line to every open connection.
pub fn push(line: String) {
    sockets().retain(|tx| tx.send(Some(line.clone())).is_ok());
}

/// Pushes the current mids, as the exchange does every few seconds.
pub fn push_mids() {
    let line = with(|ex| mids_push(ex));
    push(line);
}

pub fn push_book(coin: &str, two_sided: bool) {
    let line = with(|ex| book_push(ex, coin, two_sided));
    push(line);
}

/// Closes every open connection, as a dropped line would.
pub fn drop_sockets() {
    for tx in sockets().drain(..) {
        let _ = tx.send(None);
    }
}

fn serve_ws(stream: TcpStream) {
    if !exchange().as_ref().is_some_and(|ex| ex.ws) {
        let mut stream = stream;
        let _ = stream.write_all(concat!("HTTP/1.1 404 X", "\r\n", "Content-Length: 0", "\r\n\r\n").as_bytes());
        return;
    }
    let Ok(mut socket) = tungstenite::accept(stream) else { return };
    let _ = socket.get_ref().set_read_timeout(Some(std::time::Duration::from_millis(20)));
    let (tx, rx) = std::sync::mpsc::channel();
    sockets().push(tx);
    loop {
        while let Ok(out) = rx.try_recv() {
            match out {
                Some(line) => {
                    if socket.send(tungstenite::Message::Text(line)).is_err() {
                        return;
                    }
                }
                None => {
                    let _ = socket.close(None);
                    let _ = socket.flush();
                    return;
                }
            }
        }
        match socket.read() {
            Ok(tungstenite::Message::Text(text)) => {
                let Ok(msg) = serde_json::from_str::<Value>(&text) else { continue };
                let reply = match msg["method"].as_str() {
                    Some("ping") => Some(json!({"channel": "pong"}).to_string()),
                    Some("subscribe") => {
                        let sub = &msg["subscription"];
                        let _ = socket.send(tungstenite::Message::Text(
                            json!({"channel": "subscriptionResponse", "data": msg}).to_string(),
                        ));
                        let guard = exchange();
                        let Some(ex) = guard.as_ref() else { return };
                        match sub["type"].as_str() {
                            Some("allMids") => Some(mids_push(ex)),
                            Some("l2Book") if !ex.books => None,
                            Some("l2Book") => Some(book_push(ex, sub["coin"].as_str().unwrap_or(""), true)),
                            _ => None,
                        }
                    }
                    _ => None,
                };
                if let Some(line) = reply {
                    if socket.send(tungstenite::Message::Text(line)).is_err() {
                        return;
                    }
                }
            }
            Ok(tungstenite::Message::Close(_)) => return,
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(_) => return,
        }
    }
}
