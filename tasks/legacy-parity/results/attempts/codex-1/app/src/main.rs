use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, BufRead, BufWriter, Write};

type Result<T> = std::result::Result<T, &'static str>;
type Amount = i128;
const BAD: &str = "BAD_EVENT";
const PRICE_UNIT: Amount = 10_000;
const MONEY_UNIT: Amount = 100;
const POSITION_LIMIT: Amount = 1_000_000;
const MAX_QTY: i64 = i32::MAX as i64;
const WITHDRAWAL_LIMIT: Amount = 50_000 * MONEY_UNIT;
const MAX_ORDER_NOTIONAL: Amount = 1_000_000_000_000_000 * PRICE_UNIT;
const DAY_SECONDS: i64 = 86_400;
const CUTOFF_OFFSET: i64 = 3 * 3600;
const FEED_BUFFER: usize = 500;
const REJECT_LIMIT: usize = 100;

fn id<'a>(v: &'a Value, key: &str, max: usize) -> Result<&'a str> {
    let s = v[key].as_str().ok_or(BAD)?;
    if s.is_empty() || s.len() > max
        || !s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    {
        return Err(BAD);
    }
    Ok(s)
}

fn integer(v: &Value, key: &str) -> Result<i64> {
    v[key].as_i64().ok_or(BAD)
}

fn quantity(v: &Value) -> Result<i64> {
    if let Some(s) = v["qty"].as_str() {
        if s.len() > 18 || !s.bytes().all(|c| c.is_ascii_digit()) {
            return Err(BAD);
        }
        return s.parse::<i64>().map_err(|_| BAD);
    }
    integer(v, "qty")
}

#[derive(Clone, Copy)]
struct Decimal {
    coefficient: Amount,
    places: u32,
}

impl Decimal {
    fn scaled(self, scale: u32) -> Amount {
        if self.places >= scale {
            self.coefficient / 10_i128.pow(self.places - scale)
        } else {
            self.coefficient * 10_i128.pow(scale - self.places)
        }
    }
}

impl PartialEq for Decimal {
    fn eq(&self, other: &Self) -> bool {
        let scale = self.places.max(other.places);
        self.scaled(scale) == other.scaled(scale)
    }
}

impl Eq for Decimal {}

fn decimal(v: &Value, key: &str) -> Result<Decimal> {
    let s = v[key].as_str().ok_or(BAD)?;
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    if whole.len() > 20 || fraction.len() > 12 || (whole.is_empty() && fraction.is_empty())
        || !whole.bytes().chain(fraction.bytes()).all(|c| c.is_ascii_digit())
    {
        return Err(BAD);
    }
    let coefficient = whole.bytes().chain(fraction.bytes())
        .fold(0, |value, digit| value * 10 + Amount::from(digit - b'0'));
    if coefficient > (1_i128 << 96) - 1 {
        return Err(BAD);
    }
    let coefficient = if s.starts_with('-') { -coefficient } else { coefficient };
    Ok(Decimal { coefficient, places: fraction.len() as u32 })
}

fn amount(d: Decimal) -> Result<Amount> {
    let cents = d.scaled(2);
    if cents <= 0 || cents > 10_000_000_000_000 * MONEY_UNIT {
        return Err("BAD_AMOUNT");
    }
    Ok(cents)
}

fn price(d: Decimal, tick: Amount) -> Result<Amount> {
    let p = d.scaled(4);
    if d.places > 4 || p <= 0 || p >= 1_000_000 * PRICE_UNIT || p % tick != 0 {
        return Err("BAD_PRICE");
    }
    Ok(p)
}

fn half_even(n: Amount, d: Amount) -> Amount {
    let q = n / d;
    let twice = 2 * (n % d).abs();
    if twice > d || (twice == d && q % 2 != 0) {
        q + n.signum()
    } else {
        q
    }
}

fn fixed(n: Amount, precision: u32) -> String {
    let scale = 10_i128.pow(precision);
    let sign = if n < 0 { "-" } else { "" };
    let abs = n.unsigned_abs();
    format!("{sign}{}.{:0width$}", abs / scale as u128, abs % scale as u128, width = precision as usize)
}

