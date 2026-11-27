//! Live market data over Hyperliquid's WebSocket.
//!
//! Zorro polls `BrokerAsset` for every asset about once a second. Answering
//! each poll with an HTTP request spends rate limit and returns a price that
//! is already a round trip old. Instead one connection streams every mid
//! price, plus the order book of each asset Zorro has asked about, into
//! memory, and polls are answered from there.
//!
//! Books come from `l2Book`, not the lighter `bbo`: on testnet `bbo` pushes
//! nothing at all for PURR/USDC, and it only pushes on a change, so a quiet
//! market would have no book after a reconnect. `l2Book` sends a snapshot
//! on every (re)subscribe, for perps and spot alike.
//!
//! The feed is only trusted while it is visibly alive: if nothing at all
//! has arrived for `STALE_AFTER` the connection is treated as down and
//! callers fall back to HTTP. A dropped connection is never a missing
//! price, only a slower one, and one down for `RESTART_AFTER` is replaced.
//! Any push counts, not just all-mids: on testnet those come only every
//! 5-6 seconds (35 in three minutes), while a liquid book updates many
//! times a second.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use hyperliquid_rust_sdk::{BaseUrl, BookLevel, InfoClient, Message, Subscription};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

use crate::runtime;

/// How long without any push before the feed counts as down. Several
/// all-mids intervals, so a slow one is not mistaken for a dead line: a
/// 10s limit with 30s restarts restarted the feed twice in one Zorro run.
pub const STALE_AFTER: Duration = Duration::from_secs(30);

/// How long a feed may stay down before it is replaced. The SDK reconnects
/// on a clean close, but a connection reset can leave it repeating the same
/// read error forever instead.
const RESTART_AFTER: Duration = Duration::from_secs(90);

/// How long a first request for an asset waits for its book snapshot, so
/// Zorro's first poll already gets a real spread.
const FIRST_BOOK_WAIT: Duration = Duration::from_millis(800);

/// Most lines held for Zorro's log, so a feed stuck repeating an error
/// cannot grow the queue without bound.
const MAX_PENDING_LOG: usize = 20;

/// Best bid and ask of one asset.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Book {
    pub bid: f64,
    pub ask: f64,
}

#[derive(Default)]
struct Data {
    mids: HashMap<String, f64>,
    /// When the last push of any kind arrived; `None` while disconnected.
    last_push: Option<Instant>,
    /// When the connection last dropped. The SDK reconnects by itself
    /// within seconds, so a drop starts the restart clock rather than
    /// counting as already overdue.
    dropped_at: Option<Instant>,
    books: HashMap<String, Book>,
    /// Assets with a book subscription, kept across reconnects because the
    /// SDK resubscribes them itself.
    subscribed: HashSet<String>,
    /// Messages for Zorro's log. Kept here because the feed runs on a
    /// background thread and Zorro's callbacks belong to its own.
    pending_log: Vec<String>,
    /// The last line queued, so a repeated error is logged once.
    last_log: Option<String>,
}

impl Data {
    fn log(&mut self, line: String) {
        if self.last_log.as_deref() == Some(line.as_str())
            || self.pending_log.len() >= MAX_PENDING_LOG
        {
            return;
        }
        self.last_log = Some(line.clone());
        self.pending_log.push(line);
    }
}

struct Feed {
    base_url: BaseUrl,
    started_at: Instant,
    client: tokio::sync::Mutex<InfoClient>,
    sender: UnboundedSender<Message>,
    data: Mutex<Data>,
}

static FEED: Mutex<Option<Arc<Feed>>> = Mutex::new(None);

/// Opens the feed for `base_url`, replacing any earlier one. Failure only
/// means prices come over HTTP, so it is reported, not fatal.
pub fn start(base_url: BaseUrl) -> Result<(), String> {
    stop();
    let (sender, mut receiver) = unbounded_channel();
    let client = runtime::get().block_on(async {
        let mut client = InfoClient::with_reconnect(None, Some(base_url))
            .await
            .map_err(|e| format!("feed connect failed: {e}"))?;
        client
            .subscribe(Subscription::AllMids, sender.clone())
            .await
            .map_err(|e| format!("all-mids subscription failed: {e}"))?;
        Ok::<_, String>(client)
    })?;

    let feed = Arc::new(Feed {
        base_url,
        started_at: Instant::now(),
        client: tokio::sync::Mutex::new(client),
        sender,
        data: Mutex::new(Data::default()),
    });
    // The reader holds only a weak reference: once `stop` drops the feed,
    // the client and its connection go with it and the reader ends.
    let weak: Weak<Feed> = Arc::downgrade(&feed);
    runtime::get().spawn(async move {
        while let Some(message) = receiver.recv().await {
            let Some(feed) = weak.upgrade() else { break };
            let mut data = feed.data.lock().unwrap_or_else(|e| e.into_inner());
            apply(&mut data, message, Instant::now());
        }
    });
    *FEED.lock().unwrap_or_else(|e| e.into_inner()) = Some(feed);
    Ok(())
}

/// Closes the feed. Safe to call when none is open.
pub fn stop() {
    FEED.lock().unwrap_or_else(|e| e.into_inner()).take();
}

