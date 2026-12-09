//! Live smoke tests against real Hyperliquid testnet. All `#[ignore]`d by
//! default since they need network access and `HL_TESTNET_PRIVKEY`; run
//! explicitly with `cargo test --lib -- --ignored --nocapture [name]`.
//! Named by what they verify, not by which implementation phase added them.

use super::*;

/// Spot pair the tests trade: FTEST/USDC ("@171"), quoted by a testnet
/// market maker at ~0.3% with ~$25,000 in the top three levels each side,
/// steady at ~$1.02 for weeks, in 0.01-coin size steps worth ~$0.01.
///
/// The step is what matters. A spot buy pays its fee in the coin, so a
/// round trip always leaves a fraction of a step unsold, and Hyperliquid
/// sweeps that from the wallet within minutes. On PURR/USDC, whose step is
/// one whole coin, that cost a whole coin a round trip; here it is at most a
/// cent. If this pair stops quoting, pick another USDC pair with
/// `sz_decimals >= 2`, a two-sided book, a sub-1% spread, a steady price,
/// and a price high enough that an order fits Zorro's int amount: at
/// AMOUNT_SCALE 100000 lots a coin, $60 of a $0.00226 coin (IBTC, tried
/// first) is 2.65e9 lots, past i32's 2.1e9.
///
/// Not HYPE/USDC ("@1035"): it quotes a ~22% spread, and its run from $188 to
/// $5480 inside two hours put one 0.01-coin step at $54.80, so a $12 order
/// rounded to zero size and was rejected outright.
const TEST_SPOT: &str = "@171";

/// Spot pair whose size step is one whole coin, for the one test that needs
/// an unsellable sliver. Costs about one PURR a run for that reason.
const COARSE_SPOT: &str = "PURR/USDC";

/// Perp the tests trade: liquid on testnet, with `sz_decimals` fine enough
/// to reach the $10 minimum.
const TEST_PERP: &str = "ETH";
/// A perp traded only in whole coins (szDecimals 0), priced under a cent.
const WHOLE_COIN_PERP: &str = "kPEPE";

/// Diagnostic: prints every spot pair on whichever network
/// `HL_TESTNET_PRIVKEY` points at. Use it to find the index of a pair that
/// has no canonical name.
#[test]
#[ignore]
fn lists_spot_pairs() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let plugin = state::get().unwrap();
    let spot_meta = runtime::get()
        .block_on(plugin.info_client.spot_meta())
        .expect("spot_meta should succeed");
    let token_name = |idx: usize| {
        spot_meta
            .tokens
            .iter()
            .find(|t| t.index == idx)
            .map(|t| t.name.as_str())
            .unwrap_or("?")
    };
    for asset in &spot_meta.universe {
        println!(
            "{} (base={}, quote={})",
            asset.name,
            token_name(asset.tokens[0]),
            token_name(asset.tokens[1])
        );
    }
}

/// `(pair_name, base_token_name)` for `TEST_SPOT`, e.g. `("@171", "FTEST")`.
fn test_pair(plugin: &state::PluginState) -> (String, String) {
    pair_named(plugin, TEST_SPOT)
}

fn pair_named(plugin: &state::PluginState, name: &str) -> (String, String) {
    let spot_meta = runtime::get()
        .block_on(plugin.info_client.spot_meta())
        .expect("spot_meta should succeed");
    let asset = spot_meta
        .universe
        .iter()
        .find(|a| a.name == name)
        .unwrap_or_else(|| panic!("{name} not in the spot universe"));
    let base_token = spot_meta
        .tokens
        .iter()
        .find(|t| t.index == asset.tokens[0])
        .expect("base token");
    (asset.name.clone(), base_token.name.clone())
}

/// Hyperliquid rejects any order worth less than this.
const MIN_NOTIONAL_USD: f64 = 10.0;

/// Headroom over the minimum. `place_order` rounds the size down to the
/// asset's `sz_decimals`, and the price moves between sizing and filling;
/// either can drop a $10-targeted order under the limit.
const NOTIONAL_BUFFER: f64 = 1.2;

/// Smallest quantity of an asset priced at `price` that still clears the
/// minimum after rounding. Deliberately fractional -- rounding up to whole
/// units would buy ~$160 of a $160 asset.
fn minimum_qty(price: f64) -> f64 {
    if price <= 0.0 {
        return 0.0;
    }
    MIN_NOTIONAL_USD * NOTIONAL_BUFFER / price
}

/// Sells any held balance of `base_token_name` via `place_order` (reuses
/// its sz_decimals rounding). Returns the amount actually sold, or 0.0 if
/// nothing was held or the sale failed.
fn flatten_base_balance(plugin: &state::PluginState, pair_name: &str, base_token_name: &str) -> f64 {
    let balances = runtime::get()
        .block_on(plugin.info_client.user_token_balances(plugin.address))
        .expect("user_token_balances");
    let held = balances
        .balances
        .iter()
        .find(|b| b.coin == base_token_name)
        .and_then(|b| b.total.parse::<f64>().ok())
        .unwrap_or(0.0);
    if held <= 0.0 {
        return 0.0;
    }

    let amount = (held * AMOUNT_SCALE).round() as i32;
    match place_order(pair_name, -amount, 0.0, false, 0.0) {
        Ok((_, px, fill)) => {
            println!("flattened {held} {base_token_name} @ {px} (filled {fill})");
            held
        }
        Err(e) => {
            // Below the $10 minimum this is expected: the dust is unsellable.
            println!("could not flatten {held} {base_token_name}: {e}");
            0.0
        }
    }
}

/// A [Stop]/[Trade] cycle keeps the DLL loaded, so logout drops the session
/// and the next login reconnects. Without that, a changed key or a
/// Demo->Real switch would keep talking to the old session. No orders.
#[test]
#[ignore]
fn logout_then_login_reconnects() {
    let first = login(None, BaseUrl::Testnet).expect("first login should succeed");
    assert!(state::get().is_some(), "state should be set after login");
    // Bookkeeping only, nothing is sent: Zorro re-logs in by itself after a
    // dropped connection and then polls and closes its trades by these ids.
    let id = state::register_trade("ETH", 1, true, 3000.0, 0.01);

    state::clear();
    assert!(state::get().is_none(), "logout should drop the session");

    let second = login(None, BaseUrl::Testnet).expect("re-login should succeed");
    assert_eq!(first, second, "same key should give the same address");
    assert!(state::get().is_some(), "state should be set again");
    assert!(state::get_trade(id).is_some(), "the re-login should carry trade {id} over");
    println!("logout/re-login OK, address={second}, trade {id} carried over");
}

/// A restart of Zorro: the new process finds an open trade and its stop in
/// the journal, and can go on to close it by the same id. One perp round
/// trip at the minimum size.
#[test]
#[ignore]
fn a_restart_finds_its_trades_again() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let price = asset_price(TEST_PERP).expect("perp price");
    let amount = (minimum_qty(price) * AMOUNT_SCALE).round() as i32;
    set_leverage(TEST_PERP, 1).expect("1x");
    let (id, _, fill) = place_order(TEST_PERP, amount, 0.0, false, price * 0.10).expect("long should fill");
    assert!(fill != 0, "entry did not fill");
    let stop = state::get_trade(id).expect("trade").stop_oid.expect("a stop");

    state::forget_process();
    login(None, BaseUrl::Testnet).expect("login after the restart");
    let back = state::get_trade(id).expect("the restart lost the trade");
    assert_eq!(back.stop_oid, Some(stop), "the restart lost the stop");
    let (_, _, _, _, lots) = trade_status(id).expect("status after the restart");
    assert_eq!(lots, fill, "the restarted trade reports another size");

    let outcome = close_trade(id, fill, 0.0).expect("close after the restart");
    assert!(outcome.remaining <= 0.0, "{} left open", outcome.remaining);
    assert_eq!(net_position(TEST_PERP), Some(0.0), "the position is still open");
    let id2 = state::register_trade("ETH", 1, true, 3000.0, 0.01);
    assert!(id2 > id, "a new id {id2} repeats one handed out before the restart");
}