fn civil_date(days: i64) -> (i64, i64, i64) {
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = year + i64::from(month <= 2);
    (year, month, day)
}

fn date(days: i64) -> String {
    let (year, month, day) = civil_date(days);
    format!("{year:04}-{month:02}-{day:02}")
}

#[derive(Clone, Copy)]
struct Instrument {
    tick: Amount,
    multiplier: Amount,
}

#[derive(Clone, Copy, Default)]
struct Position {
    qty: Amount,
    avg: Amount,
}

#[derive(Default)]
struct Account {
    cash: Amount,
    reserved: Amount,
    held: Amount,
    withdrawn: Amount,
    fees: Amount,
    pnl: Amount,
    volume: Amount,
    fee_remainder: Amount,
    strikes: u8,
    last_active: i64,
    dormant: bool,
    orders: usize,
    positions: BTreeMap<String, Position>,
}

impl Account {
    fn available(&self) -> Amount {
        self.cash - self.reserved
    }

    fn status(&self) -> &'static str {
        if self.strikes >= 3 {
            "LOCKED"
        } else if self.dormant {
            "DORMANT"
        } else {
            "ACTIVE"
        }
    }

    fn touch(&mut self, day: i64) {
        self.last_active = day;
        self.dormant = false;
    }

    fn check_status(&mut self, day: i64) -> Result<()> {
        if self.strikes >= 3 {
            return Err("ACCOUNT_LOCKED");
        }
        if self.dormant {
            self.touch(day);
            return Err("ACCOUNT_DORMANT");
        }
        Ok(())
    }

    fn position(&self, symbol: &str) -> Amount {
        self.positions.get(symbol).map_or(0, |p| p.qty)
    }

    fn snapshot(&self) -> Value {
        let positions: BTreeMap<_, _> = self.positions.iter().map(|(name, p)| {
            (name, json!({"qty": p.qty, "avg_cost": fixed(p.avg * 100, 6)}))
        }).collect();
        json!({
            "cash": fixed(self.cash, 2), "reserved": fixed(self.reserved, 2),
            "available": fixed(self.available(), 2), "fees_paid": fixed(self.fees, 2),
            "realized_pnl": fixed(self.pnl, 2), "status": self.status(), "positions": positions,
        })
    }
}

#[derive(Clone, Copy, Default)]
struct Rates {
    maker: Amount,
    taker: Amount,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Buy,
    Sell,
}

impl Side {
    fn parse(v: &Value) -> Result<Self> {
        match v["side"].as_str() {
            Some("BUY") => Ok(Self::Buy),
            Some("SELL") => Ok(Self::Sell),
            _ => Err(BAD),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Buy => "BUY",
            Self::Sell => "SELL",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    New,
    Partial,
    Filled,
    Canceled,
    Expired,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            Self::New => "NEW",
            Self::Partial => "PARTIALLY_FILLED",
            Self::Filled => "FILLED",
            Self::Canceled => "CANCELED",
            Self::Expired => "EXPIRED",
        }
    }

    fn open(self) -> bool {
        matches!(self, Self::New | Self::Partial)
    }
}

#[derive(Clone)]
struct Order {
    account: String,
    symbol: String,
    side: Side,
    limit: Amount,
    qty: i64,
    filled: i64,
    state: State,
    rates: Rates,
    positive_fees: Amount,
}

impl Order {
    fn leaves(&self) -> i64 {
        self.qty - self.filled
    }

    fn reserve(&self, multiplier: Amount) -> Amount {
        if self.side == Side::Sell || !self.state.open() {
            return 0;
        }
        let notional = self.leaves() as Amount * self.limit * multiplier;
        // The reservation adds 25 basis points before rounding the total upward.
        (notional * 401 + 39_999) / 40_000
    }

    fn snapshot(&self) -> Value {
        json!({
            "account": self.account, "symbol": self.symbol, "side": self.side.name(),
            "limit": fixed(self.limit, 4), "qty": self.qty, "filled": self.filled,
            "leaves": self.leaves(), "state": self.state.name(),
        })
    }
}

