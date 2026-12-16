use std::sync::Arc;

use chrono::NaiveDate;
use tessera_core::instrument::{
    ContractMonth, ContractSpec, ExchangeContract, FuturesMonth, Instrument,
    cme_equity_index_expiry, cme_equity_index_roll_date, prev_quarterly,
};
use tessera_core::market::Bar;
use tessera_core::session::SessionCalendar;
use tessera_core::time::local_to_timestamp;
use tessera_core::{InstrumentId, Timestamp};

use crate::history::Read;
use crate::io::ContractRun;
use crate::provider::{BarSeries, BarsRequest, MarketDataProvider, MarketError, exchange_contract};
use crate::router::MarketRouter;

pub const MAX_EARLIER_CONTRACTS: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrontMonthBars {
    pub series: BarSeries,
    pub contracts: Option<Vec<ContractRun>>,
}

struct Earlier {
    instrument: InstrumentId,
    month: ContractMonth,
    roll: NaiveDate,
}

struct Piece {
    instrument: InstrumentId,
    bars: Vec<Bar>,
}

pub async fn front_month_bars(
    router: &MarketRouter,
    conn: &Arc<dyn MarketDataProvider>,
    req: BarsRequest,
    read: Read,
    today: NaiveDate,
) -> Result<FrontMonthBars, MarketError> {
    let plain = router.bars_from(conn, req.clone(), read).await?;
    let unchanged = |series: BarSeries| FrontMonthBars {
        series,
        contracts: None,
    };
    if !req.tf.is_session() {
        return Ok(unchanged(plain));
    }
    let (instrument, spec) = conn.spec(&req.instrument).await?;
    let Some(charted) = exchange_contract(&instrument).filter(|_| spec.roll_date.is_some()) else {
        return Ok(unchanged(plain));
    };
    let Some(month) = charted.expiry else {
        return Ok(unchanged(plain));
    };
    let cal = spec.sessions;
    let limit = req
        .limit
        .unwrap_or(crate::module::DEFAULT_BARS as usize)
        .max(1);
    let mut pieces: Vec<Piece> = Vec::new();
    let mut current = (req.instrument.clone(), month);
    let mut ends: Option<NaiveDate> = None;
    let mut have = 0;
    for step in 0..=MAX_EARLIER_CONTRACTS {
        let earlier = if step < MAX_EARLIER_CONTRACTS {
            earlier_contract(router, conn, &charted, current.1, today).await
        } else {
            None
        };
        let starts = earlier.as_ref().map(|e| e.roll);
        let to = match (req.to, ends) {
            (Some(t), Some(e)) => Some(t.min(Timestamp(day_start(cal, e) - 1))),
            (t, None) => t,
            (None, Some(e)) => Some(Timestamp(day_start(cal, e) - 1)),
        };
        let reaches_window = to.is_none_or(|t| starts.is_none_or(|s| t.0 >= day_start(cal, s)));
        let mut bars = if step == 0 {
            plain.bars.clone()
        } else if reaches_window {
            let asked = BarsRequest {
                instrument: current.0.clone(),
                to,
                limit: Some(limit - have),
                ..req.clone()
            };
            match router.bars_from(conn, asked, read).await {
                Ok(series) => series.bars,
                Err(_) => break,
            }
        } else {
            Vec::new()
        };
        bars.retain(|b| {
            let d = cal.trade_date(b.t);
            starts.is_none_or(|s| d >= s) && ends.is_none_or(|e| d < e)
        });
        have += bars.len();
        pieces.push(Piece {
            instrument: current.0.clone(),
            bars,
        });
        let Some(e) = earlier else { break };
        let starts_at = Timestamp(day_start(cal, e.roll));
        if have >= limit || req.from.is_some_and(|f| f >= starts_at) {
            break;
        }
        ends = Some(e.roll);
        current = (e.instrument, e.month);
    }
    if pieces.iter().skip(1).all(|p| p.bars.is_empty()) {
        return Ok(unchanged(plain));
    }
    pieces.reverse();
    let contracts = pieces
        .iter()
        .filter_map(|p| {
            Some(ContractRun {
                instrument: p.instrument.clone(),
                from: p.bars.first()?.t,
                to: p.bars.last()?.t,
            })
        })
        .collect();
    let charted_open = pieces.last().is_some_and(|p| !p.bars.is_empty());
    Ok(FrontMonthBars {
        series: BarSeries {
            last_bar_open: plain.last_bar_open && charted_open,
            bars: pieces.into_iter().flat_map(|p| p.bars).collect(),
            ..plain
        },
        contracts: Some(contracts),
    })
}

pub const MOST_MONTHS_BETWEEN_CONTRACTS: usize = 3;