/// A trade closed while Zorro was not running -- by its stop, or by hand --
/// is retired at the next start, so Zorro books it as closed rather than
/// managing a position that is gone. One perp round trip.
#[test]
#[ignore]
fn a_trade_closed_while_away_is_retired_at_the_next_start() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let plugin = state::get().unwrap();
    let journal = crate::journal::path(plugin.address, false);
    let price = asset_price(TEST_PERP).expect("perp price");
    let amount = (minimum_qty(price) * AMOUNT_SCALE).round() as i32;
    set_leverage(TEST_PERP, 1).expect("1x");
    let (id, _, fill) = place_order(TEST_PERP, amount, 0.0, false, price * 0.10).expect("long should fill");
    assert!(fill != 0, "entry did not fill");
    // The book as a crash would leave it, with the trade still open.
    let before = std::fs::read_to_string(&journal).expect("journal");

    close_trade(id, fill, 0.0).expect("close");
    std::fs::write(&journal, before).expect("put the old book back");

    state::forget_process();
    login(None, BaseUrl::Testnet).expect("login after the restart");
    let back = state::get_trade(id).expect("trade");
    assert!(back.closed, "a trade closed while away is still open");
    assert_eq!(back.stop_oid, None, "it still holds a stop that is gone");
    let (_, _, _, _, lots) = trade_status(id).expect("status");
    assert_eq!(lots, -1, "Zorro is not told the trade closed");
}

/// An API wallet trades the account that approved it. The account's key
/// approves a fresh wallet (replacing the account's unnamed one, if any),
/// which then logs in with the account as User, reads its balance and
/// makes one perp round trip at the minimum size. The new key is never
/// printed.
#[test]
#[ignore]
fn an_api_wallet_trades_for_its_account() {
    let account = login(None, BaseUrl::Testnet).expect("login with the account's key");
    let (own_balance, _, _) = account_balance().expect("balance");
    let plugin = state::get().unwrap();
    let (agent_key, approved) = runtime::get()
        .block_on(plugin.exchange_client.approve_agent(None))
        .expect("approve an API wallet");
    assert!(matches!(approved, ExchangeResponseStatus::Ok(_)), "not approved: {approved:?}");
    let agent_key = format!("{agent_key:#x}");

    state::forget_process();
    let as_agent = login_as(Some(&agent_key), Some(&format!("{account:#x}")), BaseUrl::Testnet)
        .expect("the API wallet logs in for the account");
    assert_eq!(as_agent, account);
    let (balance, _, _) = account_balance().expect("balance as the API wallet");
    assert!((balance - own_balance).abs() < 1.0, "not the account's balance: off by {:.2}", balance - own_balance);

    let price = asset_price(TEST_PERP).expect("price");
    set_leverage(TEST_PERP, 1).expect("1x");
    let amount = (minimum_qty(price) * AMOUNT_SCALE).round() as i32;
    let (id, _, fill) = place_order(TEST_PERP, amount, 0.0, false, 0.0).expect("the API wallet's order");
    assert!(fill != 0);
    close_trade(id, fill, 0.0).expect("close");
    assert_eq!(net_position(TEST_PERP), Some(0.0));

    state::forget_process();
    let stranger = format!("{:#x}", alloy::primitives::Address::repeat_byte(0x5a));
    let refused = login_as(Some(&agent_key), Some(&stranger), BaseUrl::Testnet);
    assert!(refused.unwrap_err().contains("not of"), "a key used for another account");
}

/// For the runner's `agent` stage: approves a fresh API wallet for the
/// account and writes its key and the account's address to
/// `target/zorro-agent.env` (under the gitignored target folder). Prints
/// neither. Replaces the account's unnamed API wallet, if any.
#[test]
#[ignore]
fn writes_a_testnet_api_wallet_for_the_runner() {
    let account = login(None, BaseUrl::Testnet).expect("login with the account's key");
    let plugin = state::get().unwrap();
    let (key, approved) = runtime::get()
        .block_on(plugin.exchange_client.approve_agent(None))
        .expect("approve an API wallet");
    assert!(matches!(approved, ExchangeResponseStatus::Ok(_)), "not approved");
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/zorro-agent.env");
    std::fs::write(&path, format!("HL_TESTNET_AGENT_KEY={key:#x}\nHL_TESTNET_ACCOUNT={account:#x}\n"))
        .expect("write the runner's API wallet");
}

/// EXPORT_ASSETS writes every perp and spot pair, with the same lot and
/// PIP the plugin trades with. No orders.
#[test]
#[ignore]
fn exports_the_asset_list() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let path = std::env::temp_dir().join("liquidzorro_assets_export.csv");
    let path = path.to_str().unwrap();
    let n = export_assets(path).expect("export should succeed");
    let text = std::fs::read_to_string(path).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), n + 1, "a header and one line per asset");
    for line in lines.iter().take(4) {
        println!("{line}");
    }
    for symbol in ["ETH", "PURR/USDC", TEST_SPOT] {
        let row = lines
            .iter()
            .find(|l| l.ends_with(&format!(",{symbol}")))
            .unwrap_or_else(|| panic!("no row for {symbol}"));
        println!("{row}");
        let fields: Vec<&str> = row.split(',').collect();
        assert_eq!(fields.len(), 12, "{row}");
        let pip: f64 = fields[5].parse().unwrap();
        let lot: f64 = fields[9].parse().unwrap();
        assert_eq!(pip, super::pip(symbol).unwrap(), "{symbol} PIP");
        assert_eq!(lot, lot_size(symbol).unwrap(), "{symbol} LotAmount");
        assert!(fields[1].parse::<f64>().unwrap() > 0.0, "{symbol} price");
        assert!(fields[10].parse::<f64>().unwrap() <= 0.0, "{symbol} commission is a negative percent");
    }
    let names: std::collections::HashSet<&str> = lines[1..].iter().map(|l| l.split(',').next().unwrap()).collect();
    assert_eq!(names.len(), n, "asset names are unique");
    println!("exported {n} assets");
}

/// Verifies login and the read-only BrokerAsset/BrokerHistory2 paths. No orders.
#[test]
#[ignore]
fn connects_and_reads_market_data() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let plugin = state::get().expect("state should be initialized after login");
    let (pair, _) = test_pair(plugin);
    println!("testing against {pair}");

    let price = asset_price(&pair);
    println!("{pair} price via all_mids: {price:?}");
    assert!(price.is_some(), "expected a price for {pair} from all_mids");

    let now_ole = unix_millis_to_ole(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64,
    );
    let candles = history(&pair, 0.0, now_ole, 60, 5);
    println!("{pair} last 5 hourly candles: {candles:?}");
    assert!(candles.is_some(), "expected candle history for {pair}");
}

