use std::collections::BTreeMap;

use chrono::NaiveDate;
use rusqlite::{Transaction, TransactionBehavior, params};
use tessera_core::market::AggressorSource;
use tessera_core::money::{Price, Qty};
use tessera_core::profile_minute::{MinuteRow, ProfileMinute};
use tessera_core::time::Timestamp;

use crate::bars::{Span, holes};
use crate::block::{BlockTable, Rows, SameTime, cover, unpack};
use crate::codec::{Reader, Scales, decimal, mantissa, put, put_head, zigzag};
use crate::error::Result;
use crate::ticks::{TickKey, TickStore};

pub const MINUTE_BLOCK_NS: i64 = 60 * 60 * 1_000_000_000;

const FORMAT: u8 = 1;
const DATE: &str = "%Y-%m-%d";

const BLOCKS: BlockTable = BlockTable {
    name: "minute_blocks",
    count: "rows",
    same_time: SameTime::KeepAll,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RowAt {
    t: i64,
    row: MinuteRow,
    source: AggressorSource,
}

impl TickStore {
    pub fn write_minutes(
        &self,
        key: TickKey<'_>,
        trade_date: NaiveDate,
        minutes: &[ProfileMinute],
        span: Span,
    ) -> Result<usize> {
        if span.is_empty() {
            return Ok(0);
        }
        let mut conn = self.db.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let open = holes(&covered_within(&tx, key, span)?, span);
        let mut by_block: BTreeMap<i64, Vec<RowAt>> = BTreeMap::new();
        let mut kept = 0;
        for m in minutes
            .iter()
            .filter(|m| open.iter().any(|h| h.contains(m.t.0)))
        {
            by_block
                .entry(m.t.0.div_euclid(MINUTE_BLOCK_NS) * MINUTE_BLOCK_NS)
                .or_default()
                .extend(m.rows.iter().map(|row| RowAt {
                    t: m.t.0,
                    row: *row,
                    source: m.aggressor_source,
                }));
            kept += 1;
        }
        let date = trade_date.format(DATE).to_string();
        for (block, new) in by_block {
            BLOCKS.merge(
                &tx,
                &key_columns(&key),
                &[("trade_date", &date)],
                block,
                new,
            )?;
        }
        cover(
            &tx,
            "minute_coverage",
            &[
                ("source", &key.source),
                ("instrument", &key.instrument),
                ("trade_date", &date),
            ],
            span,
        )?;
        tx.commit()?;
        Ok(kept)
    }

    pub fn read_minutes(&self, key: TickKey<'_>, from: i64, to: i64) -> Result<Vec<ProfileMinute>> {
        if to <= from {
            return Ok(Vec::new());
        }
        let conn = self.db.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT data FROM minute_blocks
             WHERE source = ?1 AND instrument = ?2 AND block < ?4 AND last_t >= ?3
             ORDER BY block",
        )?;
        let blocks = stmt.query_map(params![key.source, key.instrument, from, to], |r| {
            r.get::<_, Vec<u8>>(0)
        })?;
        let mut out: Vec<ProfileMinute> = Vec::new();
        for block in blocks {
            for r in unpack::<RowAt>(&block?)? {
                if r.t < from || r.t >= to {
                    continue;
                }
                match out.last_mut() {
                    Some(m) if m.t.0 == r.t => m.rows.push(r.row),
                    _ => out.push(ProfileMinute {
                        t: Timestamp(r.t),
                        rows: vec![r.row],
                        aggressor_source: r.source,
                    }),
                }
            }
        }
        Ok(out)
    }

    pub fn minutes_covered(&self, key: TickKey<'_>, from: i64, to: i64) -> Result<Vec<Span>> {
        let conn = self.db.lock();
        let tx = conn.unchecked_transaction()?;
        covered_within(&tx, key, Span::new(from, to))
    }

    pub fn minutes_missing(&self, key: TickKey<'_>, from: i64, to: i64) -> Result<Vec<Span>> {
        Ok(holes(
            &self.minutes_covered(key, from, to)?,
            Span::new(from, to),
        ))
    }
}

fn key_columns<'a>(key: &'a TickKey<'a>) -> [(&'static str, &'a dyn rusqlite::ToSql); 2] {
    [("source", &key.source), ("instrument", &key.instrument)]
}

