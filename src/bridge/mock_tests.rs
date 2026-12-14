//! Offline tests of the plugin against the pretend exchange in `mock`:
//! the same paths the live tests take, without a network or an account.
//! Every figure is made up.

use super::mock::{self, PERP, SPOT, START_USDC, WHOLE_PERP};
use super::*;

/// Lots of ETH worth about `usd` at the mock's price.
fn eth_lots(usd: f64) -> i32 {
    (usd / 2000.0 * AMOUNT_SCALE).round() as i32
}

fn now_ole() -> f64 {
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as f64;
    ms / 86_400_000.0 + 25569.0
}

#[test]
fn logs_in_and_reads_the_market() {
    let _s = mock::session();
    assert_eq!(asset_price(PERP), Some(2000.0));
    assert_eq!(quote(PERP), Some((2000.0, 0.0)));
    assert_eq!(asset_price("NOPE"), None);
    assert_eq!(lot_size(PERP), Ok(1.0 / AMOUNT_SCALE));
    assert_eq!(lot_size(WHOLE_PERP), Ok(1.0));
    assert_eq!(lot_size(SPOT), Ok(1.0));
    assert!(pip(PERP).unwrap() > 0.0);
    assert!(lot_size("NOPE").is_err());
    assert!(check_lot_amount(PERP, 1.0 / AMOUNT_SCALE).is_ok());
    assert!(check_lot_amount(WHOLE_PERP, 1.0 / AMOUNT_SCALE).is_err());
}

#[test]
fn a_missing_price_says_why() {
    let _s = mock::session();
    let why = asset_price_why("NOPE").unwrap_err();
    assert!(why.contains("lists no price for NOPE"), "{why}");
}

#[test]
fn a_price_outage_is_logged_once_with_its_reason_and_its_end_once() {
    let sym = "OUTAGE-TEST";
    assert_eq!(price_line(sym, Ok(())), None, "nothing to say while prices come");
    let first = price_line(sym, Err("feed down")).unwrap();
    assert!(first.contains("TRADING OUTAGE-TEST STOPPED: feed down"), "{first}");
    assert_eq!(price_line(sym, Err("feed down")), None, "not again every tick");
    assert!(price_line(sym, Err("request failed")).unwrap().contains("request failed"));
    assert!(price_line(sym, Ok(())).unwrap().contains("trading OUTAGE-TEST resumes"));
    assert_eq!(price_line(sym, Ok(())), None);
}

#[test]
fn a_cached_price_is_reused_for_a_moment() {
    let _s = mock::session();
    asset_price(PERP);
    asset_price(SPOT);
    asset_price(WHOLE_PERP);
    assert_eq!(mock::with(|ex| ex.count("allMids")), 1, "one request serves every asset");
    mock::set_mid(PERP, 2100.0);
    assert_eq!(asset_price(PERP), Some(2100.0));
}

#[test]
fn reads_the_account() {
    let _s = mock::session();
    let (balance, trade_val, margin) = account_balance().expect("account");
    assert!(balance >= START_USDC, "classic: spot and perp are added");
    assert_eq!((trade_val, margin), (0.0, 0.0));
    assert_eq!(net_position(PERP), Some(0.0));
    assert_eq!(net_position(SPOT), Some(0.0));
    assert_eq!(net_position("NOPE"), None);
}

#[test]
fn a_perp_long_opens_reports_and_closes() {
    let _s = mock::session();
    let (id, price, fill) = place_order(PERP, eth_lots(15.0), 0.0, false, 0.0).expect("long");
    assert_eq!(price, 2000.0);
    assert_eq!(fill, eth_lots(15.0));
    assert!(net_position(PERP).unwrap() > 0.0);

    let (open, close, cost, profit, lots) = trade_status(id).expect("status");
    assert_eq!((open, close, lots), (2000.0, 2000.0, fill));
    assert!(cost < 0.0, "the fee is a cost: {cost}");
    assert_eq!(profit, 0.0);

    mock::set_mid(PERP, 2010.0);
    let (_, close, _, profit, _) = trade_status(id).expect("status");
    assert_eq!(close, 2010.0);
    assert!(profit > 0.0, "a long gains when the price rises: {profit}");
    let (_, trade_val, margin) = account_balance().unwrap();
    assert!(trade_val > 0.0 && margin > 0.0, "an open long shows P&L and margin");
    assert!(trade_funding(PERP, 0.0075) != 0.0);

    let half = close_trade(id, fill / 2, 0.0).expect("half");
    assert!(half.remaining > 0.0);
    // The half rounds down to the size step; Zorro then asks for what is left.
    assert_eq!(half.fill.abs() + to_lots(half.remaining, 1.0 / AMOUNT_SCALE), fill);
    let rest = close_trade(id, to_lots(half.remaining, 1.0 / AMOUNT_SCALE), 0.0).expect("rest");
    assert_eq!(rest.remaining, 0.0);
    assert!(rest.profit > 0.0);
    assert_eq!(net_position(PERP), Some(0.0));
    assert_eq!(trade_status(id).unwrap().4, -1, "a closed trade reports -1");
}