#[derive(PartialEq, Eq)]
struct FillIdentity {
    order: String,
    qty: i64,
    price: Decimal,
    maker: bool,
}

#[derive(Default)]
struct Counters {
    malformed: u64,
    dup_ignored: u64,
    dup_fills: u64,
    gaps_skipped: u64,
    stale: u64,
    rejects_dropped: u64,
}

#[derive(Default)]
struct Ledger {
    clock: i64,
    day: Option<i64>,
    month: Option<(i64, i64)>,
    accounts: BTreeMap<String, Account>,
    instruments: HashMap<String, Instrument>,
    orders: HashMap<String, Order>,
    live: BTreeMap<String, ()>,
    fills: HashMap<String, FillIdentity>,
    rates: Rates,
    counters: Counters,
    rejects: VecDeque<(u64, &'static str)>,
}

impl Ledger {
    fn reject(&mut self, seq: u64, code: &'static str) {
        if self.rejects.len() == REJECT_LIMIT {
            self.rejects.pop_front();
            self.counters.rejects_dropped += 1;
        }
        self.rejects.push_back((seq, code));
    }

    fn advance(&mut self, ts: i64) {
        self.clock = self.clock.max(ts);
        let day = (self.clock + CUTOFF_OFFSET) / DAY_SECONDS;
        if self.day == Some(day) {
            return;
        }
        self.day = Some(day);
        let (year, month, _) = civil_date(day);
        let next_month = Some((year, month));
        let monthly_maintenance = self.month != next_month;
        self.month = next_month;
        for (id, ()) in std::mem::take(&mut self.live) {
            self.orders.get_mut(&id).unwrap().state = State::Expired;
        }
        for a in self.accounts.values_mut() {
            a.reserved = 0;
            a.held = 0;
            a.withdrawn = 0;
            a.orders = 0;
            if day - a.last_active >= 30 {
                a.dormant = true;
            }
            if monthly_maintenance {
                a.volume = 0;
                if (1..100_000).contains(&a.cash) {
                    let fee = a.cash.min(500);
                    a.cash -= fee;
                    a.fees += fee;
                }
            }
        }
    }

    fn apply(&mut self, v: &Value) -> Result<bool> {
        let kind = v["type"].as_str().ok_or(BAD)?;
        let ts = integer(v, "ts")?;
        if !(0..=4_102_444_800).contains(&ts) || !matches!(kind,
            "CHECKPOINT" | "INSTRUMENT" | "FEES" | "DEPOSIT" | "WITHDRAW" |
            "ORDER" | "AMEND" | "CANCEL" | "FILL" | "SPLIT")
        {
            return Err(BAD);
        }
        self.advance(ts);
        match kind {
            "CHECKPOINT" => return Ok(true),
            "INSTRUMENT" => self.instrument(v)?,
            "FEES" => self.fees(v)?,
            "DEPOSIT" => self.cash_event(v, true)?,
            "WITHDRAW" => self.cash_event(v, false)?,
            "ORDER" => {
                let account = id(v, "account", 32)?.to_ascii_uppercase();
                let result = self.order(v, &account);
                self.strike(&account, result);
                result?;
            }
            "AMEND" => self.amend(v)?,
            "CANCEL" => self.cancel(v)?,
            "FILL" => self.fill(v)?,
            "SPLIT" => self.split(v)?,
            _ => unreachable!(),
        }
        Ok(false)
    }

    fn instrument(&mut self, v: &Value) -> Result<()> {
        let symbol = id(v, "symbol", 8)?;
        let multiplier = integer(v, "multiplier")?;
        let tick = decimal(v, "tick")?;
        if !(1..=1000).contains(&multiplier) {
            return Err(BAD);
        }
        if self.instruments.contains_key(symbol) {
            return Err("DUP_INSTRUMENT");
        }
        let tick = price(tick, 1)?;
        self.instruments.insert(symbol.to_owned(), Instrument { tick, multiplier: multiplier as Amount });
        Ok(())
    }

