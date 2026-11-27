//! Tests of the live feed: its rules offline, the feed itself against the
//! mock exchange's WebSocket, and a few live ones against testnet.

mod rules {
    use super::super::*;

    fn level(px: &str) -> Option<BookLevel> {
        Some(BookLevel { px: px.to_string(), sz: "1".to_string(), n: 1 })
    }

    #[test]
    fn a_two_sided_book_gives_bid_and_ask() {
        let book = book_from_levels(&[level("2250.1"), level("2250.4")]).unwrap();
        assert_eq!(book, Book { bid: 2250.1, ask: 2250.4 });
    }

    /// An empty side has no spread to report; zero would read as free.
    #[test]
    fn a_one_sided_book_gives_nothing() {
        assert_eq!(book_from_levels(&[level("2250.1"), None]), None);
        assert_eq!(book_from_levels(&[None, level("2250.4")]), None);
        assert_eq!(book_from_levels(&[]), None);
    }

    #[test]
    fn a_crossed_book_is_not_trusted() {
        assert_eq!(book_from_levels(&[level("2251"), level("2250")]), None);
    }

    #[test]
    fn the_feed_goes_stale_without_mids() {
        let now = Instant::now();
        let mut data = Data::default();
        assert!(!is_live(&data, now), "nothing received yet");
        data.last_push = Some(now);
        assert!(is_live(&data, now + STALE_AFTER));
        assert!(!is_live(&data, now + STALE_AFTER + Duration::from_millis(1)));
    }

    /// A dropped connection must not leave old prices looking current.
    #[test]
    fn a_disconnect_forgets_every_price() {
        let now = Instant::now();
        let mut data = Data::default();
        data.mids.insert("ETH".into(), 2250.0);
        data.books.insert("ETH".into(), Book { bid: 2250.0, ask: 2250.5 });
        data.subscribed.insert("ETH".into());
        data.last_push = Some(now);
        apply(&mut data, Message::NoData, now);
        assert!(data.mids.is_empty() && data.books.is_empty());
        assert!(!is_live(&data, now));
        assert!(data.subscribed.contains("ETH"), "the SDK resubscribes, so keep the record");
        assert_eq!(data.pending_log.len(), 1);
    }

    /// A drop gives the SDK's own reconnect time to work. Clearing the last
    /// push used to make a feed opened long ago look silent since its start,
    /// so every brief drop forced a restart at the next poll.
    #[test]
    fn a_drop_starts_the_restart_clock() {
        let opened = Instant::now();
        let dropped = opened + Duration::from_secs(600);
        let mut data = Data::default();
        data.last_push = Some(dropped - Duration::from_secs(1));
        apply(&mut data, Message::NoData, dropped);
        assert!(!needs_restart(&data, opened, dropped + Duration::from_secs(5)));
        assert!(!needs_restart(&data, opened, dropped + RESTART_AFTER));
        assert!(needs_restart(&data, opened, dropped + RESTART_AFTER + Duration::from_millis(1)));
    }

    #[test]
    fn a_silent_feed_is_restarted_from_its_last_push() {
        let opened = Instant::now();
        let mut data = Data::default();
        assert!(!needs_restart(&data, opened, opened + RESTART_AFTER));
        assert!(needs_restart(&data, opened, opened + RESTART_AFTER + Duration::from_millis(1)));
        data.last_push = Some(opened + Duration::from_secs(300));
        assert!(!needs_restart(&data, opened, opened + Duration::from_secs(300) + RESTART_AFTER));
    }

    /// A book push alone keeps the feed alive: testnet all-mids pushes can
    /// be 6 seconds apart while a liquid book updates continuously.
    #[test]
    fn a_book_push_counts_as_a_sign_of_life() {
        let now = Instant::now();
        let mut data = Data::default();
        let level = |px: &str| BookLevel { px: px.to_string(), sz: "1".to_string(), n: 1 };
        let l2 = hyperliquid_rust_sdk::L2Book {
            data: hyperliquid_rust_sdk::L2BookData {
                coin: "ETH".to_string(),
                time: 0,
                levels: vec![vec![level("2245.2")], vec![level("2245.5")]],
            },
        };
        apply(&mut data, Message::L2Book(l2), now);
        assert!(is_live(&data, now));
        assert_eq!(data.books["ETH"], Book { bid: 2245.2, ask: 2245.5 });
    }

    /// A reset connection repeats its read error many times a second.
    #[test]
    fn a_repeated_error_is_logged_once() {
        let mut data = Data::default();
        for _ in 0..50 {
            apply(&mut data, Message::HyperliquidError("reset".into()), Instant::now());
        }
        assert_eq!(data.pending_log.len(), 1);
    }