#[test]
fn a_perp_short_is_negative() {
    let _s = mock::session();
    let (id, _, fill) = place_order(PERP, -eth_lots(15.0), 0.0, false, 0.0).expect("short");
    assert!(fill != 0);
    assert!(net_position(PERP).unwrap() < 0.0);
    mock::set_mid(PERP, 1990.0);
    assert!(trade_status(id).unwrap().3 > 0.0, "a short gains when the price falls");
    // Zorro closes a short with a negative amount.
    assert!(close_trade(id, fill.abs(), 0.0).is_err(), "a reduce-only buy-side mistake is refused");
    let out = close_trade(id, -fill.abs(), 0.0).expect("close");
    assert_eq!(out.remaining, 0.0);
    assert_eq!(net_position(PERP), Some(0.0));
}

#[test]
fn an_order_under_the_minimum_or_of_nothing_is_refused() {
    let _s = mock::session();
    assert!(place_order(PERP, 0, 0.0, false, 0.0).is_err());
    assert!(place_order(PERP, eth_lots(2.0), 0.0, false, 0.0).is_err());
    assert!(place_order("NOPE", 100, 0.0, false, 0.0).is_err());
    assert!(close_trade(424_242, 1, 0.0).is_err());
    assert!(cancel_order(424_242).is_err());
    assert_eq!(trade_status(424_242), None);
}

#[test]
fn a_stop_rests_on_the_exchange_and_goes_with_the_trade() {
    let _s = mock::session();
    let (id, _, fill) = place_order(PERP, eth_lots(15.0), 0.0, false, 200.0).expect("long");
    let stop = state::get_trade(id).unwrap().stop_oid.expect("a stop");
    assert!(mock::with(|ex| ex.open_orders()).contains(&stop));
    let trigger = mock::with(|ex| ex.orders[&stop].px);
    assert!((trigger - 1800.0).abs() < 1.0, "the stop sits its distance below: {trigger}");
    close_trade(id, fill, 0.0).expect("close");
    assert!(state::get_trade(id).unwrap().stop_oid.is_none());
    assert!(!mock::with(|ex| ex.open_orders()).contains(&stop));
}

#[test]
fn a_stop_too_far_away_is_refused() {
    let _s = mock::session();
    assert!(place_order(PERP, eth_lots(15.0), 0.0, false, 5000.0).is_err() || mock::logged("stop"));
}

#[test]
fn a_limit_order_rests_moves_and_cancels() {
    let _s = mock::session();
    state::set_order_type(ORDER_TYPE_GTC);
    let (id, _, fill) = place_order(PERP, eth_lots(15.0), 1900.0, false, 0.0).expect("rest");
    state::set_order_type(1);
    assert_eq!(fill, 0, "a buy under the market rests");
    assert_eq!(trade_status(id).unwrap().4, 0, "resting: nothing filled");

    assert_eq!(modify_order(id, 1950.0, 0), Ok(0));
    let moved = state::get_trade(id).unwrap();
    assert_eq!(moved.entry_price, 1950.0);
    assert!(modify_order(id, 2100.0, 0).is_err(), "a move through the book is refused");

    cancel_order(id).expect("cancel");
    assert_eq!(trade_status(id).unwrap().4, NAY - 1, "a cancelled order is reported cancelled");
}

#[test]
fn a_resting_order_that_fills_becomes_the_trade() {
    let _s = mock::session();
    state::set_order_type(ORDER_TYPE_GTC);
    let (id, _, _) = place_order(PERP, eth_lots(15.0), 1900.0, false, 0.0).expect("rest");
    state::set_order_type(1);
    let oid = state::get_trade(id).unwrap().oid;
    mock::with(|ex| {
        let o = ex.orders.get_mut(&oid).unwrap();
        o.status = "filled".into();
        o.sz = 0.0;
        ex.fills.push(serde_json::json!({"closedPnl": "0", "coin": PERP, "crossed": false, "dir": "Open Long",
            "hash": "0x0", "oid": oid, "px": "1900", "side": "B", "startPosition": "0", "sz": "0.0075",
            "time": 1, "fee": "0.001", "tid": 99, "feeToken": "USDC"}));
        ex.positions.insert(PERP.into(), (0.0075, 1900.0));
    });
    let (_, _, cost, _, lots) = trade_status(id).unwrap();
    assert_eq!(lots, eth_lots(15.0));
    assert!(cost < 0.0);
}