/// The out-of-date warning must stay quiet on a pair that trades all the
/// time, or it would be noise on every run. The thin spot pair can go
/// hours without a trade, so for it the warning is only shown.
#[test]
#[ignore]
fn current_history_has_no_gaps_or_lag() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    const BAR_MS: i64 = 60_000;
    for symbol in [TEST_PERP, TEST_SPOT] {
        let bars = history(symbol, 0.0, unix_millis_to_ole(now_ms), 1, 100)
            .expect("history should succeed");
        // T6 carries the bar's close, a millisecond before the next opens
        let opens: Vec<i64> = bars
            .iter()
            .map(|b| ole_to_unix_millis(b.time) + 1 - BAR_MS)
            .collect();
        let problems = history_problems(&opens, now_ms, BAR_MS);
        println!("{symbol}: {} bars, problems {problems:?}", bars.len());
        if symbol == TEST_PERP {
            assert_eq!(bars.len(), 100, "{symbol}: a full lookback");
            assert!(problems.is_empty(), "{symbol}: {problems:?}");
        }
    }
}

/// Buys just above Hyperliquid's $10 minimum, checks trade status, sells
/// back, flattens any leftover. Spends a little testnet USDC (slippage only).
#[test]
#[ignore]
fn places_and_closes_a_spot_order() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let plugin = state::get().unwrap();
    let (pair, base_token) = test_pair(plugin);

    let (balance_before, ..) = account_balance().expect("account_balance before");

    let price = asset_price(&pair).expect("price for sizing");
    let real_qty = minimum_qty(price);
    let units = (real_qty * AMOUNT_SCALE).round() as i32;
    println!("{pair} price {price}, buying {real_qty} (~{:.2} USDC)", real_qty * price);

    let (trade_id, buy_price, buy_fill) =
        place_order(&pair, units, 0.0, false, 0.0).expect("buy order should succeed");
    println!("bought {buy_fill} {pair} @ {buy_price}, trade id {trade_id}");
    assert!(buy_fill > 0, "expected the IOC market buy to fill");

    let status = trade_status(trade_id).expect("trade_status after buy");
    println!("trade_status after buy: {status:?}");

    let (close_id, sell_price, sell_fill) =
        place_order(&pair, -units, 0.0, true, 0.0).expect("sell order should succeed");
    println!("sold {sell_fill} {pair} @ {sell_price}, trade id {close_id}");
    assert!(sell_fill > 0, "expected the IOC market sell to fill");

    // IOC can partially fill; sweep any remainder instead of leaving it open
    let leftover = flatten_base_balance(plugin, &pair, &base_token);
    if leftover > 0.0 {
        println!("swept {leftover} leftover {base_token} after partial sell fill");
    }

    let (balance_after, ..) = account_balance().expect("account_balance after");
    println!("USDC balance moved by {:.4}", balance_after - balance_before);
}

/// Covers the GTC + DO_CANCEL path, which the market-order tests never
/// reach: rests a buy far below market so it cannot fill, confirms the
/// exchange accepted it as resting, then cancels it. Buys nothing -- it
/// only locks a little USDC for as long as the order is open.
#[test]
#[ignore]
fn rests_and_cancels_a_limit_order() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let plugin = state::get().unwrap();
    let (pair, _) = test_pair(plugin);

    state::set_order_type(ORDER_TYPE_GTC);

    let price = asset_price(&pair).expect("price for sizing");
    let limit_px = price * 0.6; // deep below market: must not fill
    // the $10 minimum applies at the limit price, not the market price
    let real_qty = minimum_qty(limit_px);
    let units = (real_qty * AMOUNT_SCALE).round() as i32;
    println!("{pair} mid {price}, resting a buy for {real_qty} @ {limit_px}");

    let (trade_id, rest_price, fill) =
        place_order(&pair, units, limit_px, false, 0.0).expect("limit order should be accepted");
    assert_eq!(fill, 0, "a buy 40% below market must not fill");
    println!("resting as trade id {trade_id} @ {rest_price}");

    let status = trade_status(trade_id).expect("trade_status while resting");
    println!("trade_status while resting: {status:?}");
    let (.., profit, fill_state) = status;
    assert_eq!(fill_state, 0, "a resting order has filled nothing");
    assert_eq!(profit, 0.0, "a resting order must not accrue profit");

    cancel_order(trade_id).expect("cancel should succeed");
    println!("cancelled {trade_id}");

    // a second cancel must fail cleanly rather than panic or hang
    let second = cancel_order(trade_id);
    println!("second cancel (expected to fail): {second:?}");
    assert!(second.is_err(), "cancelling an already-cancelled order should error");

    state::set_order_type(1); // back to IOC for any later test in this process
}

/// Perps and spot round prices differently (6 vs 8 max decimals before
/// `sz_decimals`). Resolving the universe wrongly means every order is
/// rejected as an invalid price, so check the classification itself.
#[test]
#[ignore]
fn resolves_perp_and_spot_universes() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let plugin = state::get().unwrap();
    let (spot_pair, _) = test_pair(plugin);

    let perp = runtime::get()
        .block_on(resolve_asset(&plugin.info_client, TEST_PERP))
        .expect("perp should resolve");
    let spot = runtime::get()
        .block_on(resolve_asset(&plugin.info_client, &spot_pair))
        .expect("spot should resolve");

    println!("{TEST_PERP}: {perp:?} -> {} price decimals", perp.max_price_decimals());
    println!("{spot_pair}: {spot:?} -> {} price decimals", spot.max_price_decimals());

    assert!(perp.is_perp(), "{TEST_PERP} must resolve as a perp");
    assert!(!spot.is_perp(), "{spot_pair} must resolve as spot");
    assert!(perp.max_leverage > 1, "a perp should allow leverage");
    assert_eq!(
        perp.max_price_decimals() + 2,
        spot_decimals_for(&spot, perp.sz_decimals),
        "perp prices must allow exactly two fewer decimals than spot at equal sz_decimals"
    );
}

/// Spot allowance at a given `sz_decimals`, for comparison against a perp.
fn spot_decimals_for(_spot: &crate::assets::AssetInfo, sz_decimals: u32) -> u32 {
    8u32.saturating_sub(sz_decimals)
}

/// A short is the thing spot could never express. Opens one, checks the
/// position reports **negative**, then closes it with `closing = true` so
/// the order is reduce-only and cannot overshoot into a long.
/// How the raw figures behind `account_balance` relate, without the
/// figures themselves: whether the perp margin sits inside the spot hold
/// (a unified account) and what the plugin's equity differs from spot by.
fn raw_balances(plugin: &state::PluginState, when: &str) {
    let (perp, spot) = runtime::get().block_on(async {
        (
            plugin.info_client.user_state(plugin.address).await.unwrap(),
            plugin.info_client.user_token_balances(plugin.address).await.unwrap(),
        )
    });
    let num = |s: &str| s.parse::<f64>().unwrap_or(0.0);
    let usdc = spot.balances.iter().find(|b| b.coin == "USDC");
    let (total, hold) = usdc.map_or((0.0, 0.0), |b| (num(&b.total), num(&b.hold)));
    let margin = num(&perp.margin_summary.total_margin_used);
    let equity = account_balance().map(|(b, t, _)| b + t).unwrap_or(0.0);
    println!(
        "{when}: hold covers the perp margin: {}; plugin equity - spot total = {:.4}",
        (hold - margin).abs() < 0.01,
        equity - total
    );
}

