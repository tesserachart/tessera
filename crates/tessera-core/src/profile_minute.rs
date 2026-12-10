use std::collections::BTreeMap;

use crate::market::{Aggressor, AggressorSource, Trade};
use crate::money::{Price, Qty};
use crate::time::{NANOS_PER_MINUTE, Timestamp};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MinuteRow {
    pub price: Price,
    pub buy: Qty,
    pub sell: Qty,
    pub unknown: Qty,
    pub buy_trades: u32,
    pub sell_trades: u32,
    pub unknown_trades: u32,
}

impl MinuteRow {
    pub const fn empty(price: Price) -> Self {
        Self {
            price,
            buy: Qty::ZERO,
            sell: Qty::ZERO,
            unknown: Qty::ZERO,
            buy_trades: 0,
            sell_trades: 0,
            unknown_trades: 0,
        }
    }

    pub fn volume(&self) -> Qty {
        self.buy + self.sell + self.unknown
    }

    pub fn trades(&self) -> u32 {
        self.buy_trades
            .saturating_add(self.sell_trades)
            .saturating_add(self.unknown_trades)
    }

    pub fn is_empty(&self) -> bool {
        self.volume().is_zero() && self.trades() == 0
    }

    fn add(&mut self, t: &Trade) {
        match t.aggressor {
            Aggressor::Buy => {
                self.buy = self.buy + t.size;
                self.buy_trades = self.buy_trades.saturating_add(1);
            }
            Aggressor::Sell => {
                self.sell = self.sell + t.size;
                self.sell_trades = self.sell_trades.saturating_add(1);
            }
            Aggressor::Unknown => {
                self.unknown = self.unknown + t.size;
                self.unknown_trades = self.unknown_trades.saturating_add(1);
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileMinute {
    pub t: Timestamp,
    pub rows: Vec<MinuteRow>,
    pub aggressor_source: AggressorSource,
}

impl ProfileMinute {
    pub fn end(&self) -> Timestamp {
        self.t.add_nanos(NANOS_PER_MINUTE)
    }

    pub fn volume(&self) -> Qty {
        self.rows.iter().fold(Qty::ZERO, |v, r| v + r.volume())
    }

    pub fn trades(&self) -> u64 {
        self.rows.iter().map(|r| u64::from(r.trades())).sum()
    }

    pub fn low(&self) -> Option<Price> {
        self.rows.first().map(|r| r.price)
    }

    pub fn high(&self) -> Option<Price> {
        self.rows.last().map(|r| r.price)
    }

    pub fn of_trades<'a>(trades: impl IntoIterator<Item = &'a Trade>) -> Vec<ProfileMinute> {
        let mut minutes: BTreeMap<i64, (AggressorSource, BTreeMap<Price, MinuteRow>)> =
            BTreeMap::new();
        for t in trades {
            let (source, rows) = minutes
                .entry(minute_of(t.ts).0)
                .or_insert_with(|| (t.aggressor_source, BTreeMap::new()));
            if *source == AggressorSource::Exchange {
                *source = t.aggressor_source;
            }
            rows.entry(t.price)
                .or_insert_with(|| MinuteRow::empty(t.price))
                .add(t);
        }
        minutes
            .into_iter()
            .map(|(t, (aggressor_source, rows))| ProfileMinute {
                t: Timestamp(t),
                rows: rows.into_values().collect(),
                aggressor_source,
            })
            .collect()
    }
}

pub fn minute_of(t: Timestamp) -> Timestamp {
    Timestamp(t.0.div_euclid(NANOS_PER_MINUTE) * NANOS_PER_MINUTE)
}

pub fn minute_after(t: Timestamp) -> Timestamp {
    let floor = minute_of(t);
    if floor == t {
        t
    } else {
        floor.add_nanos(NANOS_PER_MINUTE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instrument::InstrumentId;

    fn print(secs: i64, price: i64, size: i64, aggressor: Aggressor) -> Trade {
        Trade {
            instrument: InstrumentId::new("NQZ6.CME").unwrap(),
            ts: Timestamp(secs * 1_000_000_000),
            price: Price::from(price),
            size: Qty::from(size),
            aggressor,
            aggressor_source: AggressorSource::ReplayMapped,
            order_key: None,
            source: None,
        }
    }

    #[test]
    fn prints_fold_into_minutes_by_price_and_side() {
        let prints = [
            print(60, 101, 2, Aggressor::Buy),
            print(61, 100, 1, Aggressor::Sell),
            print(70, 101, 3, Aggressor::Buy),
            print(119, 101, 1, Aggressor::Unknown),
            print(120, 99, 4, Aggressor::Sell),
        ];
        let minutes = ProfileMinute::of_trades(&prints);
        assert_eq!(minutes.len(), 2);
        let first = &minutes[0];
        assert_eq!(first.t, Timestamp(60 * 1_000_000_000));
        assert_eq!(first.end(), Timestamp(120 * 1_000_000_000));
        assert_eq!(
            first.rows,
            vec![
                MinuteRow {
                    sell: Qty::from(1),
                    sell_trades: 1,
                    ..MinuteRow::empty(Price::from(100))
                },
                MinuteRow {
                    buy: Qty::from(5),
                    unknown: Qty::from(1),
                    buy_trades: 2,
                    unknown_trades: 1,
                    ..MinuteRow::empty(Price::from(101))
                },
            ]
        );
        assert_eq!(first.volume(), Qty::from(7));
        assert_eq!(first.trades(), 4);
        assert_eq!(
            (first.low(), first.high()),
            (Some(Price::from(100)), Some(Price::from(101)))
        );
        assert_eq!(minutes[1].volume(), Qty::from(4));
    }

    #[test]
    fn minutes_round_to_their_edges() {
        let m = NANOS_PER_MINUTE;
        assert_eq!(minute_of(Timestamp(3 * m + 5)), Timestamp(3 * m));
        assert_eq!(minute_after(Timestamp(3 * m + 5)), Timestamp(4 * m));
        assert_eq!(minute_after(Timestamp(3 * m)), Timestamp(3 * m));
        assert_eq!(minute_of(Timestamp(-5)), Timestamp(-m));
    }
}