#[test]
fn a_post_only_order_that_would_cross_is_refused() {
    let _s = mock::session();
    state::set_order_type(ORDER_TYPE_POST_ONLY);
    let crossing = place_order(PERP, eth_lots(15.0), 2100.0, false, 0.0);
    let resting = place_order(PERP, eth_lots(15.0), 1900.0, false, 0.0);
    state::set_order_type(1);
    assert!(crossing.is_err(), "{crossing:?}");
    assert_eq!(resting.expect("rests").2, 0);
}

#[test]
fn a_spot_round_trip_retires_the_unsellable_sliver() {
    let _s = mock::session();
    let (id, _, fill) = place_order(SPOT, 4, 0.0, false, 0.0).expect("buy");
    assert!(fill > 0);
    let held = net_position(SPOT).unwrap();
    assert!(held > 0.0 && held < 4.0, "the fee is paid in the coin: {held}");
    let (_, _, cost, _, _) = trade_status(id).unwrap();
    assert!(cost < 0.0);
    let out = close_trade(id, fill, 0.0).expect("sell");
    assert_eq!(out.remaining, 0.0, "the sliver is retired with the trade");
    assert!(mock::logged("cannot be sold"));
}

#[test]
fn leverage_is_set_checked_and_reported_as_margin() {
    let _s = mock::session();
    assert_eq!(set_leverage(PERP, 1), Ok(true));
    assert_eq!(mock::with(|ex| ex.leverage[PERP]), 1);
    assert_eq!(set_leverage(PERP, 1), Ok(false), "unchanged: nothing sent");
    assert_eq!(mock::with(|ex| ex.count("exchange:updateLeverage")), 1);
    assert!(set_leverage(PERP, 0).is_err());
    assert!(set_leverage(PERP, 99).is_err(), "over the asset's maximum");
    assert!(set_leverage(SPOT, 1).is_ok());
    assert!(set_leverage(SPOT, 2).is_err(), "spot has no leverage");
    let one = margin_cost_per_lot(PERP, 2000.0);
    set_leverage(PERP, 5).unwrap();
    let five = margin_cost_per_lot(PERP, 2000.0);
    assert!((one / five - 5.0).abs() < 1e-9, "{one} {five}");
    assert_eq!(margin_cost_per_lot(SPOT, 4.5), 4.5);

    state::request_leverage(2);
    assert_eq!(apply_leverage_request(PERP), Ok(Some(2)));
    assert_eq!(apply_leverage_request(PERP), Ok(None), "used up");
}

#[test]
fn rollover_is_funding_for_perps_only() {
    let _s = mock::session();
    let (long, short) = rollover_per_lot(PERP);
    assert!(long < 0.0 && short > 0.0, "positive funding: longs pay: {long} {short}");
    assert_eq!(rollover_per_lot(SPOT), (0.0, 0.0));
}

#[test]
fn history_has_a_bar_per_minute() {
    let _s = mock::session();
    let end = now_ole() - 1.0 / 1440.0;
    let start = end - 30.0 / 1440.0;
    let bars = history(PERP, start, end, 1, 20).expect("bars");
    assert_eq!(bars.len(), 20);
    assert!(bars.windows(2).all(|w| w[0].time > w[1].time), "newest first");
    assert!(bars.iter().all(|b| b.f_close == 2000.0));
    let hourly = history(PERP, end - 0.5, end, 60, 5).expect("hourly bars");
    assert!(!hourly.is_empty());
    assert!(history("NOPE", start, end, 1, 5).is_none_or(|b| b.is_empty()));
}

#[test]
fn exports_every_asset() {
    let _s = mock::session();
    let path = std::env::temp_dir().join(format!("lz-export-{}.csv", std::process::id()));
    let n = export_assets(path.to_str().unwrap()).expect("export");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert_eq!(n, 3);
    assert!(text.contains("ETH-PERP,") && text.contains("kPEPE-PERP,") && text.contains("PURR/USDC,"), "{text}");
}

