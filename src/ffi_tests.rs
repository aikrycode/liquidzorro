//! The exports as Zorro calls them, against the pretend exchange in
//! `bridge::mock`. Every figure is made up.

use std::ffi::CString;
use std::os::raw::c_char;
use std::ptr::null_mut;

use super::*;
use crate::bridge::mock::{self, PERP, SPOT};

fn c(s: &str) -> CString {
    CString::new(s).unwrap()
}

fn p(s: &CString) -> *mut c_char {
    s.as_ptr() as *mut c_char
}

fn command_str(command: c_int, s: &str) -> f64 {
    let s = c(s);
    unsafe { BrokerCommand(command, s.as_ptr() as isize) }
}

fn no_ticks(n: usize) -> Vec<T6> {
    (0..n).map(|_| T6 { time: 0.0, f_high: 0.0, f_low: 0.0, f_open: 0.0, f_close: 0.0, f_val: 0.0, f_vol: 0.0 }).collect()
}

/// Lots of ETH worth about $15 at the mock's price.
const ETH_LOTS: c_int = 750;

#[test]
fn opens_with_its_name_and_version() {
    let _s = mock::logged_out();
    let mut name = [0 as c_char; 32];
    let version = unsafe { BrokerOpen(name.as_mut_ptr(), mock::capture as *const c_void, std::ptr::null()) };
    assert_eq!(version, PLUGIN_VERSION);
    assert_eq!(unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) }.to_str(), Ok("Hyperliquid"));
    assert!(mock::logged("Hyperliquid plugin loaded (liquidzorro "));
}

#[test]
fn every_call_before_a_login_fails_safely() {
    let _s = mock::logged_out();
    let eth = c(PERP);
    let (mut a, mut b, mut cc, mut d) = (0.0, 0.0, 0.0, 0.0);
    let n = null_mut();
    let mut fill = 0;
    let mut ticks = no_ticks(4);
    unsafe {
        let mut t = 0.0;
        assert_eq!(BrokerTime(&mut t), 0);
        assert_eq!(BrokerAsset(p(&eth), &mut a, n, n, n, n, n, n, n, n), 0);
        assert_eq!(BrokerAsset(null_mut(), &mut a, n, n, n, n, n, n, n, n), 0);
        assert_eq!(BrokerAccount(null_mut(), &mut a, &mut b, &mut cc), 0);
        assert_eq!(BrokerBuy2(p(&eth), ETH_LOTS, 0.0, 0.0, &mut a, &mut fill), 0);
        assert_eq!(BrokerBuy2(null_mut(), ETH_LOTS, 0.0, 0.0, &mut a, &mut fill), 0);
        assert_eq!(BrokerSell2(100_000, 1, 0.0, &mut a, &mut b, &mut cc, &mut fill), 0);
        assert_eq!(BrokerTrade(100_000, &mut a, &mut b, &mut cc, &mut d), NAY);
        assert_eq!(BrokerHistory2(p(&eth), 1.0, 2.0, 1, 4, ticks.as_mut_ptr()), 0);
        assert_eq!(BrokerHistory2(null_mut(), 1.0, 2.0, 1, 4, ticks.as_mut_ptr()), 0);
        assert_eq!(BrokerHistory2(p(&eth), 1.0, 2.0, 1, 0, ticks.as_mut_ptr()), 0);
    }
    assert_eq!(command_str(GET_POSITION, PERP), 0.0);
    assert_eq!(unsafe { BrokerCommand(GET_POSITION, 0) }, 0.0);
    assert_eq!(command_str(EXPORT_ASSETS, "x.csv"), 0.0);
    assert_eq!(command_str(EXPORT_ASSETS, ""), 0.0);
    assert_eq!(unsafe { BrokerCommand(DO_CANCEL, 0) }, 0.0);
}

