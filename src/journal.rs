//! The trade book on disk, so a restart of Zorro finds its trades again.
//!
//! Zorro keeps its open trades in its own `.trd` file and, after a restart,
//! goes on polling and closing them by the ids the plugin handed out. Those
//! ids mean nothing to a fresh plugin, so every change to the book is
//! written here, one file per account and network, and the first login of
//! a new process reads it back.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use alloy::primitives::Address;
use serde::{Deserialize, Serialize};

use crate::state::TradeInfo;

/// Overrides the folder the journal lives in. Zorro's own `Data` folder is
/// used otherwise, or the working folder when there is none.
#[cfg_attr(test, allow(dead_code))]
pub const DIR_ENV: &str = "LIQUIDZORRO_JOURNAL_DIR";

#[derive(Serialize, Deserialize)]
struct Book {
    /// The next trade id to hand out, so ids stay unique across restarts:
    /// Zorro would confuse a new trade with an old one of the same id.
    next_id: i32,
    trades: HashMap<i32, TradeInfo>,
}

/// The last text written, so an unchanged book is not written again on
/// every poll.
static LAST: Mutex<Option<(PathBuf, String)>> = Mutex::new(None);

// Tests log in and out by the dozen; they keep their books apart from the
// working folder and from each other's runs.
#[cfg(test)]
fn dir() -> PathBuf {
    std::env::temp_dir().join(format!("liquidzorro-journal-{}", std::process::id()))
}

#[cfg(not(test))]
fn dir() -> PathBuf {
    if let Some(d) = std::env::var_os(DIR_ENV).filter(|d| !d.is_empty()) {
        return PathBuf::from(d);
    }
    let data = Path::new("Data");
    if data.is_dir() {
        data.to_path_buf()
    } else {
        PathBuf::from(".")
    }
}

/// The journal of `address` on the given network.
pub fn path(address: Address, mainnet: bool) -> PathBuf {
    let net = if mainnet { "mainnet" } else { "testnet" };
    dir().join(format!("Hyperliquid_{net}_{address:x}.trades.json"))
}

/// Writes the book, unless it is unchanged since the last write. Written
/// to a side file first and then renamed over, so a crash mid-write leaves
/// the previous book rather than half a file.
pub fn save(path: &Path, next_id: i32, trades: &HashMap<i32, TradeInfo>) -> Result<(), String> {
    let text = serde_json::to_string_pretty(&Book { next_id, trades: trades.clone() })
        .map_err(|e| format!("cannot encode the trade journal: {e}"))?;
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_ref().is_some_and(|(p, t)| p == path && *t == text) {
        return Ok(());
    }
    let side = path.with_extension("json.tmp");
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(&side, &text)
        .and_then(|()| fs::rename(&side, path))
        .map_err(|e| format!("cannot write the trade journal {}: {e}", path.display()))?;
    *last = Some((path.to_path_buf(), text));
    Ok(())
}

/// The open trades a journal holds, and the next id to hand out. Trades
/// already closed are left out: Zorro has retired them. No file is an
/// empty book.
pub fn load(path: &Path) -> Result<(i32, HashMap<i32, TradeInfo>), String> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, HashMap::new())),
        Err(e) => return Err(format!("cannot read the trade journal {}: {e}", path.display())),
    };
    let book: Book = serde_json::from_str(&text)
        .map_err(|e| format!("the trade journal {} is unreadable: {e}", path.display()))?;
    let trades = book.trades.into_iter().filter(|(_, t)| !t.closed).collect();
    Ok((book.next_id, trades))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trade(closed: bool) -> TradeInfo {
        let mut t = TradeInfo::new("ETH", 7, true, 100.0, 0.5, 0.01);
        t.stop_oid = Some(8);
        t.closed = closed;
        t
    }

    #[test]
    fn a_saved_book_loads_back_without_its_closed_trades() {
        let dir = std::env::temp_dir().join(format!("lz-journal-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("book.json");
        let book = HashMap::from([(100_001, trade(false)), (100_002, trade(true))]);
        save(&p, 100_003, &book).unwrap();
        let (next, trades) = load(&p).unwrap();
        assert_eq!(next, 100_003);
        assert_eq!(trades.len(), 1);
        let t = &trades[&100_001];
        assert_eq!((t.coin.as_str(), t.oid, t.stop_oid, t.remaining_sz), ("ETH", 7, Some(8), 0.5));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_file_is_an_empty_book() {
        let (next, trades) = load(Path::new("no-such-dir/none.json")).unwrap();
        assert_eq!((next, trades.len()), (0, 0));
    }

    #[test]
    fn a_field_added_later_does_not_break_an_older_file() {
        let old = r#"{"next_id":5,"trades":{"100001":{"coin":"BTC","oid":1,"is_buy":false}}}"#;
        let book: Book = serde_json::from_str(old).unwrap();
        assert!(!book.trades[&100_001].is_buy);
        assert_eq!(book.trades[&100_001].stop_oid, None);
    }

    #[test]
    fn each_account_and_network_has_its_own_file() {
        let a = Address::repeat_byte(0x11);
        let b = Address::repeat_byte(0x22);
        assert_ne!(path(a, false), path(b, false));
        assert_ne!(path(a, false), path(a, true));
    }
}