#[test]
fn cancelling_everything_keeps_the_stops_of_open_trades() {
    let _s = mock::session();
    let (long, _, _) = place_order(PERP, eth_lots(15.0), 0.0, false, 200.0).expect("long");
    let stop = state::get_trade(long).unwrap().stop_oid.unwrap();
    state::set_order_type(ORDER_TYPE_GTC);
    let (resting, _, _) = place_order(PERP, eth_lots(15.0), 1900.0, false, 0.0).expect("rest");
    state::set_order_type(1);
    assert_eq!(cancel_all(), Ok(1));
    assert_eq!(mock::with(|ex| ex.open_orders()), vec![stop]);
    assert_eq!(trade_status(resting).unwrap().4, NAY - 1);
}

#[test]
fn a_restart_reads_the_trades_back() {
    let _s = mock::session();
    let (id, _, fill) = place_order(PERP, eth_lots(15.0), 0.0, false, 200.0).expect("long");
    mock::restart();
    assert!(mock::logged("read back from the trade journal"));
    let back = state::get_trade(id).expect("the restart lost the trade");
    assert!(back.stop_oid.is_some());
    assert_eq!(trade_status(id).unwrap().4, fill);
    assert!(state::register_trade(PERP, 1, true, 1.0, 1.0) > id, "ids go on from the last");
    close_trade(id, fill, 0.0).expect("close after the restart");
}

#[test]
fn a_stop_that_fired_while_away_closes_its_trade() {
    let _s = mock::session();
    let (id, _, _) = place_order(PERP, eth_lots(15.0), 0.0, false, 200.0).expect("long");
    let stop = state::get_trade(id).unwrap().stop_oid.unwrap();
    mock::trigger(stop);
    mock::restart();
    assert!(state::get_trade(id).unwrap().closed);
    assert!(mock::logged("closed by its stop"));
    assert_eq!(trade_status(id).unwrap().4, -1);
}

#[test]
fn a_trade_closed_by_hand_while_away_is_retired() {
    let _s = mock::session();
    let (id, _, _) = place_order(PERP, eth_lots(15.0), 0.0, false, 200.0).expect("long");
    let stop = state::get_trade(id).unwrap().stop_oid.unwrap();
    mock::with(|ex| {
        ex.positions.insert(PERP.into(), (0.0, 0.0));
        ex.orders.get_mut(&stop).unwrap().status = "canceled".into();
    });
    mock::restart();
    let back = state::get_trade(id).unwrap();
    assert!(back.closed);
    assert!(back.stop_oid.is_none());
    assert!(mock::logged("is no longer on the exchange"));
}

#[test]
fn a_long_and_a_short_of_one_coin_are_not_retired_for_netting_flat() {
    let _s = mock::session();
    let (long, _, _) = place_order(PERP, eth_lots(15.0), 0.0, false, 0.0).expect("long");
    let (short, _, _) = place_order(PERP, -eth_lots(15.0), 0.0, false, 0.0).expect("short");
    assert_eq!(net_position(PERP), Some(0.0));
    mock::restart();
    assert!(!state::get_trade(long).unwrap().closed);
    assert!(!state::get_trade(short).unwrap().closed);
}

#[test]
fn a_cancelled_entry_is_not_carried_into_the_next_start() {
    let _s = mock::session();
    state::set_order_type(ORDER_TYPE_GTC);
    let (resting, _, _) = place_order(PERP, eth_lots(15.0), 1900.0, false, 0.0).expect("rest");
    let (kept, _, _) = place_order(PERP, eth_lots(15.0), 1850.0, false, 0.0).expect("rest");
    state::set_order_type(1);
    let oid = state::get_trade(resting).unwrap().oid;
    mock::with(|ex| ex.orders.get_mut(&oid).unwrap().status = "canceled".into());
    mock::restart();
    assert!(state::get_trade(resting).unwrap().closed, "the cancelled entry came back as a trade");
    assert!(!state::get_trade(kept).unwrap().closed, "a still-resting entry was dropped");
}

#[test]
fn a_journal_that_cannot_be_read_is_reported() {
    let _s = mock::session();
    let path = crate::journal::path(mock::address(), false);
    std::fs::write(&path, "not json").unwrap();
    mock::restart();
    assert!(mock::logged("trades opened before this start are not tracked"));
}