    fn fees(&mut self, v: &Value) -> Result<()> {
        let maker = decimal(v, "maker_bps")?;
        let taker = decimal(v, "taker_bps")?;
        let rates = Rates { maker: maker.scaled(4), taker: taker.scaled(4) };
        if maker.places > 4 || taker.places > 4
            || !(0..=1000 * PRICE_UNIT).contains(&rates.taker)
            || !(-1000 * PRICE_UNIT..=rates.taker).contains(&rates.maker)
        {
            return Err("BAD_FEES");
        }
        self.rates = rates;
        Ok(())
    }

    fn strike(&mut self, account: &str, result: Result<()>) {
        if let Some(a) = self.accounts.get_mut(account) {
            match result {
                Ok(()) => a.strikes = 0,
                Err("ACCOUNT_LOCKED" | "BAD_EVENT") => {}
                Err(_) => a.strikes = (a.strikes + 1).min(3),
            }
        }
    }

    fn cash_event(&mut self, v: &Value, deposit: bool) -> Result<()> {
        let account = id(v, "account", 32)?.to_ascii_uppercase();
        let decimal = decimal(v, "amount")?;
        let day = self.day.unwrap();
        let result = if deposit {
            self.deposit(&account, decimal, day)
        } else {
            self.withdraw(&account, decimal, day)
        };
        self.strike(&account, result);
        result
    }

    fn deposit(&mut self, account: &str, decimal: Decimal, day: i64) -> Result<()> {
        let cents = amount(decimal)?;
        if let Some(a) = self.accounts.get_mut(account) {
            a.cash += cents;
            a.touch(day);
            return Ok(());
        }
        if cents < MONEY_UNIT {
            return Err("MIN_DEPOSIT");
        }
        self.accounts.insert(account.to_owned(), Account {
            cash: cents, last_active: day, ..Account::default()
        });
        Ok(())
    }

    fn withdraw(&mut self, account: &str, decimal: Decimal, day: i64) -> Result<()> {
        let a = self.accounts.get_mut(account).ok_or("UNKNOWN_ACCOUNT")?;
        a.check_status(day)?;
        let cents = amount(decimal)?;
        if a.withdrawn + cents > WITHDRAWAL_LIMIT {
            return Err("DAILY_LIMIT");
        }
        if cents > a.available() - a.held {
            return Err("INSUFFICIENT_FUNDS");
        }
        a.cash -= cents;
        a.withdrawn += cents;
        a.touch(day);
        Ok(())
    }

    fn order(&mut self, v: &Value, account: &str) -> Result<()> {
        let name = id(v, "order_id", 32)?;
        let symbol = id(v, "symbol", 32)?;
        let side = Side::parse(v)?;
        let qty = quantity(v)?;
        let limit = decimal(v, "limit")?;
        let instrument = *self.instruments.get(symbol).ok_or("UNKNOWN_SYMBOL")?;
        let a = self.accounts.get_mut(account).ok_or("UNKNOWN_ACCOUNT")?;
        a.check_status(self.day.unwrap())?;
        if self.orders.contains_key(name) {
            return Err("DUP_ORDER_ID");
        }
        let limit = Self::order_terms(qty, 0, limit, instrument)?;
        let order = Order {
            account: account.to_owned(), symbol: symbol.to_owned(), side, qty, limit,
            filled: 0, state: State::New, rates: self.rates, positive_fees: 0,
        };
        if a.orders >= 1000 {
            return Err("TOO_MANY_ORDERS");
        }
        self.order_risk(&order, None, instrument)?;
        let a = self.accounts.get_mut(account).unwrap();
        a.reserved += order.reserve(instrument.multiplier);
        a.orders += 1;
        a.touch(self.day.unwrap());
        self.orders.insert(name.to_owned(), order);
        self.live.insert(name.to_owned(), ());
        Ok(())
    }

    fn order_terms(qty: i64, filled: i64, limit: Decimal, i: Instrument) -> Result<Amount> {
        if qty <= filled || qty > MAX_QTY {
            return Err("BAD_QTY");
        }
        let px = price(limit, i.tick)?;
        if qty as Amount * px * i.multiplier > MAX_ORDER_NOTIONAL {
            return Err("BAD_QTY");
        }
        Ok(px)
    }