/// Equity must not jump when a perp opens: on a unified account the perp
/// margin is already inside spot USDC (as hold), so adding the perp
/// account value on top counted it twice.
#[test]
#[ignore]
fn equity_is_counted_once_while_a_perp_is_open() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let plugin = state::get().unwrap();
    set_leverage(TEST_PERP, 1).expect("1x leverage");
    state::set_order_type(1); // IOC
    let equity = || account_balance().map(|(balance, trade_val, _)| balance + trade_val).unwrap();

    raw_balances(plugin, "flat");
    let before = equity();
    let price = asset_price(TEST_PERP).expect("price");
    let units = (minimum_qty(price) * AMOUNT_SCALE).round() as i32;
    let (id, _, fill) = place_order(TEST_PERP, units, 0.0, false, 0.0).expect("long should open");
    assert!(fill > 0, "expected the long to fill");
    std::thread::sleep(std::time::Duration::from_secs(2));
    raw_balances(plugin, "long open");
    let during = equity();
    close_trade(id, fill, 0.0).expect("long should close");
    std::thread::sleep(std::time::Duration::from_secs(2));
    raw_balances(plugin, "closed");
    let after = equity();
    println!("equity moved by {:.4} while open, {:.4} after closing", during - before, after - before);
    // A $10 round trip moves equity by cents; a double count moves it by
    // the whole margin.
    assert!((during - before).abs() < 1.0, "equity jumped by {:.2} while open", during - before);
    assert!((after - before).abs() < 1.0, "equity jumped by {:.2} after closing", after - before);
}

#[test]
#[ignore]
fn opens_and_closes_a_perp_short() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    set_leverage(TEST_PERP, 1).expect("1x leverage keeps this unleveraged");
    state::set_order_type(1); // IOC

    let flat = net_position(TEST_PERP).expect("net_position");
    assert!(flat.abs() < 1e-9, "start flat, found {flat}");

    let price = asset_price(TEST_PERP).expect("price for sizing");
    let qty = minimum_qty(price);
    let units = (qty * AMOUNT_SCALE).round() as i32;
    println!("{TEST_PERP} @ {price}, shorting {qty} (~{:.2} USDC)", qty * price);

    let (id, fill_px, fill) = place_order(TEST_PERP, -units, 0.0, false, 0.0).expect("short should open");
    assert!(fill > 0, "expected the short to fill");
    println!("short opened: {fill} @ {fill_px}, trade id {id}");

    let shorted = net_position(TEST_PERP).expect("net_position after short");
    println!("net position while short: {shorted}");
    assert!(shorted < 0.0, "a short must report a NEGATIVE position, got {shorted}");

    // closing=true -> reduce_only, so an oversized close flattens, never
    // flips. Close what filled: the order was rounded to the size step, and
    // closing the unrounded request left a step open.
    let (close_id, close_px, close_fill) =
        place_order(TEST_PERP, fill, 0.0, true, 0.0).expect("short should close");
    println!("short closed: {close_fill} @ {close_px}, trade id {close_id}");

    let after = net_position(TEST_PERP).expect("net_position after close");
    println!("net position after close: {after}");
    assert!(after.abs() < 1e-9, "position should be flat, got {after}");
}

/// A perp traded only in whole coins counts its lots in coins: an order
/// for a cheap coin would otherwise need more lots than Zorro's 32-bit
/// count holds. Opens the minimum long and closes it; costs cents.
#[test]
#[ignore]
fn trades_a_whole_coin_perp_in_lots_of_one_coin() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    set_leverage(WHOLE_COIN_PERP, 1).expect("1x leverage");
    state::set_order_type(1); // IOC
    assert_eq!(lot_size(WHOLE_COIN_PERP), Ok(1.0));
    assert!(check_lot_amount(WHOLE_COIN_PERP, 1.0).is_ok());
    let refused = check_lot_amount(WHOLE_COIN_PERP, 0.00001).unwrap_err();
    println!("{refused}");
    assert!(refused.contains("set LotAmount 1"));

    let price = asset_price(WHOLE_COIN_PERP).expect("price");
    let coins = minimum_qty(price).ceil();
    let (id, fill_px, fill) =
        place_order(WHOLE_COIN_PERP, coins as i32, 0.0, false, 0.0).expect("long should open");
    println!("{WHOLE_COIN_PERP}: {fill} lots @ {fill_px} for {coins} coins");
    assert_eq!(fill as f64, coins, "one lot is one coin");
    let held = net_position(WHOLE_COIN_PERP).expect("position");
    assert!((held - coins).abs() < 1e-9, "holding {held}");
    let (.., status) = trade_status(id).expect("status");
    assert_eq!(status, fill);

    let outcome = close_trade(id, fill, 0.0).expect("close");
    assert_eq!(outcome.remaining, 0.0);
    let after = net_position(WHOLE_COIN_PERP).expect("position");
    assert!(after.abs() < 1e-9, "left {after}");
}

/// reduce_only must stop a close from overshooting into an opposing
/// position -- the failure that would turn "close my long" into "open a
/// short" and quietly double the exposure.
#[test]
#[ignore]
fn oversized_close_flattens_instead_of_flipping() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    set_leverage(TEST_PERP, 1).expect("set leverage");
    state::set_order_type(1);

    let price = asset_price(TEST_PERP).expect("price");
    let qty = minimum_qty(price);
    let units = (qty * AMOUNT_SCALE).round() as i32;

    place_order(TEST_PERP, units, 0.0, false, 0.0).expect("long should open");
    let long = net_position(TEST_PERP).expect("net_position");
    assert!(long > 0.0, "expected a long, got {long}");
    println!("long open: {long}");

    // close with triple the size; reduce_only must cap it at flat
    place_order(TEST_PERP, -units * 3, 0.0, true, 0.0).expect("oversized close");
    let after = net_position(TEST_PERP).expect("net_position after");
    println!("net position after 3x oversized close: {after}");
    assert!(
        after >= -qty * 0.5,
        "reduce_only failed: close flipped into a short of {after}"
    );
}

/// Standalone cleanup: sells any leftover balance for the test pair.
#[test]
#[ignore]
fn flattens_leftover_balance() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let plugin = state::get().unwrap();
    let (pair, base_token) = test_pair(plugin);

    let held = flatten_base_balance(plugin, &pair, &base_token);
    if held == 0.0 {
        println!("no {base_token} balance to flatten");
    }
}

/// Cleanup: closes every perp position left open, with reduce-only market
/// orders, as a cut-short run can leave one.
#[test]
#[ignore]
fn flattens_leftover_perps() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let plugin = state::get().unwrap();
    let user_state = runtime::get().block_on(plugin.info_client.user_state(plugin.address)).expect("positions");
    for p in &user_state.asset_positions {
        let coin = p.position.coin.clone();
        let szi: f64 = p.position.szi.parse().unwrap_or(0.0);
        if szi == 0.0 {
            continue;
        }
        let lots = (szi / lot_size(&coin).expect("lot")).round() as i32;
        let result = place_order(&coin, -lots, 0.0, true, 0.0);
        println!("close {coin} {szi}: {result:?}");
    }
    let left = runtime::get().block_on(plugin.info_client.user_state(plugin.address)).expect("positions");
    let open: Vec<_> = left.asset_positions.iter().filter(|p| p.position.szi.parse::<f64>().unwrap_or(0.0) != 0.0).map(|p| p.position.coin.clone()).collect();
    assert!(open.is_empty(), "still open: {open:?}");
}