#[test]
fn a_late_fee_is_booked_when_it_turns_up() {
    let _s = mock::session();
    mock::with(|ex| ex.hide_fills = true);
    let (id, _, _) = place_order(PERP, eth_lots(15.0), 0.0, false, 0.0).expect("long");
    assert!(!state::get_trade(id).unwrap().entry_fee_final);
    mock::with(|ex| ex.hide_fills = false);
    trade_status(id).unwrap();
    let t = state::get_trade(id).unwrap();
    assert!(t.entry_fee_final && t.entry_fee > 0.0);
}

#[test]
fn a_twap_entry_runs_and_stops() {
    let _s = mock::session();
    assert_eq!(set_twap_minutes(5), Some(5));
    assert_eq!(set_twap_minutes(2), None, "under the exchange's 5 minutes");
    state::set_order_type(ORDER_TYPE_GTC);
    let placed = place_order(PERP, eth_lots(150.0), 0.0, false, 0.0);
    let refused = place_order(PERP, eth_lots(50.0), 0.0, false, 0.0);
    set_twap_minutes(0);
    state::set_order_type(1);
    let (id, _, fill) = placed.expect("twap");
    assert_eq!(fill, 0);
    assert!(refused.is_err(), "under $100");
    assert!(state::get_trade(id).unwrap().twap_id.is_some());
    assert_eq!(trade_status(id).unwrap().4, 0, "nothing sliced yet");
    assert_eq!(running_twaps().len(), 1);
    cancel_order(id).expect("stop the twap");
    assert!(running_twaps().is_empty());
}

#[test]
fn the_dead_man_switch_says_why_it_is_refused() {
    let _s = mock::session();
    let refused = set_deadman(60);
    assert!(refused.unwrap_err().contains("1000000"));
    assert_eq!(deadman_seconds(), 0);
    assert!(set_deadman(5).is_err(), "under 30 s");
}


#[test]
fn the_dead_man_switch_arms_renews_and_clears() {
    let _s = mock::session();
    mock::with(|ex| ex.deadman_ok = true);
    assert!(set_deadman(99_999).is_err(), "over a day");
    assert_eq!(set_deadman(60), Ok(60));
    assert_eq!(deadman_seconds(), 60);
    let sent = || mock::with(|ex| ex.count("exchange:scheduleCancel"));
    assert_eq!(sent(), 1);

    renew_deadman();
    assert_eq!(sent(), 1, "not due yet");
    deadman::backdate(std::time::Duration::from_secs(21));
    renew_deadman();
    assert_eq!(sent(), 2, "a third of the window on: renewed");

    // A failing renewal is logged once, and its recovery once.
    mock::with(|ex| ex.deadman_ok = false);
    deadman::backdate(std::time::Duration::from_secs(21));
    renew_deadman();
    renew_deadman();
    assert_eq!(mock::log().iter().filter(|l| l.contains("not renewed")).count(), 1);
    mock::with(|ex| ex.deadman_ok = true);
    renew_deadman();
    assert!(mock::logged("renewed again"));

    assert_eq!(set_deadman(0), Ok(0));
    assert_eq!(deadman_seconds(), 0);
    assert_eq!(set_deadman(0), Ok(0), "already off: nothing sent");
    renew_deadman();
    assert_eq!(sent(), 6);
}

#[test]
fn a_dead_man_request_that_fails_leaves_it_off() {
    let _s = mock::session();
    mock::with(|ex| ex.replies.insert("exchange:scheduleCancel".into(), "garbage".into()));
    assert!(set_deadman(60).unwrap_err().contains("request failed"));
    assert_eq!(deadman_seconds(), 0);
    state::forget_process();
    assert!(set_deadman(60).unwrap_err().contains("not logged in"));
}