    fn order_risk(&self, order: &Order, previous: Option<&str>, i: Instrument) -> Result<()> {
        let a = &self.accounts[&order.account];
        let mut same_side = order.leaves() as Amount;
        for (name, ()) in &self.live {
            if Some(name.as_str()) == previous {
                continue;
            }
            let other = &self.orders[name];
            if other.account != order.account || other.symbol != order.symbol {
                continue;
            }
            if other.side == order.side {
                same_side += other.leaves() as Amount;
            } else if previous.is_none() {
                let crosses = match order.side {
                    Side::Buy => order.limit >= other.limit,
                    Side::Sell => order.limit <= other.limit,
                };
                if crosses {
                    return Err("SELF_CROSS");
                }
            }
        }
        let position = a.position(&order.symbol);
        if order.side == Side::Buy {
            if previous.is_none() && position + same_side > POSITION_LIMIT {
                return Err("POSITION_LIMIT");
            }
            let old_reserve = previous.map_or(0, |name| self.orders[name].reserve(i.multiplier));
            if order.reserve(i.multiplier) - old_reserve > a.available() {
                return Err("INSUFFICIENT_FUNDS");
            }
        } else if same_side > position {
            return Err("INSUFFICIENT_POSITION");
        }
        Ok(())
    }

    fn open_order(&self, name: &str) -> Result<&Order> {
        let o = self.orders.get(name).ok_or("UNKNOWN_ORDER")?;
        if !o.state.open() {
            return Err("ORDER_NOT_OPEN");
        }
        Ok(o)
    }

    fn close_order(&mut self, name: &str, state: State) {
        let o = self.orders.get_mut(name).unwrap();
        let a = self.accounts.get_mut(&o.account).unwrap();
        a.reserved -= o.reserve(self.instruments[&o.symbol].multiplier);
        a.orders -= 1;
        o.state = state;
        self.live.remove(name);
    }

    fn cancel(&mut self, v: &Value) -> Result<()> {
        let name = id(v, "order_id", 32)?;
        self.open_order(name)?;
        self.close_order(name, State::Canceled);
        Ok(())
    }

    fn amend(&mut self, v: &Value) -> Result<()> {
        let name = id(v, "order_id", 32)?;
        let qty = v.get("qty").map(|_| quantity(v)).transpose()?;
        let limit = v.get("limit").map(|_| decimal(v, "limit")).transpose()?;
        if qty.is_none() && limit.is_none() {
            return Err(BAD);
        }
        let old = self.open_order(name)?;
        let instrument = self.instruments[&old.symbol];
        let old_reserve = old.reserve(instrument.multiplier);
        let mut updated = old.clone();
        updated.qty = qty.unwrap_or(old.qty);
        updated.limit = Self::order_terms(updated.qty, old.filled,
            limit.unwrap_or_else(|| Decimal { coefficient: old.limit, places: 4 }), instrument)?;
        self.order_risk(&updated, Some(name), instrument)?;
        let a = self.accounts.get_mut(&updated.account).unwrap();
        a.reserved += updated.reserve(instrument.multiplier) - old_reserve;
        self.orders.insert(name.to_owned(), updated);
        Ok(())
    }