/// Zorro sends SET_LEVERAGE before every order with no SET_SYMBOL, so a
/// held request goes to the asset of the next order -- here BTC -- and not
/// to an asset named earlier. Reads both back after a re-login, so the
/// figures come from the exchange, then restores BTC to 1x. No orders.
#[test]
#[ignore]
fn a_held_leverage_goes_to_the_next_orders_asset() {
    const OTHER_PERP: &str = "BTC";
    login(None, BaseUrl::Testnet).expect("login should succeed");
    set_leverage(TEST_PERP, 1).expect("1x");
    set_leverage(OTHER_PERP, 1).expect("1x");

    state::request_leverage(2);
    assert_eq!(apply_leverage_request(OTHER_PERP), Ok(Some(2)));
    assert_eq!(apply_leverage_request(OTHER_PERP), Ok(None), "a request is used once");
    state::request_leverage(2);
    assert_eq!(apply_leverage_request(OTHER_PERP), Ok(None), "2x is already set: no request");

    login(None, BaseUrl::Testnet).expect("re-login should succeed");
    let other = current_leverage(OTHER_PERP);
    let test = current_leverage(TEST_PERP);
    set_leverage(OTHER_PERP, 1).expect("restore 1x");
    println!("{OTHER_PERP} {other:?}, {TEST_PERP} {test:?}");
    assert_eq!(other, Some(2), "the request must reach the order's asset");
    assert_eq!(test, Some(1), "and leave the other asset alone");

    state::request_leverage(1000);
    let refused = apply_leverage_request(OTHER_PERP).unwrap_err();
    println!("{refused}");
    assert!(refused.contains("exceeds the maximum"));
}

/// Leverage must be visible with no position open: the clearinghouse state
/// lists only open positions, so reading it there left `BrokerAsset`
/// reporting 1x margin and Zorro under-sizing the first entry after a
/// leverage change. Re-logs in between the two reads so the session cache
/// is empty and the figure has to come back from the exchange.
#[test]
#[ignore]
fn margin_reflects_leverage_while_flat() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let price = asset_price(TEST_PERP).expect("perp price");
    let full_notional = price / AMOUNT_SCALE;

    set_leverage(TEST_PERP, 1).expect("1x should be accepted");
    login(None, BaseUrl::Testnet).expect("re-login should succeed");
    let at_one = margin_cost_per_lot(TEST_PERP, price);

    set_leverage(TEST_PERP, 5).expect("5x should be accepted");
    login(None, BaseUrl::Testnet).expect("re-login should succeed");
    let at_five = margin_cost_per_lot(TEST_PERP, price);

    set_leverage(TEST_PERP, 1).expect("leverage should be restored to 1x");

    assert!(
        (at_one - full_notional).abs() < full_notional * 1e-9,
        "1x margin {at_one} should be the full notional {full_notional}"
    );
    assert!(
        (at_five * 5.0 - at_one).abs() < at_one * 1e-9,
        "5x margin {at_five} should be a fifth of {at_one}"
    );
}

/// A round trip must report what it actually cost. pProfit is gross by
/// contract, so a fee of zero here means Zorro's P&L silently overstates
/// every trade by the exchange's cut. Three in a row, because the fills
/// feed can lag the fill: a close fee read once was then lost now and
/// again. Costs a few cents.
#[test]
#[ignore]
fn a_round_trip_reports_the_fees_it_paid() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    set_leverage(TEST_PERP, 1).expect("1x");
    state::set_order_type(1); // IOC
    for round in 1..=3 {
        let price = asset_price(TEST_PERP).expect("perp price");
        let amount = (minimum_qty(price) * AMOUNT_SCALE).round() as i32;
        let (id, _, fill) = place_order(TEST_PERP, amount, 0.0, false, 0.0).expect("open should fill");
        assert!(fill != 0, "entry did not fill");

        // A BrokerTrade poll, as Zorro makes while the trade is open; it
        // also fetches an entry fee the feed had not indexed at the fill.
        let (_, _, cost, _, _) = trade_status(id).expect("status while open");
        let entry_fee = state::get_trade(id).expect("trade").entry_fee;
        println!("round {round}: entry fee {entry_fee}, cost while open {cost}");
        assert!(entry_fee > 0.0, "entry fee was never read back from the fills feed");
        assert!(cost < 0.0, "cost should be negative (money paid), got {cost}");

        // Through close_trade, the path BrokerSell2 takes: the close is its
        // own order, and its fee has to be booked against the trade it closed.
        let outcome = close_trade(id, fill, 0.0).expect("close should fill");
        let trade = state::get_trade(id).expect("trade");
        println!("round {round}: close fee {}, cost {}", outcome.fee, outcome.cost);
        assert!(trade.pending_close_oids.is_empty(), "a close fee is still pending after the wait");
        assert!(outcome.fee > 0.0, "the close reported no fee of its own");
        assert!(trade.close_fees > 0.0 && trade.total_fees() > entry_fee);
        assert!(
            (outcome.cost + trade.total_fees()).abs() < entry_fee,
            "Zorro's cost {} must carry both fees ({})",
            outcome.cost,
            trade.total_fees()
        );
    }
    assert!(net_position(TEST_PERP).unwrap().abs() < 1e-9, "flat");
}

/// Diagnostic: prints every open perp position with its funding so far.
/// Use it to confirm a live test left the account flat.
#[test]
#[ignore]
fn shows_open_positions() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let plugin = state::get().unwrap();
    let user_state = runtime::get()
        .block_on(plugin.info_client.user_state(plugin.address))
        .expect("user_state should succeed");
    if user_state.asset_positions.is_empty() {
        println!("flat: no open positions");
    }
    for p in &user_state.asset_positions {
        println!(
            "{}: szi={} entry={:?} funding_since_open={}",
            p.position.coin,
            p.position.szi,
            p.position.entry_px,
            p.position.cum_funding.since_open
        );
    }
    println!("margin used: {}", user_state.margin_summary.total_margin_used);
}

/// A stop must exist on the exchange, not only inside Zorro. Zorro's own
/// stops are virtual: it watches the price and sends a close when the level
/// is hit, which protects nothing once Zorro is shut down. This opens a
/// long with a stop far below the market, checks the exchange is holding
/// it, then confirms closing the trade takes it away -- a stop outliving
/// its position would act on whatever position came next.
#[test]
#[ignore]
fn a_stop_rests_on_the_exchange_and_leaves_with_the_trade() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let price = asset_price(TEST_PERP).expect("perp price");
    let qty = minimum_qty(price);
    let amount = (qty * AMOUNT_SCALE).round() as i32;
    // Far enough below that it cannot trigger during the test.
    let stop_dist = price * 0.10;

    set_leverage(TEST_PERP, 1).expect("1x");
    let (id, fill_px, fill) =
        place_order(TEST_PERP, amount, 0.0, false, stop_dist).expect("long should fill");
    assert!(fill != 0, "entry did not fill");

    let stop_oid = state::get_trade(id).expect("trade").stop_oid;
    println!("entry {fill_px}, stop oid {stop_oid:?}, trigger ~{}", fill_px - stop_dist);
    let stop_oid = stop_oid.expect("no stop was recorded for the trade");

    let plugin = state::get().unwrap();
    let open = runtime::get()
        .block_on(plugin.info_client.open_orders(plugin.address))
        .expect("open_orders should succeed");
    assert!(
        open.iter().any(|o| o.oid == stop_oid),
        "the exchange is not holding the stop: {open:?}"
    );

    let outcome = close_trade(id, fill, 0.0).expect("close should fill");
    assert!(outcome.remaining <= 0.0, "{} left open", outcome.remaining);

    let after = runtime::get()
        .block_on(plugin.info_client.open_orders(plugin.address))
        .expect("open_orders should succeed");
    assert!(
        !after.iter().any(|o| o.oid == stop_oid),
        "the stop outlived its position: {after:?}"
    );
    assert!(
        state::get_trade(id).expect("trade").stop_oid.is_none(),
        "the trade still thinks it has a stop"
    );
}