fn covered_within(tx: &Transaction<'_>, key: TickKey<'_>, span: Span) -> Result<Vec<Span>> {
    let mut stmt = tx.prepare_cached(
        "SELECT start, end FROM minute_coverage
         WHERE source = ?1 AND instrument = ?2 AND start < ?4 AND end > ?3 ORDER BY start",
    )?;
    let rows = stmt.query_map(
        params![key.source, key.instrument, span.start, span.end],
        |r| Ok(Span::new(r.get(0)?, r.get(1)?)),
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn source_code(s: AggressorSource) -> u8 {
    match s {
        AggressorSource::Exchange => 0,
        AggressorSource::ReplayMapped => 1,
        AggressorSource::Inferred => 2,
    }
}

impl Rows for RowAt {
    const WHAT: &'static str = "a minute block";

    fn t(&self) -> i64 {
        self.t
    }

    fn encode(rows: &[Self]) -> Result<Vec<u8>> {
        let scales = Scales::of(
            rows.iter().map(|r| r.row.price.0),
            rows.iter()
                .flat_map(|r| [r.row.buy.0, r.row.sell.0, r.row.unknown.0]),
        );
        let int = |d, scale| mantissa(d, scale, Self::WHAT);
        let mut out = Vec::with_capacity(rows.len() * 8 + 8);
        let times: Vec<i64> = rows.iter().map(|r| r.t).collect();
        put_head(&mut out, FORMAT, scales, &times);
        let mut prev = 0i64;
        for r in rows {
            let p = int(r.row.price.0, scales.price)?;
            put(&mut out, zigzag(p - prev));
            prev = p;
        }
        for r in rows {
            for q in [r.row.buy, r.row.sell, r.row.unknown] {
                put(&mut out, zigzag(int(q.0, scales.qty)?));
            }
        }
        for r in rows {
            for n in [r.row.buy_trades, r.row.sell_trades, r.row.unknown_trades] {
                put(&mut out, u64::from(n));
            }
        }
        for r in rows {
            out.push(source_code(r.source));
        }
        Ok(out)
    }

    fn decode(raw: &[u8]) -> Result<Vec<Self>> {
        let mut r = Reader::new(raw, Self::WHAT);
        let (scales, t) = r.head(FORMAT)?;
        let n = t.len();
        let mut price = Vec::with_capacity(n);
        let mut prev = 0i64;
        for _ in 0..n {
            prev += r.signed()?;
            price.push(prev);
        }
        let mut sides = Vec::with_capacity(n);
        for _ in 0..n {
            sides.push([r.signed()?, r.signed()?, r.signed()?]);
        }
        let mut trades = Vec::with_capacity(n);
        for _ in 0..n {
            let mut count = || -> Result<u32> {
                u32::try_from(r.varint()?).map_err(|_| r.malformed("trade count"))
            };
            trades.push([count()?, count()?, count()?]);
        }
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let source = match r.byte()? {
                0 => AggressorSource::Exchange,
                1 => AggressorSource::ReplayMapped,
                2 => AggressorSource::Inferred,
                _ => return Err(r.malformed("aggressor source")),
            };
            let q = |m: i64| Qty(decimal(m, scales.qty));
            out.push(RowAt {
                t: t[i],
                row: MinuteRow {
                    price: Price(decimal(price[i], scales.price)),
                    buy: q(sides[i][0]),
                    sell: q(sides[i][1]),
                    unknown: q(sides[i][2]),
                    buy_trades: trades[i][0],
                    sell_trades: trades[i][1],
                    unknown_trades: trades[i][2],
                },
                source,
            });
        }
        if !r.done() {
            return Err(r.malformed("trailing bytes"));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::str::FromStr;

    use rust_decimal::Decimal;

    use super::*;

    const KEY: TickKey<'static> = TickKey {
        source: "rithmic-apex",
        instrument: "NQZ6.CME",
    };
    const T0: i64 = 1_791_379_800_000_000_000;
    const MIN: i64 = 60_000_000_000;

    fn date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 10, 7).unwrap()
    }

    fn minute(i: i64) -> ProfileMinute {
        let tick = Decimal::from_str("0.25").unwrap();
        ProfileMinute {
            t: Timestamp(T0 + i * MIN),
            rows: (0..(3 + i % 5))
                .map(|k| MinuteRow {
                    price: Price(Decimal::from(24_810) + tick * Decimal::from(k + i % 7)),
                    buy: Qty::from(1 + (i * 3 + k) % 11),
                    sell: Qty::from((i + k * 5) % 13),
                    unknown: Qty::from(i64::from(k == 1)),
                    buy_trades: u32::try_from(1 + (i + k) % 4).unwrap(),
                    sell_trades: u32::try_from((i * k) % 3).unwrap(),
                    unknown_trades: u32::from(k == 1),
                })
                .collect(),
            aggressor_source: if i % 9 == 0 {
                AggressorSource::Exchange
            } else {
                AggressorSource::ReplayMapped
            },
        }
    }

    #[test]
    fn minutes_read_back_as_written_within_what_is_covered() {
        let store = TickStore::open_in_memory().unwrap();
        let all: Vec<ProfileMinute> = (0..150).filter(|i| i % 17 != 3).map(minute).collect();
        let span = Span::new(T0, T0 + 150 * MIN);
        assert_eq!(
            store.write_minutes(KEY, date(), &all, span).unwrap(),
            all.len()
        );
        assert_eq!(store.read_minutes(KEY, span.start, span.end).unwrap(), all);
        assert_eq!(
            store
                .read_minutes(KEY, T0 + 10 * MIN, T0 + 12 * MIN)
                .unwrap(),
            vec![minute(10), minute(11)]
        );
        assert_eq!(
            store
                .minutes_missing(KEY, T0 - MIN, T0 + 151 * MIN)
                .unwrap(),
            vec![
                Span::new(T0 - MIN, T0),
                Span::new(T0 + 150 * MIN, T0 + 151 * MIN)
            ]
        );
        let other = TickKey {
            source: "rithmic-apex",
            instrument: "ESZ6.CME",
        };
        assert!(
            store
                .read_minutes(other, span.start, span.end)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_minute_already_covered_is_never_written_twice() {
        let store = TickStore::open_in_memory().unwrap();
        let first = Span::new(T0, T0 + 10 * MIN);
        let minutes: Vec<ProfileMinute> = (0..20).map(minute).collect();
        store
            .write_minutes(KEY, date(), &minutes[..10], first)
            .unwrap();
        let wider = Span::new(T0, T0 + 20 * MIN);
        assert_eq!(
            store.write_minutes(KEY, date(), &minutes, wider).unwrap(),
            10,
            "only the minutes outside what was covered"
        );
        assert_eq!(
            store.read_minutes(KEY, wider.start, wider.end).unwrap(),
            minutes
        );
        assert_eq!(
            store.minutes_covered(KEY, wider.start, wider.end).unwrap(),
            vec![wider]
        );
    }

    #[test]
    fn minutes_and_ticks_cover_apart() {
        let store = TickStore::open_in_memory().unwrap();
        let span = Span::new(T0, T0 + 5 * MIN);
        store
            .write_minutes(KEY, date(), &[minute(0)], span)
            .unwrap();
        assert_eq!(
            store.missing(KEY, span.start, span.end).unwrap(),
            vec![span],
            "minutes known whole say nothing of the prints"
        );
    }

    #[test]
    fn the_prune_drops_old_minute_days_with_the_tick_days() {
        let store = TickStore::open_in_memory().unwrap();
        let day = 24 * 60 * MIN;
        for back in 0..4 {
            let start = T0 - back * day;
            let m = ProfileMinute {
                t: Timestamp(start),
                ..minute(0)
            };
            let d = date() - chrono::Days::new(u64::try_from(back).unwrap());
            store
                .write_minutes(KEY, d, &[m], Span::new(start, start + MIN))
                .unwrap();
        }
        let protected = BTreeSet::from([date() - chrono::Days::new(3)]);
        let gone = store.prune(KEY, 2, &protected).unwrap();
        assert_eq!(gone, vec![date() - chrono::Days::new(2)]);
        let left: Vec<i64> = store
            .read_minutes(KEY, T0 - 4 * day, T0 + day)
            .unwrap()
            .iter()
            .map(|m| (T0 - m.t.0) / day)
            .collect();
        assert_eq!(left, vec![3, 1, 0]);
        assert!(
            store
                .minutes_covered(KEY, T0 - 2 * day, T0 - 2 * day + MIN)
                .unwrap()
                .is_empty()
        );
    }
}