    fn fill(&mut self, v: &Value) -> Result<()> {
        let name = id(v, "order_id", 32)?;
        let fill_id = id(v, "fill_id", 32)?;
        let qty = quantity(v)?;
        let decimal = decimal(v, "price")?;
        let maker = match v["liquidity"].as_str() {
            Some("MAKER") => true,
            Some("TAKER") => false,
            _ => return Err(BAD),
        };
        let order = self.orders.get_mut(name).ok_or("UNKNOWN_ORDER")?;
        let identity = FillIdentity { order: name.to_owned(), qty, price: decimal, maker };
        if let Some(old) = self.fills.get(fill_id) {
            if *old == identity {
                self.counters.dup_fills += 1;
                return Ok(());
            }
            return Err("DUP_FILL");
        }
        if !order.state.open() {
            return Err("ORDER_NOT_OPEN");
        }
        if qty < 1 {
            return Err("BAD_QTY");
        }
        if qty > order.leaves() {
            return Err("OVERFILL");
        }
        let i = self.instruments[&order.symbol];
        let px = price(decimal, i.tick)?;
        if (order.side == Side::Buy && px > order.limit) || (order.side == Side::Sell && px < order.limit) {
            return Err("PRICE_THROUGH_LIMIT");
        }

        let a = self.accounts.get_mut(&order.account).unwrap();
        let units = qty as Amount * i.multiplier;
        let notional = units * px;
        let settlement = half_even(notional, 100);
        let rate = if maker { order.rates.maker } else { order.rates.taker };
        let discount = if !maker && a.volume >= 1_000_000 * PRICE_UNIT { 80 } else { 100 };
        let fee = fill_fee(a, order, notional * rate * discount);
        a.volume += notional;
        a.fees += fee;

        let pos = a.positions.entry(order.symbol.clone()).or_default();
        if order.side == Side::Buy {
            a.cash -= settlement + fee;
            let new_qty = pos.qty + qty as Amount;
            if new_qty == 0 {
                a.positions.remove(&order.symbol);
            } else {
                pos.avg = (pos.avg * pos.qty * i.multiplier + notional + fee * 100)
                    / (new_qty * i.multiplier);
                pos.qty = (new_qty as i64) as Amount;
            }
        } else {
            let proceeds = settlement - fee;
            a.cash += proceeds;
            a.held += proceeds.max(0);
            a.pnl += half_even((px - pos.avg) * units, 100);
            pos.qty -= qty as Amount;
            if pos.qty == 0 {
                a.positions.remove(&order.symbol);
            }
        }

        let old_reserve = order.reserve(i.multiplier);
        order.filled += qty;
        if order.leaves() == 0 {
            order.state = State::Filled;
            a.orders -= 1;
            self.live.remove(name);
        } else {
            order.state = State::Partial;
        }
        a.reserved += order.reserve(i.multiplier) - old_reserve;
        a.touch(self.day.unwrap());
        self.fills.insert(fill_id.to_owned(), identity);
        Ok(())
    }

    fn split(&mut self, v: &Value) -> Result<()> {
        let symbol = id(v, "symbol", 32)?;
        let num = integer(v, "num")? as Amount;
        let den = integer(v, "den")? as Amount;
        let cil = decimal(v, "cil_price")?;
        if num <= 0 || den <= 0 {
            return Err(BAD);
        }
        let i = *self.instruments.get(symbol).ok_or("UNKNOWN_SYMBOL")?;
        if num > 1000 || den > 1000 || num == den {
            return Err("BAD_RATIO");
        }
        let px = price(cil, i.tick)?;
        let affected: Vec<_> = self.live.keys().filter(|name| self.orders[*name].symbol == symbol).cloned().collect();
        for name in affected {
            self.close_order(&name, State::Canceled);
        }
        for a in self.accounts.values_mut() {
            if let Some(pos) = a.positions.get_mut(symbol) {
                let total = pos.qty * num;
                // The split uses a wide intermediate, then stores the quantity as signed 64-bit.
                pos.qty = ((total / den) as i64) as Amount;
                pos.avg = pos.avg.saturating_mul(den) / num;
                let fraction = (total % den) * i.multiplier;
                a.cash += px * fraction / (den * 100);
                a.pnl += (px - pos.avg).saturating_mul(fraction) / (den * 100);
                if pos.qty == 0 {
                    a.positions.remove(symbol);
                }
            }
        }
        Ok(())
    }