/// A take-profit rests on the exchange beside the stop, above a long, and
/// both leave with the trade. One perp round trip at the minimum size; the
/// exits are 10% away, so neither can fire during the test.
#[test]
#[ignore]
fn a_take_profit_rests_beside_the_stop_and_leaves_with_the_trade() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let price = asset_price(TEST_PERP).expect("perp price");
    let amount = (minimum_qty(price) * AMOUNT_SCALE).round() as i32;
    set_leverage(TEST_PERP, 1).expect("1x");
    state::set_take_profit(Some(price * 0.10));
    let (id, fill_px, fill) = place_order(TEST_PERP, amount, 0.0, false, price * 0.10).expect("long");
    let t = state::get_trade(id).expect("trade");
    let (stop, tp) = (t.stop_oid.expect("a stop"), t.tp_oid.expect("a take-profit"));

    let plugin = state::get().unwrap();
    let open = runtime::get().block_on(plugin.info_client.open_orders(plugin.address)).expect("open orders");
    let tp_order = open.iter().find(|o| o.oid == tp).expect("the exchange is not holding the take-profit");
    assert_eq!(tp_order.side, "A", "a long's take-profit sells");
    assert!(open.iter().any(|o| o.oid == stop));
    let status = runtime::get().block_on(plugin.info_client.query_order_by_oid(plugin.address, tp)).unwrap();
    let trigger: f64 = status.order.unwrap().order.trigger_px.parse().unwrap();
    assert!(trigger > fill_px * 1.05, "the take-profit is not above the entry: {trigger} vs {fill_px}");
    assert_eq!(trade_status(id).unwrap().4, fill, "neither exit has fired");

    close_trade(id, fill, 0.0).expect("close");
    let after = runtime::get().block_on(plugin.info_client.open_orders(plugin.address)).expect("open orders");
    assert!(!after.iter().any(|o| o.oid == tp || o.oid == stop), "an exit outlived its trade: {after:?}");
}

/// The spot close path as BrokerSell2 takes it, on the failures the Zorro
/// run hit: a buy that delivers less than it filled because the fee is
/// taken in the coin, a fee booked in the wrong currency, and a trade whose
/// last sliver no order can sell. Buys 4 whole PURR (~$18) and closes the
/// whole trade in one call; the sliver is booked as lost, because
/// Hyperliquid sweeps it from the wallet within minutes.
#[test]
#[ignore]
fn a_spot_trade_closes_whole_and_retires_what_cannot_be_sold() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let plugin = state::get().unwrap();
    let (pair, _) = pair_named(plugin, COARSE_SPOT);
    let price = asset_price(&pair).expect("price");
    // Whole coins, so the net (minus the fee) still floors to 3 = over $10.
    let coins = (15.0 / price).ceil();
    // PURR trades in whole coins, so one lot is one coin.
    let lot = lot_size(&pair).expect("lot");
    assert_eq!(lot, 1.0);
    let amount = (coins / lot).round() as i32;

    let (id, _, fill) = place_order(&pair, amount, 0.0, false, 0.0).expect("buy should fill");
    let trade = state::get_trade(id).expect("trade");
    println!("bought {coins} {pair}: Zorro told {fill} lots, entry fee {} USDC", trade.entry_fee);
    // The fee is a fraction of a coin: the trade holds less than it
    // bought, but in whole-coin lots Zorro is told the rounded size.
    let fee_in_coins = trade.entry_fee_in_coin;
    assert!(fee_in_coins > 0.0, "the fee must be taken in {pair}'s coin");
    assert!(trade.remaining_sz < coins && trade.remaining_sz > coins * 0.99);
    assert_eq!(fill, to_lots(trade.remaining_sz, lot));
    // 0.07% of ~$18 is ~$0.013; the same number read as coins would be ~0.003.
    assert!(
        trade.entry_fee > fee_in_coins * price * 0.9,
        "entry fee {} was booked in coins, not USDC ({fee_in_coins} coins)",
        trade.entry_fee
    );

    let outcome = close_trade(id, fill, 0.0).expect("whole-trade close should succeed");
    println!(
        "closed: told Zorro {} lots @ {}, fee {}, {} left",
        outcome.fill, outcome.price, outcome.fee, outcome.remaining
    );
    assert_eq!(outcome.remaining, 0.0, "the trade must not keep an unsellable sliver open");
    assert_eq!(outcome.fill.abs(), fill, "Zorro must be told the whole trade closed");
    assert!(state::get_trade(id).expect("trade").closed, "trade not marked closed");

    let (.., fill_state) = trade_status(id).expect("status");
    assert_eq!(fill_state, -1, "BrokerTrade must report the trade gone");
    let left = net_position(&pair).unwrap_or(0.0);
    println!("{pair} left in the wallet: {left}");
    assert!(left < 2.0, "{left} left: the close sold too little");

    // The sold coins earn the price move; the unsellable sliver earns
    // minus its cost. Booked at market instead, it hid about a coin's worth a cycle.
    let sold = (coins - 1.0).max(0.0);
    let sliver = trade.remaining_sz - sold;
    let expected = (outcome.price - trade.entry_price) * sold - trade.entry_price * sliver;
    println!("profit told to Zorro {:.4}, expected {expected:.4} ({sliver} lost)", outcome.profit);
    assert!(sliver > 0.0 && sliver < 1.0, "sliver {sliver} should be under one coin");
    assert!(
        (outcome.profit - expected).abs() < 0.01,
        "profit {} should book the sliver as lost ({expected})",
        outcome.profit
    );
}

/// Zorro's rollover comes from the live funding rate: a perp reports equal
/// and opposite figures for long and short, spot reports none, and a second
/// asset in the same minute is answered from the one snapshot.
#[test]
#[ignore]
fn reports_funding_as_rollover() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let (rate, oracle) = perp_funding(TEST_PERP).expect("a perp should have a funding rate");
    let (long, short) = rollover_per_lot(TEST_PERP);
    println!(
        "{TEST_PERP}: {:.6}%/h at {oracle} -> RollLong {long:e}, RollShort {short:e} per lot/day \
         ({:.4} USDC per coin)",
        rate * 100.0,
        long * AMOUNT_SCALE
    );
    assert!(oracle > 0.0);
    assert_eq!(long, -short, "long and short funding must mirror each other");
    assert!(
        (long + rate * 24.0 * oracle / AMOUNT_SCALE).abs() < 1e-15,
        "a long pays the daily rate on one lot's notional"
    );
    assert!(state::cached_funding("BTC").is_some(), "the snapshot should cover every perp");
    assert_eq!(rollover_per_lot(TEST_SPOT), (0.0, 0.0), "spot has no funding");
}

/// Prices come from the live feed: it starts with the session, agrees with
/// the HTTP mids, gives perp and spot a real two-sided book, answers from
/// memory, and is gone once the session ends.
#[test]
#[ignore]
fn streams_prices_over_the_live_feed() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let plugin = state::get().unwrap();
    let (spot_pair, _) = test_pair(plugin);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while crate::feed::mid(TEST_PERP).is_none() {
        assert!(std::time::Instant::now() < deadline, "no mids pushed within 10s");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    let mids = runtime::get().block_on(plugin.info_client.all_mids()).unwrap();
    for symbol in [TEST_PERP, spot_pair.as_str()] {
        let streamed = crate::feed::mid(symbol).expect("streamed mid");
        let polled: f64 = mids[symbol].parse().unwrap();
        let book = crate::feed::book(symbol).expect("a book within the first-request wait");
        let started = std::time::Instant::now();
        let (ask, spread) = quote(symbol).unwrap();
        let took = started.elapsed();
        println!(
            "{symbol}: mid {streamed} (http {polled}), bid {} ask {} spread {spread:.6} ({:.3}%), \
             quote in {took:?}",
            book.bid,
            book.ask,
            spread / ask * 100.0
        );
        assert!((streamed - polled).abs() / polled < 0.01, "streamed mid strays from http");
        assert!(book.bid <= book.ask && spread >= 0.0);
        assert!(spread > 0.0, "a live book should have a spread");
        assert!(took < std::time::Duration::from_millis(50), "a quote should come from memory");
    }

    crate::feed::stop();
    assert!(crate::feed::mid(TEST_PERP).is_none(), "a stopped feed must not answer");
    assert!(quote(TEST_PERP).is_some(), "prices fall back to http");
}