pub async fn fronts_since(
    router: &MarketRouter,
    conn: &Arc<dyn MarketDataProvider>,
    front: &Instrument,
    spec: &ContractSpec,
    from: NaiveDate,
    today: NaiveDate,
) -> Result<Vec<FrontRun>, MarketError> {
    let Some((charted, month)) = exchange_contract(front).and_then(|c| c.expiry.map(|m| (c, m)))
    else {
        return Ok(vec![FrontRun::listed(&front.id, None)]);
    };
    if spec.roll_date.is_some() {
        fronts_by_roll(router, conn, &front.id, &charted, month, from).await
    } else {
        fronts_by_expiry(router, conn, &front.id, &charted, month, today).await
    }
}

async fn fronts_by_roll(
    router: &MarketRouter,
    conn: &Arc<dyn MarketDataProvider>,
    front: &InstrumentId,
    charted: &ExchangeContract,
    mut month: ContractMonth,
    from: NaiveDate,
) -> Result<Vec<FrontRun>, MarketError> {
    let mut out = Vec::new();
    let mut current = front.clone();
    for _ in 0..MAX_EARLIER_CONTRACTS {
        let (year, m) = prev_quarterly(month.year, month.month);
        month = ContractMonth { year, month: m };
        let listed = listed_contract(router, conn, charted, month).await?;
        let roll = listed
            .as_ref()
            .and_then(|(_, roll)| *roll)
            .unwrap_or_else(|| cme_equity_index_roll_date(cme_equity_index_expiry(year, m)));
        out.push(FrontRun::listed(&current, Some(roll)));
        let Some((earlier, _)) = listed.filter(|_| roll > from) else {
            break;
        };
        current = earlier;
    }
    out.push(FrontRun::unlisted());
    Ok(out)
}

async fn fronts_by_expiry(
    router: &MarketRouter,
    conn: &Arc<dyn MarketDataProvider>,
    front: &InstrumentId,
    charted: &ExchangeContract,
    month: ContractMonth,
    today: NaiveDate,
) -> Result<Vec<FrontRun>, MarketError> {
    let mut earlier = month;
    let mut since = today;
    for _ in 0..MOST_MONTHS_BETWEEN_CONTRACTS {
        earlier = month_before(earlier);
        let want = ExchangeContract::new(&charted.exchange, &charted.root, Some(earlier));
        if let Some(found) = router.contract_on(conn.id(), &want).await? {
            if let Some(last) = found.expiry.filter(|e| *e < today) {
                since = last + chrono::Duration::days(1);
            }
            break;
        }
    }
    Ok(vec![
        FrontRun::listed(front, Some(since)),
        FrontRun::unlisted(),
    ])
}

async fn listed_contract(
    router: &MarketRouter,
    conn: &Arc<dyn MarketDataProvider>,
    charted: &ExchangeContract,
    month: ContractMonth,
) -> Result<Option<(InstrumentId, Option<NaiveDate>)>, MarketError> {
    let want = ExchangeContract::new(&charted.exchange, &charted.root, Some(month));
    let Some(found) = router.contract_on(conn.id(), &want).await? else {
        return Ok(None);
    };
    let roll = conn.spec(&found.id).await?.1.roll_date;
    Ok(Some((found.id, roll)))
}

fn month_before(m: ContractMonth) -> ContractMonth {
    match FuturesMonth::from_number(m.month.number() - 1) {
        Some(month) => ContractMonth {
            year: m.year,
            month,
        },
        None => ContractMonth {
            year: m.year - 1,
            month: FuturesMonth::Z,
        },
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrontRun {
    pub contract: Option<InstrumentId>,
    pub since: Option<NaiveDate>,
}

impl FrontRun {
    pub fn listed(contract: &InstrumentId, since: Option<NaiveDate>) -> Self {
        Self {
            contract: Some(contract.clone()),
            since,
        }
    }

    fn unlisted() -> Self {
        Self {
            contract: None,
            since: None,
        }
    }
}

pub fn front_on(runs: &[FrontRun], date: NaiveDate) -> Option<&FrontRun> {
    runs.iter().find(|r| r.since.is_none_or(|s| date >= s))
}

async fn earlier_contract(
    router: &MarketRouter,
    conn: &Arc<dyn MarketDataProvider>,
    charted: &ExchangeContract,
    month: ContractMonth,
    today: NaiveDate,
) -> Option<Earlier> {
    let (year, m) = prev_quarterly(month.year, month.month);
    let month = ContractMonth { year, month: m };
    let want = ExchangeContract::new(&charted.exchange, &charted.root, Some(month));
    let found = router.contract_on(conn.id(), &want).await.ok()??;
    let (_, spec) = conn.spec(&found.id).await.ok()?;
    let roll = spec.roll_date.filter(|r| *r <= today)?;
    Some(Earlier {
        instrument: found.id,
        month,
        roll,
    })
}

fn day_start(cal: SessionCalendar, date: NaiveDate) -> i64 {
    local_to_timestamp(cal.tz(), date, 0, 0).0
}