    fn snapshot(&mut self, seq: Option<u64>, pending: &BTreeMap<u64, Value>) -> Value {
        let accounts: BTreeMap<_, _> = self.accounts.iter().map(|(k, a)| (k, a.snapshot())).collect();
        let orders: BTreeMap<_, _> = self.live.keys().map(|k| (k, self.orders[k].snapshot())).collect();
        let mut counts = BTreeMap::from([("NEW", 0), ("PARTIALLY_FILLED", 0), ("FILLED", 0), ("CANCELED", 0), ("EXPIRED", 0)]);
        for order in self.orders.values() {
            *counts.get_mut(order.state.name()).unwrap() += 1;
        }
        json!({
            "seq": seq, "final": seq.is_none(), "clock": self.clock, "day": self.day.map(date),
            "accounts": accounts, "open_orders": orders, "order_states": counts,
            "pending": pending.keys().collect::<Vec<_>>(), "rejects": std::mem::take(&mut self.rejects),
            "counters": {"malformed": self.counters.malformed, "dup_ignored": self.counters.dup_ignored,
                "dup_fills": self.counters.dup_fills, "gaps_skipped": self.counters.gaps_skipped,
                "stale": self.counters.stale, "rejects_dropped": self.counters.rejects_dropped},
        })
    }
}

fn fill_fee(account: &mut Account, order: &mut Order, numerator: Amount) -> Amount {
    const FEE_DENOMINATOR: Amount = 1_000_000_000_000;
    if numerator <= 0 {
        return -((-numerator + FEE_DENOMINATOR / 2) / FEE_DENOMINATOR);
    }

    // Accumulate the difference from the base rounding, before the minimum and cap.
    let base = half_even(numerator, FEE_DENOMINATOR);
    account.fee_remainder += numerator - base * FEE_DENOMINATOR;
    let carried = account.fee_remainder / FEE_DENOMINATOR;
    account.fee_remainder %= FEE_DENOMINATOR;
    let fee = (base + carried).max(1).min(2500 - order.positive_fees);
    order.positive_fees += fee;
    fee
}

fn same_event(first: &Value, second: &Value) -> bool {
    match (first, second) {
        (Value::Number(a), Value::Number(b)) if a.is_f64() || b.is_f64() => a.as_f64() == b.as_f64(),
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().all(|(key, value)| {
                b.get(key).is_some_and(|other| same_event(value, other))
            })
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| same_event(x, y))
        }
        _ => first == second,
    }
}

fn write_snapshot(out: &mut impl Write, snapshot: Value) -> io::Result<()> {
    serde_json::to_writer(&mut *out, &snapshot)?;
    out.write_all(b"\n")
}

fn run(input: impl BufRead, mut out: impl Write) -> io::Result<()> {
    let mut ledger = Ledger::default();
    let mut seen: HashMap<u64, Value> = HashMap::new();
    let mut pending: BTreeMap<u64, Value> = BTreeMap::new();
    let mut next = 1_u64;

    for line in input.split(b'\n') {
        let line = line?;
        if std::str::from_utf8(&line).is_ok_and(|s| s.trim().is_empty()) {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(&line) else {
            ledger.counters.malformed += 1;
            continue;
        };
        let Some(seq) = value["seq"].as_u64().filter(|n| (1..=i64::MAX as u64).contains(n)) else {
            ledger.counters.malformed += 1;
            continue;
        };
        if let Some(first) = seen.get(&seq).or_else(|| pending.get(&seq)) {
            if same_event(first, &value) {
                ledger.counters.dup_ignored += 1;
            } else {
                ledger.reject(seq, "DUP_CONFLICT");
            }
            continue;
        }
        if seq < next {
            ledger.counters.stale += 1;
            continue;
        }
        pending.insert(seq, value);
        loop {
            if let Some(value) = pending.remove(&next) {
                match ledger.apply(&value) {
                    Ok(true) => write_snapshot(&mut out, ledger.snapshot(Some(next), &pending))?,
                    Ok(false) => {}
                    Err(code) => ledger.reject(next, code),
                }
                seen.insert(next, value);
                next = next.saturating_add(1);
            } else if pending.len() > FEED_BUFFER {
                let start = *pending.first_key_value().unwrap().0;
                ledger.counters.gaps_skipped += start - next;
                next = start;
            } else {
                break;
            }
        }
    }
    write_snapshot(&mut out, ledger.snapshot(None, &pending))?;
    out.flush()
}

fn main() {
    let _ = run(io::stdin().lock(), BufWriter::new(io::stdout().lock()));
}