#[test]
fn a_login_with_no_key_fails_before_the_network() {
    let _s = mock::logged_out();
    let saved = std::env::var("HL_TESTNET_PRIVKEY").ok();
    std::env::remove_var("HL_TESTNET_PRIVKEY");
    let (user, demo, real) = (c(""), c("Demo"), c("Real"));
    assert_eq!(unsafe { BrokerLogin(p(&user), null_mut(), p(&demo), null_mut()) }, 0);
    assert_eq!(unsafe { BrokerLogin(p(&user), null_mut(), p(&real), null_mut()) }, 0);
    let bad = c("not a key");
    assert_eq!(unsafe { BrokerLogin(p(&user), p(&bad), p(&demo), null_mut()) }, 0);
    let (key, not_an_address) = (c(&mock::key()), c("my account"));
    assert_eq!(unsafe { BrokerLogin(p(&not_an_address), p(&key), p(&demo), null_mut()) }, 0);
    assert!(mock::logged("User must be the account's address"));
    if let Some(k) = saved {
        std::env::set_var("HL_TESTNET_PRIVKEY", k);
    }
    assert!(mock::logged("login FAILED"));
    assert!(mock::logged("logging in (mainnet)"));
}

#[test]
fn reports_an_asset_the_way_zorro_reads_it() {
    let _s = mock::session();
    let eth = c(PERP);
    let (mut price, mut spread, mut vol, mut pip, mut pip_cost, mut lot, mut margin, mut rl, mut rs) =
        (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
    let ok = unsafe {
        BrokerAsset(p(&eth), &mut price, &mut spread, &mut vol, &mut pip, &mut pip_cost, &mut lot, &mut margin, &mut rl, &mut rs)
    };
    assert_eq!(ok, 1);
    assert_eq!(price, 2000.0);
    assert_eq!(lot, 0.00001);
    assert!((pip_cost / pip - lot).abs() < 1e-12, "PipCost / PIP is the lot");
    assert!(margin > 0.0 && rl < 0.0 && rs > 0.0, "{margin} {rl} {rs}");
    let n = null_mut();
    assert_eq!(unsafe { BrokerAsset(p(&eth), n, n, n, n, n, n, n, n, n) }, 1);
    let nope = c("NOPE");
    assert_eq!(unsafe { BrokerAsset(p(&nope), &mut price, n, n, n, n, n, n, n, n) }, 0);
}

#[test]
fn time_account_and_history() {
    let _s = mock::session();
    let mut t = 0.0;
    assert_eq!(unsafe { BrokerTime(&mut t) }, 2);
    assert!(t > 45_000.0, "an OLE date: {t}");
    assert_eq!(unsafe { BrokerTime(null_mut()) }, 2);

    let (mut bal, mut tv, mut mv) = (0.0, 0.0, 0.0);
    assert_eq!(unsafe { BrokerAccount(null_mut(), &mut bal, &mut tv, &mut mv) }, 1);
    assert!(bal > 0.0);
    assert_eq!(unsafe { BrokerAccount(null_mut(), null_mut(), null_mut(), null_mut()) }, 1);

    let eth = c(PERP);
    let mut ticks = no_ticks(10);
    let n = unsafe { BrokerHistory2(p(&eth), t - 0.05, t - 0.001, 1, 10, ticks.as_mut_ptr()) };
    assert_eq!(n, 10);
    assert!(ticks.iter().all(|b| b.f_close == 2000.0 && b.time > 0.0));
}

#[test]
fn a_trade_through_the_exports() {
    let _s = mock::session();
    let eth = c(PERP);
    let (mut price, mut fill) = (0.0, 0);
    let id = unsafe { BrokerBuy2(p(&eth), ETH_LOTS, 0.0, 0.0, &mut price, &mut fill) };
    assert!(id >= 100_000, "{id}");
    assert_eq!((price, fill), (2000.0, ETH_LOTS));
    assert_eq!(command_str(GET_POSITION, PERP), ETH_LOTS as f64);
    assert_eq!(command_str(GET_POSITION, "NOPE"), 0.0);

    let (mut open, mut close, mut cost, mut profit) = (0.0, 0.0, 0.0, 0.0);
    assert_eq!(unsafe { BrokerTrade(id, &mut open, &mut close, &mut cost, &mut profit) }, ETH_LOTS);
    assert_eq!(unsafe { BrokerTrade(id, null_mut(), null_mut(), null_mut(), null_mut()) }, ETH_LOTS);
    assert!(cost < 0.0);
    assert_eq!(unsafe { BrokerTrade(4_242_424, &mut open, &mut close, &mut cost, &mut profit) }, NAY);

    let (mut c_px, mut c_cost, mut c_profit, mut c_fill) = (0.0, 0.0, 0.0, 0);
    let closed = unsafe { BrokerSell2(id, ETH_LOTS, 0.0, &mut c_px, &mut c_cost, &mut c_profit, &mut c_fill) };
    assert_eq!((closed, c_fill), (id, ETH_LOTS));
    assert_eq!(unsafe { BrokerTrade(id, &mut open, &mut close, &mut cost, &mut profit) }, -1);
    assert_eq!(unsafe { BrokerSell2(4_242_424, 1, 0.0, &mut c_px, &mut c_cost, &mut c_profit, &mut c_fill) }, 0);
    assert_eq!(unsafe { BrokerBuy2(p(&eth), 0, 0.0, 0.0, &mut price, &mut fill) }, 0, "nothing to buy");
}

#[test]
fn the_commands() {
    let _s = mock::session();
    unsafe {
        assert_eq!(BrokerCommand(GET_COMPLIANCE, 0), 0.0);
        assert_eq!(BrokerCommand(GET_BROKERZONE, 0), 0.0);
        assert_eq!(BrokerCommand(GET_MAXTICKS, 0), 5000.0);
        assert_eq!(BrokerCommand(9999, 0), 0.0, "unknown commands answer 0");
        assert_eq!(BrokerCommand(SET_ORDERTYPE, 2), 2.0);
        assert_eq!(BrokerCommand(SET_ORDERTYPE, 1), 1.0);
        assert_eq!(BrokerCommand(SET_TWAP, 3), -1.0);
        assert_eq!(BrokerCommand(SET_TWAP, 0), 0.0);
        assert_eq!(BrokerCommand(SET_DEADMAN, 60), -1.0, "the mock account trades too little");

        let lot = 0.00001f64;
        assert_eq!(BrokerCommand(SET_AMOUNT, &lot as *const f64 as isize), 1.0);
        let bad = -1.0f64;
        assert_eq!(BrokerCommand(SET_AMOUNT, &bad as *const f64 as isize), 0.0);
        assert_eq!(BrokerCommand(SET_AMOUNT, 0), 0.0);
    }
    // A leverage with no symbol before it waits for the next order.
    assert_eq!(unsafe { BrokerCommand(SET_LEVERAGE, 3) }, 3.0);
    assert_eq!(unsafe { BrokerCommand(SET_LEVERAGE, 0) }, 0.0);
    let _ = state::take_leverage_request();
    assert_eq!(unsafe { BrokerCommand(SET_SYMBOL, 0) }, 0.0);
    assert_eq!(command_str(SET_SYMBOL, PERP), 1.0);
    assert_eq!(unsafe { BrokerCommand(SET_LEVERAGE, 2) }, 2.0);
    assert_eq!(mock::with(|ex| ex.leverage[PERP]), 2);
    assert_eq!(command_str(SET_SYMBOL, SPOT), 1.0);
    assert_eq!(unsafe { BrokerCommand(SET_LEVERAGE, 4) }, 0.0, "spot has no leverage");

    let path = std::env::temp_dir().join(format!("lz-ffi-export-{}.csv", std::process::id()));
    assert_eq!(command_str(EXPORT_ASSETS, path.to_str().unwrap()), 3.0);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn resting_orders_through_the_commands() {
    let _s = mock::session();
    let eth = c(PERP);
    let (mut price, mut fill) = (0.0, 0);
    unsafe { BrokerCommand(SET_ORDERTYPE, 2) };
    let id = unsafe { BrokerBuy2(p(&eth), ETH_LOTS, 0.0, 1900.0, &mut price, &mut fill) };
    let other = unsafe { BrokerBuy2(p(&eth), ETH_LOTS, 0.0, 1850.0, &mut price, &mut fill) };
    unsafe { BrokerCommand(SET_ORDERTYPE, 1) };
    assert!(id > 0 && other > 0 && fill == 0);

    let args = [id as f64, 1950.0, 0.0];
    assert_eq!(unsafe { BrokerCommand(DO_MODIFY, args.as_ptr() as isize) }, 1.0);
    let through = [id as f64, 2100.0, 0.0];
    assert_eq!(unsafe { BrokerCommand(DO_MODIFY, through.as_ptr() as isize) }, 0.0);
    assert_eq!(unsafe { BrokerCommand(DO_MODIFY, 0) }, 0.0);
    assert_eq!(unsafe { BrokerCommand(DO_CANCEL, id as isize) }, 1.0);
    assert_eq!(unsafe { BrokerCommand(DO_CANCEL, 4_242_424) }, 0.0);
    assert_eq!(unsafe { BrokerCommand(DO_CANCEL, 0) }, 1.0, "the other one");
    assert!(mock::with(|ex| ex.open_orders()).is_empty());
}

#[test]
fn logout_drops_the_session_and_keeps_the_trades() {
    let _s = mock::session();
    let eth = c(PERP);
    let (mut price, mut fill) = (0.0, 0);
    let id = unsafe { BrokerBuy2(p(&eth), ETH_LOTS, 0.0, 0.0, &mut price, &mut fill) };
    assert_eq!(unsafe { BrokerLogin(null_mut(), null_mut(), null_mut(), null_mut()) }, 1);
    assert!(state::get().is_none());
    crate::bridge::login(Some(&mock::key()), hyperliquid_rust_sdk::BaseUrl::Localhost).unwrap();
    assert!(mock::logged("carried over"));
    assert!(state::get_trade(id).is_some());
}

#[test]
fn take_profit_and_the_last_error_through_the_commands() {
    let _s = mock::session();
    let distance = [100.0f64];
    assert_eq!(unsafe { BrokerCommand(SET_TAKEPROFIT, distance.as_ptr() as isize) }, 100.0);
    let bad = [-1.0f64];
    assert_eq!(unsafe { BrokerCommand(SET_TAKEPROFIT, bad.as_ptr() as isize) }, -1.0);
    assert_eq!(unsafe { BrokerCommand(SET_TAKEPROFIT, 0) }, -1.0);
    let eth = c(PERP);
    let (mut price, mut fill) = (0.0, 0);
    let id = unsafe { BrokerBuy2(p(&eth), ETH_LOTS, 0.0, 0.0, &mut price, &mut fill) };
    assert!(state::get_trade(id).unwrap().tp_oid.is_some());
    let off = [0.0f64];
    assert_eq!(unsafe { BrokerCommand(SET_TAKEPROFIT, off.as_ptr() as isize) }, 0.0);

    let mut buffer = [0u8; 256];
    assert_eq!(unsafe { BrokerCommand(GET_LAST_ERROR, buffer.as_mut_ptr() as isize) }, 0.0, "nothing failed yet");
    assert_eq!(unsafe { BrokerBuy2(p(&eth), 10, 0.0, 0.0, &mut price, &mut fill) }, 0, "under the minimum");
    let n = unsafe { BrokerCommand(GET_LAST_ERROR, buffer.as_mut_ptr() as isize) } as usize;
    let reason = std::str::from_utf8(&buffer[..n]).unwrap();
    assert!(reason.contains("minimum value"), "{reason}");
    assert_eq!(buffer[n], 0, "terminated for Lite-C");
    assert_eq!(unsafe { BrokerCommand(GET_LAST_ERROR, 0) }, 0.0);
    state::set_last_error(&"x".repeat(400));
    assert_eq!(unsafe { BrokerCommand(GET_LAST_ERROR, buffer.as_mut_ptr() as isize) }, 255.0, "cut to the buffer");
}