#[test]
fn a_sub_account_is_traded_with_its_address_as_the_vault() {
    let _s = mock::session();
    let master = format!("{:#x}", mock::address());
    let sub = alloy::primitives::Address::repeat_byte(9);
    let sub_text = format!("{sub:#x}");

    // Another master's sub-account is refused at login.
    let other = format!("{:#x}", alloy::primitives::Address::repeat_byte(7));
    mock::with(|ex| ex.subs.insert(sub_text.clone(), other));
    assert!(mock::login_as(&mock::key(), &sub_text).unwrap_err().contains("sub-account of"));

    // The master's key trades it: reads ask for the sub-account, orders carry it.
    mock::with(|ex| ex.subs.insert(sub_text.clone(), master.clone()));
    assert_eq!(mock::login_as(&mock::key(), &sub_text), Ok(sub));
    assert!(mock::logged("trading sub-account"));
    account_balance().unwrap();
    let asked = mock::with(|ex| ex.seen.iter().rev().find(|(k, _)| k == "clearinghouseState").unwrap().1["user"].clone());
    assert_eq!(asked.as_str().unwrap().to_lowercase(), sub_text);
    place_order(PERP, eth_lots(15.0), 0.0, false, 0.0).expect("the master signs for its sub-account");
    let vault = mock::with(|ex| ex.seen.iter().rev().find(|(k, _)| k == "exchange:order").unwrap().1["vaultAddress"].clone());
    assert_eq!(vault.as_str().unwrap().to_lowercase(), sub_text, "the order names the sub-account");

    // An API wallet of the master trades it the same way.
    let agent: alloy::primitives::Address =
        mock::agent_key().parse::<alloy::signers::local::PrivateKeySigner>().unwrap().address();
    mock::with(|ex| ex.agents.insert(format!("{agent:#x}"), master.clone()));
    assert_eq!(mock::login_as(&mock::agent_key(), &sub_text), Ok(sub));
    place_order(PERP, eth_lots(15.0), 0.0, false, 0.0).expect("the master's API wallet signs for it");

    // The master's own account still trades without a vault.
    assert_eq!(mock::login_as(&mock::key(), " "), Ok(mock::address()));
    place_order(PERP, eth_lots(15.0), 0.0, false, 0.0).unwrap();
    let vault = mock::with(|ex| ex.seen.iter().rev().find(|(k, _)| k == "exchange:order").unwrap().1["vaultAddress"].clone());
    assert!(vault.is_null(), "no vault on the master's own orders");
}

#[test]
fn an_api_wallet_trades_the_account_that_approved_it() {
    let _s = mock::session();
    let account = mock::address();
    let agent: alloy::primitives::Address =
        mock::agent_key().parse::<alloy::signers::local::PrivateKeySigner>().unwrap().address();
    let account_text = format!("{account:#x}");

    let refused = mock::login_as(&mock::agent_key(), &account_text);
    assert!(refused.unwrap_err().contains("not an API wallet"));
    assert!(mock::login_as(&mock::agent_key(), "not an address").unwrap_err().contains("User must be"));

    let other = format!("{:#x}", alloy::primitives::Address::repeat_byte(7));
    mock::with(|ex| ex.agents.insert(format!("{agent:#x}"), other.clone()));
    assert!(mock::login_as(&mock::agent_key(), &account_text).unwrap_err().contains("not of"));

    mock::with(|ex| ex.agents.insert(format!("{agent:#x}"), account_text.clone()));
    assert_eq!(mock::login_as(&mock::agent_key(), &account_text), Ok(account));
    assert!(mock::logged("with its API wallet"));
    assert_eq!(state::get().unwrap().address, account, "everything is read from the account");
    account_balance().unwrap();
    let asked = mock::with(|ex| ex.seen.iter().rev().find(|(k, _)| k == "clearinghouseState").unwrap().1["user"].clone());
    assert_eq!(asked.as_str().unwrap().to_lowercase(), account_text);
    place_order(PERP, eth_lots(15.0), 0.0, false, 0.0).expect("the API wallet signs an order");

    // The account's own key needs no User, and the same address as User is fine.
    assert_eq!(mock::login_as(&mock::key(), &account_text), Ok(account));
    assert_eq!(mock::login_as(&mock::key(), " "), Ok(account));
}

#[test]
fn a_market_order_refused_as_far_from_the_oracle_is_sent_closer() {
    let _s = mock::session();
    // The book sits 8% under the oracle: 5% under the bid is past the band.
    mock::with(|ex| ex.oracle.insert(WHOLE_PERP.into(), 0.005 * 1.08));
    let (id, _, fill) = place_order(WHOLE_PERP, 3000, 0.0, false, 0.0).expect("buy");
    let out = close_trade(id, fill, 0.0).expect("the close is sent closer to the book");
    assert_eq!(out.remaining, 0.0);
    assert!(mock::logged("too far from the oracle at 5.0% slippage"));
    assert_eq!(net_position(WHOLE_PERP), Some(0.0));
    // A book past the band even at its best price: refused with the reason.
    let (id, _, fill) = place_order(WHOLE_PERP, 3000, 0.0, false, 0.0).expect("buy");
    mock::with(|ex| ex.oracle.insert(WHOLE_PERP.into(), 0.005 * 1.2));
    let Err(refused) = close_trade(id, fill, 0.0) else { panic!("the close went through") };
    assert!(refused.contains("too far from its oracle price"), "{refused}");
    // A limit order is not repriced.
    mock::with(|ex| ex.oracle.insert(WHOLE_PERP.into(), 0.01));
    state::set_order_type(ORDER_TYPE_GTC);
    let limit = place_order(WHOLE_PERP, 3000, 0.004, false, 0.0);
    state::set_order_type(1);
    assert!(limit.is_err());
}

