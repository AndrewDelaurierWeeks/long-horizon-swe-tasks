use super::{date, Feed, Ledger, OrderState, Position, D};
use serde::ser::{Error, SerializeMap, SerializeSeq};
use serde::{Serialize, Serializer};
use serde_json::value::to_raw_value;
use std::rc::Rc;
use std::collections::{BTreeMap, VecDeque};
use std::fmt::{Display, Formatter};
use std::io::{self, Write};

struct DecimalText<const PLACES: usize>(D);

impl<const PLACES: usize> Display for DecimalText<PLACES> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:.PLACES$}", self.0)
    }
}

impl<const PLACES: usize> Serialize for DecimalText<PLACES> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

struct Accounts<'a>(&'a Ledger);
struct Positions<'a>(&'a BTreeMap<String, Position>);
struct OpenOrders<'a>(&'a Ledger);
struct Pending<'a>(&'a BTreeMap<u64, serde_json::Value>);

#[derive(Serialize)]
struct AccountSnapshot<'a> {
    available: DecimalText<2>,
    cash: DecimalText<2>,
    fees_paid: DecimalText<2>,
    positions: Positions<'a>,
    realized_pnl: DecimalText<2>,
    reserved: DecimalText<2>,
    status: &'static str,
}

#[derive(Serialize)]
struct PositionSnapshot {
    avg_cost: DecimalText<6>,
    qty: i64,
}

#[derive(Serialize)]
struct OrderSnapshot<'a> {
    account: &'a str,
    filled: i64,
    leaves: i64,
    limit: DecimalText<4>,
    qty: i64,
    side: &'static str,
    state: OrderState,
    symbol: &'a str,
}

#[derive(Serialize)]
struct Counters {
    dup_fills: u64,
    dup_ignored: u64,
    gaps_skipped: u64,
    malformed: u64,
    rejects_dropped: u64,
    stale: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
struct OrderCounts {
    canceled: usize,
    expired: usize,
    filled: usize,
    new: usize,
    partially_filled: usize,
}

#[derive(Serialize)]
struct Snapshot<'a> {
    accounts: Accounts<'a>,
    clock: i64,
    counters: Counters,
    day: Option<String>,
    #[serde(rename = "final")]
    final_snapshot: bool,
    open_orders: OpenOrders<'a>,
    order_states: OrderCounts,
    pending: Pending<'a>,
    rejects: &'a VecDeque<(u64, &'static str)>,
    seq: Option<u64>,
}

impl Serialize for Accounts<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let ledger = self.0;
        let mut map = serializer.serialize_map(Some(ledger.accounts.len()))?;
        for (id, a) in &ledger.accounts {
            let value = if let Some(value) = a.snapshot.get() {
                value
            } else {
                let reserved = ledger.reserved(id);
                let value = to_raw_value(&AccountSnapshot {
                    available: DecimalText(a.cash - reserved),
                    cash: DecimalText(a.cash),
                    fees_paid: DecimalText(a.fees),
                    positions: Positions(&a.positions),
                    realized_pnl: DecimalText(a.pnl),
                    reserved: DecimalText(reserved),
                    status: a.status(),
                }).map_err(S::Error::custom)?;
                a.snapshot.get_or_init(|| value)
            };
            map.serialize_entry(id, value)?;
        }
        map.end()
    }
}

impl Serialize for Positions<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (symbol, position) in self.0 {
            map.serialize_entry(symbol, &PositionSnapshot {
                avg_cost: DecimalText(position.cost),
                qty: position.qty,
            })?;
        }
        map.end()
    }
}

impl Serialize for OpenOrders<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        for (id, order) in &self.0.orders {
            if order.open() {
                let value = if let Some(value) = order.snapshot.get() {
                    value
                } else {
                    let value = to_raw_value(&OrderSnapshot {
                        account: &order.account,
                        filled: order.filled,
                        leaves: order.leaves(),
                        limit: DecimalText(order.limit),
                        qty: order.qty,
                        side: if order.buy { "BUY" } else { "SELL" },
                        state: order.state,
                        symbol: &order.symbol,
                    }).map_err(S::Error::custom)?;
                    order.snapshot.get_or_init(|| Rc::from(value))
                };
                map.serialize_entry(id, value.as_ref())?;
            }
        }
        map.end()
    }
}

impl Serialize for Pending<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for number in self.0.keys() {
            seq.serialize_element(number)?;
        }
        seq.end()
    }
}

impl Feed {
    pub(super) fn snapshot(&mut self, seq: Option<u64>, out: &mut impl Write) -> io::Result<()> {
        let ledger = &self.ledger;
        let mut counts = [0; 5];
        for order in ledger.orders.values() {
            counts[order.state as usize] += 1;
        }
        let snapshot = Snapshot {
            accounts: Accounts(ledger),
            clock: ledger.clock,
            counters: Counters {
                dup_fills: ledger.dup_fills,
                dup_ignored: self.dup_ignored,
                gaps_skipped: self.gaps_skipped,
                malformed: self.malformed,
                rejects_dropped: self.rejects_dropped,
                stale: self.stale,
            },
            day: ledger.day.map(date),
            final_snapshot: seq.is_none(),
            open_orders: OpenOrders(ledger),
            order_states: OrderCounts {
                canceled: counts[OrderState::Canceled as usize],
                expired: counts[OrderState::Expired as usize],
                filled: counts[OrderState::Filled as usize],
                new: counts[OrderState::New as usize],
                partially_filled: counts[OrderState::PartiallyFilled as usize],
            },
            pending: Pending(&self.pending),
            rejects: &self.rejects,
            seq,
        };
        serde_json::to_writer(&mut *out, &snapshot)?;
        out.write_all(b"\n")?;
        self.rejects.clear();
        Ok(())
    }
}