/// Post-only (SET_ORDERTYPE 4, Hyperliquid "Alo"): a buy under the bid
/// rests like any GTC order, and one priced through the ask is refused
/// instead of filling as a taker. Neither fills, so nothing is spent.
#[test]
#[ignore]
fn post_only_rests_or_is_refused_but_never_takes() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    state::set_order_type(ORDER_TYPE_POST_ONLY);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let book = loop {
        if let Some(book) = crate::feed::book(TEST_PERP) {
            break book;
        }
        assert!(std::time::Instant::now() < deadline, "no live book within 10s");
        std::thread::sleep(std::time::Duration::from_millis(100));
    };

    let under = book.bid * 0.95;
    let units = (minimum_qty(under) * AMOUNT_SCALE).round() as i32;
    let (id, px, fill) = place_order(TEST_PERP, units, under, false, 0.0)
        .expect("a post-only buy under the bid should rest");
    println!("rested post-only {TEST_PERP} buy as {id} @ {px}");
    assert_eq!(fill, 0, "a post-only order must not fill on entry");
    cancel_order(id).expect("cancel");

    let through = book.ask * 1.02;
    let units = (minimum_qty(through) * AMOUNT_SCALE).round() as i32;
    let refused = place_order(TEST_PERP, units, through, false, 0.0);
    println!("post-only buy through the ask: {refused:?}");
    let err = refused.expect_err("a post-only buy through the ask must be refused");
    assert!(err.contains("post-only"), "the refusal should say why: {err}");

    let market = place_order(TEST_PERP, units, 0.0, false, 0.0);
    assert!(market.is_err(), "a post-only market order must be refused before sending");

    state::set_order_type(1);
    assert_eq!(net_position(TEST_PERP).unwrap_or(0.0), 0.0, "nothing may have filled");
}

/// DO_MODIFY moves a resting order in place: the exchange then shows the
/// new price and size, Zorro's trade follows the order even if its id
/// changed, a post-only move through the book is refused without losing
/// the order, and a cancelled order cannot be modified. Nothing fills.
#[test]
#[ignore]
fn modifies_a_resting_order_in_place() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let plugin = state::get().unwrap();
    state::set_order_type(ORDER_TYPE_POST_ONLY);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let book = loop {
        if let Some(book) = crate::feed::book(TEST_PERP) {
            break book;
        }
        assert!(std::time::Instant::now() < deadline, "no live book within 10s");
        std::thread::sleep(std::time::Duration::from_millis(100));
    };

    let first = book.bid * 0.95;
    let units = (minimum_qty(first) * AMOUNT_SCALE).round() as i32;
    let (id, _, fill) = place_order(TEST_PERP, units, first, false, 0.0).expect("rest");
    assert_eq!(fill, 0);
    let before = state::get_trade(id).unwrap();

    let moved = book.bid * 0.93;
    let bigger = units * 3 / 2;
    let filled = modify_order(id, moved, bigger).expect("modify should be accepted");
    assert_eq!(filled, 0, "a buy 7% under the bid must not fill");
    let after = state::get_trade(id).unwrap();
    let on_exchange = runtime::get()
        .block_on(plugin.info_client.query_order_by_oid(plugin.address, after.oid))
        .unwrap()
        .order
        .expect("the modified order");
    println!(
        "modified {id}: oid {} -> {}, {} @ {} -> {} @ {} (exchange: {} @ {}, tif {:?})",
        before.oid, after.oid, before.entry_sz, before.entry_price, after.entry_sz,
        after.entry_price, on_exchange.order.sz, on_exchange.order.limit_px, on_exchange.order.tif
    );
    assert_eq!(on_exchange.status, "open");
    assert!((on_exchange.order.limit_px.parse::<f64>().unwrap() - after.entry_price).abs() < 1e-9);
    assert!((on_exchange.order.sz.parse::<f64>().unwrap() - after.entry_sz).abs() < 1e-9);
    assert!(after.entry_sz > before.entry_sz, "the size should have grown");
    assert_eq!(on_exchange.order.tif.as_deref(), Some("Alo"), "post-only must survive the modify");
    let (.., fill_state) = trade_status(id).expect("status");
    assert_eq!(fill_state, 0, "Zorro must see the modified order as resting, not gone");

    let refused = modify_order(id, book.ask * 1.02, 0);
    println!("post-only modify through the ask: {refused:?}");
    assert!(refused.is_err(), "a post-only modify through the ask must be refused");
    let (.., fill_state) = trade_status(id).expect("status");
    assert_eq!(fill_state, 0, "a refused modify must leave the order resting");

    cancel_order(id).expect("cancel");
    assert!(modify_order(id, moved, 0).is_err(), "a cancelled order cannot be modified");
    state::set_order_type(1);
    assert_eq!(net_position(TEST_PERP).unwrap_or(0.0), 0.0, "nothing may have filled");
}

/// Hyperliquid places a modified order post-only whatever it was, and
/// cancels the original before refusing a replacement that would trade.
/// The plugin must refuse a move through the book itself, so a GTC order
/// asked to cross keeps resting. Here on spot; the perp stress test does
/// the same on ETH.
#[test]
#[ignore]
fn a_modify_through_the_book_is_refused_and_the_order_keeps_resting() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let plugin = state::get().unwrap();
    state::set_order_type(2); // GTC
    let price = asset_price(TEST_SPOT).expect("price");
    let units = (minimum_qty(price) * 1.2 * AMOUNT_SCALE).round() as i32;
    let (id, _, fill) = place_order(TEST_SPOT, units, price * 0.97, false, 0.0).expect("rest");
    state::set_order_type(1);
    assert_eq!(fill, 0, "a buy 3% under the price must rest");

    let crossed = modify_order(id, price * 1.03, 0);
    println!("moved through the book: {crossed:?}");
    assert!(crossed.unwrap_err().contains("still rests"));
    let oid = state::get_trade(id).unwrap().oid;
    let order = runtime::get()
        .block_on(plugin.info_client.query_order_by_oid(plugin.address, oid))
        .unwrap()
        .order
        .expect("the order");
    assert_eq!(order.status, "open", "the original must still rest");
    cancel_order(id).expect("cancel");
}

/// Cleanup: cancels every order still resting on the account, for when a
/// test fails between placing an order and cancelling it.
#[test]
#[ignore]
fn cancels_leftover_orders() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let plugin = state::get().unwrap();
    let open = runtime::get()
        .block_on(plugin.info_client.open_orders(plugin.address))
        .expect("open orders");
    for order in &open {
        let result = runtime::get().block_on(plugin.exchange_client.cancel(
            ClientCancelRequest { asset: order.coin.clone(), oid: order.oid },
            None,
        ));
        println!("cancel {} {} {} @ {}: {result:?}", order.coin, order.side, order.sz, order.limit_px);
    }
    let left = runtime::get()
        .block_on(plugin.info_client.open_orders(plugin.address))
        .expect("open orders");
    assert!(left.is_empty(), "still resting: {left:?}");
}