#[test]
fn a_take_profit_rests_on_the_winning_side() {
    let _s = mock::session();
    state::set_take_profit(Some(100.0));
    let (long, _, fill) = place_order(PERP, eth_lots(15.0), 0.0, false, 200.0).expect("long");
    let t = state::get_trade(long).unwrap();
    let (stop, tp) = (t.stop_oid.expect("a stop"), t.tp_oid.expect("a take-profit"));
    let (tp_trigger, stop_trigger) = mock::with(|ex| (ex.orders[&tp].px, ex.orders[&stop].px));
    assert!((tp_trigger - 2100.0).abs() < 1.0, "above a long: {tp_trigger}");
    assert!((stop_trigger - 1800.0).abs() < 1.0, "below a long: {stop_trigger}");
    assert!(mock::logged("take-profit for trade"));
    close_trade(long, fill, 0.0).expect("close");
    assert!(!mock::with(|ex| ex.open_orders()).contains(&tp), "the take-profit outlived its trade");

    // One entry only: the next has none.
    let (short, _, _) = place_order(PERP, -eth_lots(15.0), 0.0, false, 0.0).expect("short");
    assert!(state::get_trade(short).unwrap().tp_oid.is_none());
    state::set_take_profit(Some(100.0));
    let (short2, _, short_fill) = place_order(PERP, -eth_lots(15.0), 0.0, false, 0.0).expect("short");
    let tp2 = state::get_trade(short2).unwrap().tp_oid.unwrap();
    assert!((mock::with(|ex| ex.orders[&tp2].px) - 1900.0).abs() < 1.0, "below a short");

    let _ = short_fill;
}

#[test]
fn a_take_profit_beyond_zero_is_refused_but_the_trade_stands() {
    let _s = mock::session();
    state::set_take_profit(Some(5000.0));
    let (short, _, _) = place_order(PERP, -eth_lots(15.0), 0.0, false, 0.0).expect("short");
    assert!(state::get_trade(short).unwrap().tp_oid.is_none());
    assert!(mock::logged("NO TAKE-PROFIT"));
}

#[test]
fn a_take_profit_that_fires_while_zorro_runs_closes_the_trade_in_profit() {
    let _s = mock::session();
    state::set_take_profit(Some(100.0));
    let (id, _, _) = place_order(PERP, eth_lots(15.0), 0.0, false, 200.0).expect("long");
    let t = state::get_trade(id).unwrap();
    mock::set_mid(PERP, 2100.0);
    mock::trigger(t.tp_oid.unwrap());

    let (open, close, cost, profit, lots) = trade_status(id).unwrap();
    assert_eq!(lots, -1, "Zorro is told the trade closed");
    assert_eq!((open, close), (2000.0, 2100.0));
    assert!(profit > 0.7 && cost < 0.0, "{profit} {cost}");
    assert!(mock::logged("was closed by its take-profit"));
    assert!(!mock::with(|ex| ex.open_orders()).contains(&t.stop_oid.unwrap()), "the stop lingers");
    assert_eq!(trade_status(id).unwrap().3, profit, "the exit is reported the same every poll");
}

#[test]
fn a_stop_that_fires_while_zorro_runs_closes_the_trade_at_a_loss() {
    let _s = mock::session();
    let (id, _, _) = place_order(PERP, eth_lots(15.0), 0.0, false, 200.0).expect("long");
    assert_eq!(trade_status(id).unwrap().4, eth_lots(15.0));
    let polled = mock::with(|ex| ex.count("orderStatus"));
    trade_status(id).unwrap();
    assert_eq!(mock::with(|ex| ex.count("orderStatus")), polled + 1, "exits are not asked about every poll");

    mock::set_mid(PERP, 1800.0);
    mock::trigger(state::get_trade(id).unwrap().stop_oid.unwrap());
    forget_exit_checks();
    let (_, close, _, profit, lots) = trade_status(id).unwrap();
    assert_eq!((close, lots), (1800.0, -1));
    assert!(profit < 0.0);
}