    #[test]
    fn the_log_queue_is_capped() {
        let mut data = Data::default();
        for i in 0..100 {
            data.log(format!("line {i}"));
        }
        assert_eq!(data.pending_log.len(), MAX_PENDING_LOG);
    }
}

mod live {
    /// Diagnostic: how often all-mids pushes arrive over three minutes.
    #[test]
    #[ignore]
    fn times_the_mids_pushes() {
        super::super::start(hyperliquid_rust_sdk::BaseUrl::Testnet).expect("feed");
        let feed = super::super::current().unwrap();
        let mut last = None;
        let mut max_gap = std::time::Duration::ZERO;
        let mut pushes = 0;
        let end = std::time::Instant::now() + std::time::Duration::from_secs(180);
        while std::time::Instant::now() < end {
            let at = feed.data.lock().unwrap().last_push;
            if at != last {
                if let (Some(a), Some(b)) = (last, at) {
                    let gap = b.duration_since(a);
                    if gap > max_gap {
                        max_gap = gap;
                        println!("new max gap {gap:?} after {pushes} pushes");
                    }
                }
                pushes += 1;
                last = at;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        println!("{pushes} pushes, max gap {max_gap:?}, log {:?}", feed.data.lock().unwrap().pending_log);
    }

    /// Diagnostic: watches the feed, with ETH's book subscribed as Zorro
    /// would, for `HL_WATCH_MINUTES` (default 20) and prints every silence
    /// longer than ten seconds, to see how often testnet goes quiet.
    #[test]
    #[ignore]
    fn watches_for_silent_gaps() {
        let minutes: u64 = std::env::var("HL_WATCH_MINUTES").ok().and_then(|m| m.parse().ok()).unwrap_or(20);
        super::super::start(hyperliquid_rust_sdk::BaseUrl::Testnet).expect("feed");
        super::super::book("ETH");
        let feed = super::super::current().unwrap();
        let begun = std::time::Instant::now();
        let mut last = None;
        let mut pushes = 0u64;
        let mut gaps = 0;
        while begun.elapsed() < std::time::Duration::from_secs(minutes * 60) {
            let at = feed.data.lock().unwrap().last_push;
            if at != last {
                if let (Some(a), Some(b)) = (last, at) {
                    let gap = b.duration_since(a);
                    if gap > std::time::Duration::from_secs(10) {
                        gaps += 1;
                        println!("at {:?}: silent for {gap:?}", a.duration_since(begun));
                    }
                }
                pushes += 1;
                last = at;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        println!("{pushes} pushes in {minutes} min, {gaps} silences over 10s, last push {:?} ago, log {:?}",
            last.map(|a: std::time::Instant| a.elapsed()), feed.data.lock().unwrap().pending_log);
    }
}

/// The feed against the mock exchange's WebSocket.
mod mocked {
    use std::time::{Duration, Instant};

    use super::super::*;
    use crate::bridge::mock::{self, PERP, SPOT};

    /// Waits up to a second for `ready`.
    fn soon(ready: impl Fn() -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(1);
        while Instant::now() < end {
            if ready() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        ready()
    }

    /// A mock session with the WebSocket up and the feed started on it.
    fn live() -> std::sync::MutexGuard<'static, ()> {
        let guard = mock::session();
        mock::with(|ex| ex.ws = true);
        start(BaseUrl::Localhost).expect("feed");
        assert!(soon(|| mid(PERP).is_some()), "no mids pushed");
        guard
    }

    fn age(by: Duration) {
        let feed = current().unwrap();
        let mut data = feed.data.lock().unwrap();
        data.last_push = data.last_push.map(|t| t - by);
    }

    #[test]
    fn prices_come_from_the_pushes() {
        let _s = live();
        assert_eq!(mid(PERP), Some(2000.0));
        assert_eq!(mid("NOPE"), None);
        mock::with(|ex| ex.mids.insert(PERP.into(), 2010.0));
        mock::push_mids();
        assert!(soon(|| mid(PERP) == Some(2010.0)));
        let before = mock::with(|ex| ex.count("allMids"));
        assert_eq!(crate::bridge::asset_price(PERP), Some(2010.0));
        assert_eq!(mock::with(|ex| ex.count("allMids")), before, "no HTTP while the feed is live");
    }

    #[test]
    fn the_first_book_is_waited_for_then_kept() {
        let _s = live();
        let b = book(PERP).expect("book");
        assert!(b.bid < 2000.0 && b.ask > 2000.0, "{b:?}");
        assert_eq!(book(PERP), Some(b), "the second read comes from memory");
        let (price, spread) = crate::bridge::quote(PERP).unwrap();
        assert_eq!(price, b.ask);
        assert!((spread - (b.ask - b.bid)).abs() < 1e-9);
        assert!(book(SPOT).is_some());
    }

    #[test]
    fn a_one_sided_book_is_dropped() {
        let _s = live();
        book(PERP).expect("book");
        mock::push_book(PERP, false);
        assert!(soon(|| current().unwrap().data.lock().unwrap().books.get(PERP).is_none()));
        assert_eq!(book(PERP), None, "subscribed already, nothing usable yet");
        mock::push_book(PERP, true);
        assert!(soon(|| book(PERP).is_some()));
    }

    #[test]
    fn a_stale_feed_gives_no_prices() {
        let _s = live();
        book(PERP).expect("book");
        age(STALE_AFTER + Duration::from_secs(1));
        assert_eq!(mid(PERP), None);
        assert_eq!(book(PERP), None);
        assert_eq!(crate::bridge::asset_price(PERP), Some(2000.0), "HTTP takes over");
    }

    #[test]
    fn a_dropped_connection_is_reported_and_reconnects() {
        let _s = live();
        book(PERP).expect("book");
        mock::drop_sockets();
        assert!(soon(|| mid(PERP).is_none()), "the drop did not clear the prices");
        assert!(take_log().iter().any(|l| l.contains("live feed dropped")));
        // The SDK waits a second, then reconnects and resubscribes.
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end && mid(PERP).is_none() {
            mock::push_mids();
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(mid(PERP), Some(2000.0), "no prices after the reconnect");
    }

    #[test]
    fn a_silent_feed_is_restarted_with_its_books() {
        let _s = live();
        book(PERP).expect("book");
        maintain();
        assert!(!mock::logged("live feed restarted"), "a live feed is left alone");
        age(RESTART_AFTER + Duration::from_secs(1));
        current().unwrap().data.lock().unwrap().pending_log.push("Hyperliquid: last words".into());
        maintain();
        assert!(mock::logged("last words"), "the old feed's log is passed on");
        assert!(mock::logged("live feed restarted"));
        assert!(soon(|| book(PERP).is_some()), "the book was not resubscribed");
    }

    #[test]
    fn a_restart_that_fails_falls_back_to_polling() {
        let _s = live();
        mock::with(|ex| ex.ws = false);
        mock::drop_sockets();
        assert!(soon(|| mid(PERP).is_none()));
        age(RESTART_AFTER + Duration::from_secs(1));
        {
            let feed = current().unwrap();
            let mut data = feed.data.lock().unwrap();
            data.dropped_at = Some(Instant::now() - RESTART_AFTER - Duration::from_secs(1));
        }
        maintain();
        assert!(mock::logged("live feed restart failed"));
        assert!(current().is_none());
        assert_eq!(take_log(), Vec::<String>::new());
        assert_eq!(crate::bridge::asset_price(PERP), Some(2000.0));
    }

    #[test]
    fn no_websocket_is_no_feed() {
        let _s = mock::session();
        assert!(start(BaseUrl::Localhost).is_err());
        assert_eq!(mid(PERP), None);
        assert_eq!(book(PERP), None);
        maintain();
    }

    #[test]
    fn a_price_that_is_not_a_number_is_skipped() {
        let _s = live();
        mock::push(r#"{"channel":"allMids","data":{"mids":{"ETH":"n/a","kPEPE":"0.006"}}}"#.to_string());
        assert!(soon(|| mid("kPEPE") == Some(0.006)));
        assert_eq!(mid(PERP), Some(2000.0), "the bad one leaves the last good price");
    }

    #[test]
    fn a_book_that_never_comes_gives_no_spread() {
        let _s = live();
        mock::with(|ex| ex.books = false);
        let t = Instant::now();
        assert_eq!(book(PERP), None);
        assert!(t.elapsed() >= FIRST_BOOK_WAIT, "it did not wait for the first book");
    }

    #[test]
    fn a_book_asked_of_a_dead_connection_is_tried_again_later() {
        let _s = live();
        mock::with(|ex| ex.ws = false);
        mock::drop_sockets();
        assert!(soon(|| mid(PERP).is_none()));
        // Still counted live a moment longer, as before the drop is seen.
        current().unwrap().data.lock().unwrap().last_push = Some(Instant::now());
        assert_eq!(book(PERP), None);
        let logged = take_log().iter().any(|l| l.contains("no live quotes"));
        let resubscribable = !current().unwrap().data.lock().unwrap().subscribed.contains(PERP);
        assert!(logged == resubscribable, "a failed subscription is logged and forgotten");
    }
}