/// DO_CANCEL(0) clears the resting orders but keeps the stop of a trade
/// still open, which is what protects that position. One perp round trip
/// and one resting perp buy far under the market.
#[test]
#[ignore]
fn cancelling_everything_keeps_the_stops_of_open_trades() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    let plugin = state::get().unwrap();
    let price = asset_price(TEST_PERP).expect("perp price");
    set_leverage(TEST_PERP, 1).expect("1x");
    let amount = (minimum_qty(price) * AMOUNT_SCALE).round() as i32;
    let (long, _, fill) = place_order(TEST_PERP, amount, 0.0, false, price * 0.10).expect("long should fill");
    assert!(fill != 0, "entry did not fill");
    let stop = state::get_trade(long).expect("trade").stop_oid.expect("a stop");

    state::set_order_type(ORDER_TYPE_GTC);
    let low = price * 0.6;
    let rest_amount = (minimum_qty(low) * AMOUNT_SCALE).round() as i32;
    let rested = place_order(TEST_PERP, rest_amount, low, false, 0.0);
    state::set_order_type(1);
    let (resting, _, rest_fill) = rested.expect("the buy should rest");
    assert_eq!(rest_fill, 0, "a buy 40% under the market must rest");
    let resting_oid = state::get_trade(resting).expect("trade").oid;

    let cancelled = cancel_all();
    let open = runtime::get()
        .block_on(plugin.info_client.open_orders(plugin.address))
        .expect("open orders");
    close_trade(long, fill, 0.0).expect("close");
    let n = cancelled.expect("cancel all");
    assert!(n >= 1, "nothing was cancelled");
    assert!(!open.iter().any(|o| o.oid == resting_oid), "the resting buy survived: {open:?}");
    assert!(open.iter().any(|o| o.oid == stop), "the open trade lost its stop: {open:?}");
    let (_, _, _, _, state) = trade_status(resting).expect("status");
    assert_eq!(state, NAY - 1, "the cancelled entry is not reported cancelled");
}

/// The dead-man's switch either arms and clears, or -- on an account under
/// the exchange's $1,000,000 volume bar, as the test account is -- is
/// refused with that reason and stays off. Either way nothing is left set.
#[test]
#[ignore]
fn sets_the_dead_man_switch_or_says_why_not() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    match set_deadman(60) {
        Ok(seconds) => {
            assert_eq!(seconds, 60);
            assert_eq!(deadman_seconds(), 60);
            renew_deadman();
            assert_eq!(set_deadman(0), Ok(0));
        }
        Err(e) => {
            println!("refused as expected: {e}");
            assert!(e.contains("enough volume"), "unexpected refusal: {e}");
        }
    }
    assert_eq!(deadman_seconds(), 0, "the switch must end off");
}

/// A TWAP entry is a Zorro trade that grows as slices fill; closing it
/// stops the TWAP and closes everything it bought. Costs ~$0.10: $110 is
/// the smallest TWAP the exchange takes, and only a few slices fill.
#[test]
#[ignore]
fn enters_as_a_twap_and_closes_what_filled() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    set_leverage(TEST_PERP, 1).expect("1x leverage");
    assert!(net_position(TEST_PERP).unwrap().abs() < 1e-9, "start flat");

    let price = asset_price(TEST_PERP).expect("price");
    let units = (110.0 / price * AMOUNT_SCALE).round() as i32;
    assert_eq!(set_twap_minutes(5), Some(5));
    state::set_order_type(2); // GTC, as Zorro sends it under TR_GTC
    let placed = place_order(TEST_PERP, units, 0.0, false, 0.0);
    set_twap_minutes(0); // whatever happened, later orders fill at once
    state::set_order_type(1);
    let (id, _, fill) = placed.expect("TWAP should start");
    assert_eq!(fill, 0, "a TWAP starts with nothing filled");

    // Slices come about every 30s; give two of them time to land.
    let mut seen = 0;
    for _ in 0..18 {
        let (open, _, cost, _, state) = trade_status(id).expect("status");
        assert!(state >= 0, "a running TWAP is not closed: {state}");
        if state > 0 {
            seen = state;
            println!("filled {state} lots at {open}, cost {cost}");
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(5));
    }
    assert!(seen > 0, "no slice filled in 90s");
    let held = net_position(TEST_PERP).unwrap();
    assert!(held * AMOUNT_SCALE >= seen as f64 - 1.0,
        "the exchange holds at least what Zorro was told: {held} vs {seen} lots");

    let outcome = close_trade(id, seen, 0.0).expect("close should stop the TWAP and close");
    println!("closed {} @ {}, profit {}, cost {}", outcome.fill, outcome.price, outcome.profit, outcome.cost);
    assert_eq!(outcome.remaining, 0.0, "everything the TWAP filled is closed");
    assert!(net_position(TEST_PERP).unwrap().abs() < 1e-9, "flat after the close");

    // A TWAP left running would buy again within a slice.
    std::thread::sleep(std::time::Duration::from_secs(40));
    assert!(net_position(TEST_PERP).unwrap().abs() < 1e-9, "the TWAP is really stopped");
    assert_eq!(trade_status(id).unwrap().4, -1, "the trade reads as closed");
}

/// DO_CANCEL stops a TWAP and keeps what filled; with nothing filled the
/// trade is simply gone.
#[test]
#[ignore]
fn cancels_a_twap_entry() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    set_leverage(TEST_PERP, 1).expect("1x leverage");
    let price = asset_price(TEST_PERP).expect("price");
    let units = (110.0 / price * AMOUNT_SCALE).round() as i32;
    set_twap_minutes(5);

    // Sent as IOC, Zorro would never follow it: refused before sending.
    state::set_order_type(1);
    let untracked = place_order(TEST_PERP, units, 0.0, false, 0.0);
    println!("IOC TWAP: {untracked:?}");
    assert!(untracked.unwrap_err().contains("TR_GTC"));

    // Under the exchange's $100 minimum: refused here, before sending.
    state::set_order_type(2);
    let small = place_order(TEST_PERP, units / 2, 0.0, false, 0.0);
    println!("undersized TWAP: {small:?}");
    assert!(small.unwrap_err().contains("at least $100"));

    let placed = place_order(TEST_PERP, units, 0.0, false, 0.0);
    set_twap_minutes(0);
    state::set_order_type(1);
    let (id, _, _) = placed.expect("TWAP should start");
    cancel_order(id).expect("DO_CANCEL stops the TWAP");
    let (_, _, _, _, state) = trade_status(id).unwrap();
    println!("after cancel: state {state}");
    if state > 0 {
        // A first slice beat the cancel: it is a real position, so close it.
        close_trade(id, state, 0.0).expect("close the filled slice");
    } else {
        assert_eq!(state, crate::ffi::NAY - 1, "nothing filled: gone like a cancelled order");
    }
    assert!(net_position(TEST_PERP).unwrap().abs() < 1e-9, "flat at the end");
}

/// Cleanup: stops any TWAP left running by a failed test, then flattens
/// the test perp.
#[test]
#[ignore]
fn stops_leftover_twaps() {
    login(None, BaseUrl::Testnet).expect("login should succeed");
    for (id, coin) in running_twaps() {
        println!("stopping TWAP {id} on {coin}: {:?}", cancel_twap_by_id(&coin, id));
    }
    std::thread::sleep(std::time::Duration::from_secs(2));
    let held = net_position(TEST_PERP).unwrap();
    if held.abs() > 0.0 {
        state::set_order_type(1);
        let units = (held.abs() * AMOUNT_SCALE).round() as i32;
        println!("flatten {held}: {:?}", place_order(TEST_PERP, if held > 0.0 { -units } else { units }, 0.0, true, 0.0));
    }
    assert!(running_twaps().is_empty(), "a TWAP is still running");
    assert!(net_position(TEST_PERP).unwrap().abs() < 1e-9, "flat");
}