#[test]
fn a_take_profit_that_fired_while_away_is_booked_at_its_fill() {
    let _s = mock::session();
    state::set_take_profit(Some(100.0));
    let (id, _, _) = place_order(PERP, eth_lots(15.0), 0.0, false, 0.0).expect("long");
    mock::set_mid(PERP, 2100.0);
    mock::trigger(state::get_trade(id).unwrap().tp_oid.unwrap());
    mock::restart();
    assert!(mock::logged("was closed by its take-profit while Zorro was away"));
    let (_, close, _, profit, lots) = trade_status(id).unwrap();
    assert_eq!((close, lots), (2100.0, -1));
    assert!(profit > 0.0);
}

#[test]
fn cancelling_everything_keeps_the_take_profits_of_open_trades() {
    let _s = mock::session();
    state::set_take_profit(Some(100.0));
    let (id, _, _) = place_order(PERP, eth_lots(15.0), 0.0, false, 0.0).expect("long");
    let tp = state::get_trade(id).unwrap().tp_oid.unwrap();
    assert_eq!(cancel_all(), Ok(0));
    assert_eq!(mock::with(|ex| ex.open_orders()), vec![tp]);
}

#[test]
fn a_resting_entry_gets_its_exits_once_it_fills() {
    let _s = mock::session();
    state::set_order_type(ORDER_TYPE_GTC);
    state::set_take_profit(Some(100.0));
    let (id, _, fill) = place_order(PERP, eth_lots(15.0), 1900.0, false, 200.0).expect("rest");
    state::set_order_type(1);
    assert_eq!(fill, 0);
    let t = state::get_trade(id).unwrap();
    assert!(t.stop_oid.is_none() && t.tp_oid.is_none(), "no exits before a fill");
    assert_eq!((t.deferred_stop, t.deferred_tp), (200.0, 100.0));

    // The restart carries the distances through the journal.
    mock::restart();
    let oid = state::get_trade(id).unwrap().oid;
    mock::with(|ex| {
        let o = ex.orders.get_mut(&oid).unwrap();
        o.status = "filled".into();
        o.sz = 0.0;
        ex.positions.insert(PERP.into(), (0.0075, 1900.0));
    });
    assert_eq!(trade_status(id).unwrap().4, eth_lots(15.0));
    let t = state::get_trade(id).unwrap();
    let (stop, tp) = (t.stop_oid.expect("a stop after the fill"), t.tp_oid.expect("a take-profit after the fill"));
    let (stop_px, tp_px) = mock::with(|ex| (ex.orders[&stop].px, ex.orders[&tp].px));
    assert!((stop_px - 1700.0).abs() < 1.0 && (tp_px - 2000.0).abs() < 1.0, "{stop_px} {tp_px}");
    assert!(mock::logged("now it filled"));
    trade_status(id).unwrap();
    assert_eq!(mock::with(|ex| ex.open_orders().len()), 2, "placed once, not every poll");
}

#[test]
fn a_resting_entry_cancelled_unfilled_places_no_exits() {
    let _s = mock::session();
    state::set_order_type(ORDER_TYPE_GTC);
    let (id, _, _) = place_order(PERP, eth_lots(15.0), 1900.0, false, 200.0).expect("rest");
    state::set_order_type(1);
    cancel_order(id).expect("cancel");
    trade_status(id).unwrap();
    assert!(mock::with(|ex| ex.open_orders()).is_empty());
}

#[test]
fn many_trades_cost_one_request_to_check_their_exits() {
    let _s = mock::session();
    let ids: Vec<i32> = (0..3)
        .map(|_| {
            state::set_take_profit(Some(100.0));
            place_order(PERP, eth_lots(15.0), 0.0, false, 200.0).expect("long").0
        })
        .collect();
    forget_exit_checks();
    let (open_before, status_before) = mock::with(|ex| (ex.count("openOrders"), ex.count("orderStatus")));
    for id in &ids {
        trade_status(*id).unwrap();
    }
    let (open_after, status_after) = mock::with(|ex| (ex.count("openOrders"), ex.count("orderStatus")));
    assert_eq!(open_after - open_before, 1, "one open-orders read for all three trades");
    assert_eq!(status_after - status_before, 3, "only each entry's own status, no exit lookups");

    // An exit that left the book is still found at the next check.
    mock::set_mid(PERP, 2100.0);
    mock::trigger(state::get_trade(ids[0]).unwrap().tp_oid.unwrap());
    forget_exit_checks();
    assert_eq!(trade_status(ids[0]).unwrap().4, -1);
}