fn current() -> Option<Arc<Feed>> {
    FEED.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Replaces a feed that has been down for `RESTART_AFTER`, resubscribing
/// the books it carried. Call from Zorro's thread; cheap when all is well.
pub fn maintain() {
    let Some(feed) = current() else { return };
    let (books, earlier_log) = {
        let mut data = feed.data.lock().unwrap_or_else(|e| e.into_inner());
        if !needs_restart(&data, feed.started_at, Instant::now()) {
            return;
        }
        // Kept so the old feed's last words, such as why it dropped, still
        // reach Zorro's log.
        (data.subscribed.clone(), std::mem::take(&mut data.pending_log))
    };
    for line in &earlier_log {
        crate::state::log_message(line);
    }
    let base_url = feed.base_url;
    drop(feed);
    let line = match start(base_url) {
        Ok(()) => {
            for symbol in &books {
                book(symbol);
            }
            "Hyperliquid: live feed restarted".to_string()
        }
        // `start` stopped the old feed first, so polling takes over until
        // the next login.
        Err(e) => format!("Hyperliquid: live feed restart failed ({e}); prices will be polled"),
    };
    crate::state::log_message(&line);
}

/// Folds one pushed message into the stored data.
fn apply(data: &mut Data, message: Message, now: Instant) {
    match message {
        Message::AllMids(all) => {
            for (coin, mid) in all.data.mids {
                if let Ok(mid) = mid.parse::<f64>() {
                    data.mids.insert(coin, mid);
                }
            }
            data.last_push = Some(now);
        }
        Message::L2Book(l2) => {
            data.last_push = Some(now);
            let top = |side: usize| l2.data.levels.get(side).and_then(|lv| lv.first()).cloned();
            match book_from_levels(&[top(0), top(1)]) {
                Some(book) => {
                    data.books.insert(l2.data.coin, book);
                }
                // One side empty: no spread to report, so drop the stale one.
                None => {
                    data.books.remove(&l2.data.coin);
                }
            }
        }
        // Sent by the SDK when the connection drops. Everything held is
        // now of unknown age; the SDK reconnects and resubscribes, and the
        // next pushes refill it.
        Message::NoData => {
            data.mids.clear();
            data.books.clear();
            data.last_push = None;
            data.dropped_at = Some(now);
            data.log("Hyperliquid: live feed dropped, reconnecting".to_string());
        }
        Message::HyperliquidError(e) => {
            data.log(format!("Hyperliquid: live feed error: {e}"));
        }
        _ => {}
    }
}

/// Bid and ask from the top of a book, `[bid, ask]`. `None` unless both
/// sides are present and the book is not crossed.
fn book_from_levels(levels: &[Option<BookLevel>]) -> Option<Book> {
    let side = |i: usize| -> Option<f64> {
        levels.get(i)?.as_ref()?.px.parse::<f64>().ok().filter(|p| *p > 0.0)
    };
    let (bid, ask) = (side(0)?, side(1)?);
    (ask >= bid).then_some(Book { bid, ask })
}

/// Whether the feed has been silent for `RESTART_AFTER`, counted from its
/// last push, else its last drop, else its start.
fn needs_restart(data: &Data, started_at: Instant, now: Instant) -> bool {
    let since = data.last_push.or(data.dropped_at).unwrap_or(started_at);
    now.duration_since(since) > RESTART_AFTER
}

fn is_live(data: &Data, now: Instant) -> bool {
    matches!(data.last_push, Some(at) if now.duration_since(at) <= STALE_AFTER)
}

/// Lines the feed wants in Zorro's log. Call from Zorro's own thread.
pub fn take_log() -> Vec<String> {
    match current() {
        Some(feed) => {
            std::mem::take(&mut feed.data.lock().unwrap_or_else(|e| e.into_inner()).pending_log)
        }
        None => Vec::new(),
    }
}

/// Mid price from the feed, if it is live and has one for `symbol`.
pub fn mid(symbol: &str) -> Option<f64> {
    let feed = current()?;
    let data = feed.data.lock().unwrap_or_else(|e| e.into_inner());
    if !is_live(&data, Instant::now()) {
        return None;
    }
    data.mids.get(symbol).copied()
}

/// Best bid and ask from the feed. The first request for an asset
/// subscribes to its book and waits briefly for the snapshot; `None` means
/// the feed is down or has nothing yet, and the caller should fall back.
pub fn book(symbol: &str) -> Option<Book> {
    let feed = current()?;
    let newly = {
        let mut data = feed.data.lock().unwrap_or_else(|e| e.into_inner());
        if !is_live(&data, Instant::now()) {
            return None;
        }
        if let Some(book) = data.books.get(symbol) {
            return Some(*book);
        }
        data.subscribed.insert(symbol.to_string())
    };
    if !newly {
        return None; // subscribed already, nothing pushed yet
    }

    let subscribed = runtime::get().block_on(async {
        feed.client
            .lock()
            .await
            .subscribe(Subscription::L2Book { coin: symbol.to_string() }, feed.sender.clone())
            .await
    });
    if let Err(e) = subscribed {
        let mut data = feed.data.lock().unwrap_or_else(|e| e.into_inner());
        data.subscribed.remove(symbol); // let a later poll try again
        data.log(format!("Hyperliquid: no live quotes for {symbol}: {e}"));
        return None;
    }

    let deadline = Instant::now() + FIRST_BOOK_WAIT;
    while Instant::now() < deadline {
        if let Some(book) = feed.data.lock().unwrap_or_else(|e| e.into_inner()).books.get(symbol) {
            return Some(*book);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

#[cfg(test)]
#[path = "feed_tests.rs"]
mod tests;
