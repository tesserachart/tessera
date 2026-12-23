use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::NaiveDate;
use futures::StreamExt;
use parking_lot::Mutex;
use rust_decimal::Decimal;
use tessera_core::capabilities::MarketCapabilities;
use tessera_core::clock::ManualClock;
use tessera_core::health::ProviderHealth;
use tessera_core::instrument::{AssetClass, ContractSpec, Instrument};
use tessera_core::market::{Aggressor, AggressorSource, Quote, Trade};
use tessera_core::origin::Origin;
use tessera_core::session::SessionCalendar;
use tessera_core::settle::{settle, settle_async};
use tessera_core::time::{NANOS_PER_MINUTE, NANOS_PER_SEC, local_to_timestamp};
use tessera_core::{InstrumentId, Price, Qty, Timeframe, Timestamp};
use tessera_host::{EventBus, TopicSizing};
use tessera_market::history::BarCache;
use tessera_market::hub::minutes::FlowPiece;
use tessera_market::hub::{
    FILL_WAIT, MarketHub, PULL_SPAN, PumpKey, RECORDING_LINGER, REFUSED_AGAIN, Read,
};
use tessera_market::io::{
    BigTradeTier, BigTradesOutput, CompactFootprint, FootprintUpdate, GetBigTradesInput,
    TradesUpdate,
};
use tessera_market::line::{self, Priority};
use tessera_market::orderflow::tools::{GetBigTrades, big_trade_threshold};
use tessera_market::saved::{Contract, HeldWrites, Rewritten, SavedTrades};
use tessera_market::{
    BarSeries, BarsRequest, KeepPiece, LiveBar, MarketDataProvider, MarketError, MarketRouter,
    MarketStream, MockConfig, MockMarket, ReplayedPiece, TradesRequest,
};
use tessera_protocol::topics::names;
use tessera_store::bars::BarStore;
use tessera_store::ticks::{Span, TickRow, TickStore};
use tessera_tools::{Tool, ToolCtx};
use tokio::sync::{broadcast, watch};

const _: () = assert!(
    tessera_core::settle::STALL.as_nanos() > FILL_WAIT.as_nanos(),
    "a read that waits out the hub's fill wait has not stalled"
);

const EVERY: i64 = 15 * NANOS_PER_SEC;
const CAL: SessionCalendar = SessionCalendar::CmeEquityIndex;
const SOURCE: &str = "replays";

fn nq() -> InstrumentId {
    InstrumentId::new("NQZ6.CME").unwrap()
}

fn date(m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, m, d).unwrap()
}

fn at(m: u32, d: u32, h: u32, min: u32) -> i64 {
    local_to_timestamp(CAL.tz(), date(m, d), h, min).0
}

fn session(m: u32, d: u32) -> Span {
    let s = CAL.session(date(m, d)).unwrap();
    Span::new(s.open.0, s.close.0)
}

fn contract() -> Contract {
    Contract::new(SOURCE, &nq())
}

fn print(t: i64, aggressor_source: AggressorSource) -> Trade {
    let k = t / EVERY;
    Trade {
        instrument: nq(),
        ts: Timestamp(t),
        price: Price(
            Decimal::from(24_000) + Decimal::from_str("0.25").unwrap() * Decimal::from(k % 40),
        ),
        size: Qty::from(1 + k % 5),
        aggressor: if k % 2 == 0 {
            Aggressor::Buy
        } else {
            Aggressor::Sell
        },
        aggressor_source,
        order_key: None,
        source: None,
    }
}

fn truth(span: Span) -> Vec<Trade> {
    let first = span.start + (EVERY - span.start.rem_euclid(EVERY)) % EVERY;
    (first..span.end)
        .step_by(EVERY as usize)
        .filter(|t| CAL.is_open(Timestamp(*t)))
        .map(|t| print(t, AggressorSource::ReplayMapped))
        .collect()
}

fn seen(trades: &[Trade]) -> Vec<(i64, String, String, Aggressor)> {
    trades
        .iter()
        .map(|t| {
            (
                t.ts.0,
                t.price.0.normalize().to_string(),
                t.size.0.normalize().to_string(),
                t.aggressor,
            )
        })
        .collect()
}

struct Replays {
    mock: MockMarket,
    now: Mutex<Timestamp>,
    live: Mutex<broadcast::Sender<Trade>>,
    minutes: std::sync::atomic::AtomicBool,
    asked_minutes: Mutex<Vec<Span>>,
    open: watch::Sender<bool>,
    held_before: watch::Sender<Option<i64>>,
    asked: Mutex<Vec<Span>>,
    asked_for: Mutex<Vec<InstrumentId>>,
    asked_as: Mutex<Vec<(InstrumentId, Priority)>>,
    in_flight: AtomicUsize,
    most_in_flight: AtomicUsize,
    refuse_before: Mutex<Option<i64>>,
    minutes_refused_after: Mutex<Option<i64>>,
    stalls_at: Mutex<Option<i64>>,
    serving: watch::Sender<bool>,
}

impl Replays {
    fn new(now: i64) -> Arc<Self> {
        let clock = Arc::new(ManualClock::new(Timestamp(now)));
        let mut cfg = MockConfig::new(clock);
        cfg.intraday_sessions = 1;
        cfg.daily_sessions = 1;
        Arc::new(Self {
            mock: MockMarket::new(cfg),
            now: Mutex::new(Timestamp(now)),
            live: Mutex::new(broadcast::channel(4096).0),
            minutes: std::sync::atomic::AtomicBool::new(false),
            asked_minutes: Mutex::new(Vec::new()),
            open: watch::channel(true).0,
            held_before: watch::channel(None).0,
            asked: Mutex::new(Vec::new()),
            asked_for: Mutex::new(Vec::new()),
            asked_as: Mutex::new(Vec::new()),
            in_flight: AtomicUsize::new(0),
            most_in_flight: AtomicUsize::new(0),
            refuse_before: Mutex::new(None),
            minutes_refused_after: Mutex::new(None),
            stalls_at: Mutex::new(None),
            serving: watch::channel(true).0,
        })
    }

    fn asked(&self) -> Vec<Span> {
        self.asked.lock().clone()
    }

    fn send(&self, t: Trade) {
        self.live.lock().send(t).unwrap();
    }

    fn drop_live(&self) {
        *self.live.lock() = broadcast::channel(4096).0;
    }

    fn serve_minutes(&self) {
        self.minutes.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl MarketDataProvider for Replays {
    fn id(&self) -> &str {
        SOURCE
    }
    fn display_name(&self) -> &str {
        "Replays"
    }
    fn capabilities(&self) -> MarketCapabilities {
        self.mock.capabilities()
    }
    fn health(&self) -> ProviderHealth {
        self.mock.health()
    }
    fn prices_flowing(&self) -> bool {
        *self.serving.borrow()
    }
    async fn search(
        &self,
        q: &str,
        a: Option<AssetClass>,
        n: usize,
    ) -> Result<Vec<Instrument>, MarketError> {
        self.mock.search(q, a, n).await
    }
    async fn resolve(&self, input: &str) -> Result<InstrumentId, MarketError> {
        self.mock.resolve(input).await
    }
    async fn spec(&self, i: &InstrumentId) -> Result<(Instrument, ContractSpec), MarketError> {
        self.mock.spec(i).await
    }
    async fn get_bars(&self, req: BarsRequest) -> Result<BarSeries, MarketError> {
        self.mock.get_bars(req).await
    }
    async fn replay_trades(&self, req: TradesRequest) -> Result<Vec<Trade>, MarketError> {
        let _ = self.open.subscribe().wait_for(|o| *o).await;
        if !*self.serving.borrow() {
            return Err(MarketError::Unavailable("logged out".into()));
        }
        let span = Span::new(req.from.unwrap().0, req.to.unwrap().0);
        self.asked.lock().push(span);
        self.asked_for.lock().push(req.instrument.clone());
        self.asked_as
            .lock()
            .push((req.instrument.clone(), line::priority()));
        let n = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_in_flight.fetch_max(n, Ordering::SeqCst);
        let _ = self
            .held_before
            .subscribe()
            .wait_for(|h| h.is_none_or(|t| span.start >= t))
            .await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        if self.refuse_before.lock().is_some_and(|r| span.start < r) {
            return Err(MarketError::InvalidRequest(
                "older than the replay keeps".into(),
            ));
        }
        Ok(truth(span))
    }
    async fn replay_trades_piecewise(
        &self,
        req: TradesRequest,
        keep: KeepPiece<'_>,
    ) -> Result<(), MarketError> {
        let (from, to) = (req.from.unwrap(), req.to.unwrap());
        let stall = self
            .stalls_at
            .lock()
            .take_if(|t| from.0 < *t && *t < to.0)
            .map(Timestamp);
        let Some(stall) = stall else {
            let trades = self.replay_trades(req).await?;
            keep(ReplayedPiece { from, to, trades });
            return Ok(());
        };
        self.asked.lock().push(Span::new(from.0, to.0));
        keep(ReplayedPiece {
            from,
            to: stall,
            trades: truth(Span::new(from.0, stall.0)),
        });
        Err(MarketError::Unavailable("no answer from the feed".into()))
    }
    fn serves_profile_minutes(&self) -> bool {
        self.minutes.load(Ordering::SeqCst)
    }
    async fn replay_profile_minutes(
        &self,
        req: TradesRequest,
    ) -> Result<Vec<tessera_core::profile_minute::ProfileMinute>, MarketError> {
        let now = self.now.lock().0;
        let end = req
            .to
            .unwrap()
            .0
            .min(now - now.rem_euclid(NANOS_PER_MINUTE));
        let span = Span::new(req.from.unwrap().0, end.max(req.from.unwrap().0));
        self.asked_minutes.lock().push(span);
        tokio::time::sleep(Duration::from_millis(5)).await;
        if self.refuse_before.lock().is_some_and(|r| span.start < r)
            || self
                .minutes_refused_after
                .lock()
                .is_some_and(|r| span.end > r)
        {
            return Err(MarketError::InvalidRequest(
                "reference data not available".into(),
            ));
        }
        Ok(tessera_core::profile_minute::ProfileMinute::of_trades(
            &truth(span),
        ))
    }
    async fn quote(&self, i: &InstrumentId) -> Result<Quote, MarketError> {
        let mut q = self.mock.quote(i).await?;
        q.ts = *self.now.lock();
        Ok(q)
    }
    fn subscribe_quotes(&self, i: &[InstrumentId]) -> Result<MarketStream<Quote>, MarketError> {
        self.mock.subscribe_quotes(i)
    }
    fn subscribe_trades(&self, _: &[InstrumentId]) -> Result<MarketStream<Trade>, MarketError> {
        let rx = self.live.lock().subscribe();
        Ok(futures::stream::unfold(rx, |mut rx| async move {
            loop {
                match rx.recv().await {
                    Ok(t) => return Some((t, rx)),
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        })
        .boxed())
    }
    fn subscribe_bars(
        &self,
        i: &InstrumentId,
        tf: Timeframe,
    ) -> Result<MarketStream<LiveBar>, MarketError> {
        self.mock.subscribe_bars(i, tf)
    }
}

fn hub(fake: &Arc<Replays>, saved: &Arc<SavedTrades>) -> Arc<MarketHub> {
    let router = MarketRouter::new();
    router.add(fake.clone()).unwrap();
    let bus = Arc::new(EventBus::new());
    for t in [names::MARKET_TRADES, names::MARKET_FOOTPRINT] {
        bus.register(t, TopicSizing::MARKET).unwrap();
    }
    let hub = MarketHub::new(router, bus);
    hub.set_linger(Duration::ZERO);
    hub.set_saved_trades(Arc::clone(saved));
    hub
}

fn saved_in(dir: &tempfile::TempDir) -> Arc<SavedTrades> {
    SavedTrades::new(Arc::new(TickStore::open_in_dir(dir.path()).unwrap()))
}

fn seed(saved: &SavedTrades, spans: &[Span]) {
    for s in spans {
        let rows: Vec<TickRow> = truth(*s).iter().map(TickRow::of).collect();
        saved.save_now(&contract(), CAL, &rows, *s).unwrap();
    }
}

fn days(saved: &SavedTrades) -> Vec<NaiveDate> {
    saved
        .store()
        .days(contract().key())
        .unwrap()
        .iter()
        .map(|d| d.trade_date)
        .collect()
}

async fn settled(hub: &MarketHub, fake: &Replays) {
    let now = *fake.now.lock();
    let open = CAL.last_sessions(Timestamp(now.0 - 1), 1)[0].open;
    settle_async(
        "the session read",
        || async move {
            let read = hub.history(&nq(), Some(open), None, Some(1)).await.unwrap();
            (read.filling, fake.asked().len())
        },
        |(filling, _)| !filling,
    )
    .await;
}

#[derive(Debug, PartialEq)]
struct Pulling {
    filling: bool,
    gaps: Vec<Span>,
    prints: usize,
    asked: usize,
}

async fn pulled(hub: &MarketHub, fake: &Replays, span: Span) -> (Vec<Trade>, Read) {
    let last = Mutex::new(None);
    let kept = &last;
    settle_async(
        "the pull",
        || async move {
            let (got, r) = read(hub, span).await;
            let seen = Pulling {
                filling: r.filling,
                gaps: r.gaps.spans().to_vec(),
                prints: got.len(),
                asked: fake.asked().len(),
            };
            *kept.lock() = Some((got, r));
            seen
        },
        |p| !p.filling,
    )
    .await;
    last.into_inner().expect("a read")
}

async fn read(hub: &MarketHub, span: Span) -> (Vec<Trade>, Read) {
    let mut got = Vec::new();
    let r = hub
        .each_print(&nq(), Timestamp(span.start), Timestamp(span.end), |t| {
            got.push(t.clone());
        })
        .await
        .unwrap();
    (got, r)
}

async fn closed_chart(hub: &MarketHub) {
    tokio::time::sleep(Duration::from_millis(50)).await;
    tokio::task::yield_now().await;
    assert_eq!(hub.pump_count(), 0, "the chart's feeds ended");
}

#[tokio::test(start_paused = true)]
async fn a_recordings_live_prints_are_saved_per_trade_date_and_read_back_identical() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let fake = Replays::new(at(10, 2, 14, 42));
    let hub = hub(&fake, &saved);
    let chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;

    let live = |t: i64, k: i64| Trade {
        size: Qty::from(1 + k),
        order_key: Some(k as u32),
        aggressor_source: AggressorSource::Exchange,
        ..print(t, AggressorSource::Exchange)
    };
    let friday = at(10, 2, 14, 42) + 31 * NANOS_PER_SEC;
    let monday = at(10, 2, 18, 0) + NANOS_PER_SEC;
    let batches = [
        vec![
            live(friday, 0),
            live(friday + 1_000, 1),
            live(friday + 2_000, 2),
        ],
        vec![live(friday + 2_000, 3), live(friday + 9_000, 4)],
        vec![live(monday, 5), live(monday, 6), live(monday + 4_000, 7)],
    ];
    for b in &batches {
        for t in b {
            fake.send(t.clone());
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    drop(chart);
    closed_chart(&hub).await;
    saved.settle();

    let pushed: Vec<TickRow> = batches.iter().flatten().map(TickRow::of).collect();
    let store = saved.store();
    let got = store
        .read(contract().key(), friday, monday + 4_000 + 1)
        .unwrap();
    assert_eq!(got, pushed, "every field of every print, in order");
    let by_day: Vec<(NaiveDate, u64)> = store
        .days(contract().key())
        .unwrap()
        .iter()
        .filter(|d| d.trade_date >= date(10, 2))
        .map(|d| (d.trade_date, d.prints))
        .collect();
    let session_before = truth(Span::new(session(10, 2).start, friday)).len() as u64;
    assert_eq!(
        by_day,
        vec![(date(10, 2), session_before + 5), (date(10, 5), 3)],
        "the session read before the recording and the recording, by trade date"
    );
    assert!(
        store
            .missing(contract().key(), session(10, 2).start, monday + 4_001)
            .unwrap()
            .iter()
            .all(|h| !CAL.is_open(Timestamp(h.start))),
        "known whole from the session's open through the last print"
    );
    assert!(
        saved.contract(&contract()).is_some(),
        "kept for offline replay"
    );
}

#[tokio::test(start_paused = true)]
async fn a_watched_market_records_and_saves_its_prints_with_no_chart_open() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let fake = Replays::new(at(10, 2, 14, 42));
    let hub = hub(&fake, &saved);
    assert_eq!(hub.keep_recording(&[nq()]), vec![nq()]);
    tokio::time::sleep(Duration::from_millis(10)).await;

    let t0 = at(10, 2, 14, 42) + 31 * NANOS_PER_SEC;
    let live: Vec<Trade> = (0..4)
        .map(|k| Trade {
            order_key: Some(k as u32),
            ..print(t0 + k * 1_000, AggressorSource::Exchange)
        })
        .collect();
    for t in &live {
        fake.send(t.clone());
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(hub.pump_count() > 0, "it records while watched");

    assert!(hub.keep_recording(&[]).is_empty());
    closed_chart(&hub).await;
    saved.settle();
    let got = saved
        .store()
        .read(contract().key(), t0, t0 + 4_000)
        .unwrap();
    assert_eq!(
        got,
        live.iter().map(TickRow::of).collect::<Vec<_>>(),
        "every print with its aggressor side"
    );
}

#[tokio::test(start_paused = true)]
async fn a_session_saved_whole_opens_after_a_restart_with_no_request() {
    let dir = tempfile::tempdir().unwrap();
    let evening = at(10, 2, 17, 30);
    let day = session(10, 2);
    {
        let saved = saved_in(&dir);
        let fake = Replays::new(evening);
        let hub = hub(&fake, &saved);
        let chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
        settled(&hub, &fake).await;
        let (got, r) = read(&hub, day).await;
        assert_eq!(seen(&got), seen(&truth(day)));
        assert_eq!((r.gaps.spans(), r.filling), (&[][..], false));
        assert_eq!(
            fake.asked().len(),
            5,
            "23 hours: the newest half hour, then pieces of six hours"
        );
        drop(chart);
        closed_chart(&hub).await;
        saved.settle();
    }

    let saved = saved_in(&dir);
    let fake = Replays::new(evening);
    let hub = hub(&fake, &saved);
    let _chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
    settled(&hub, &fake).await;
    let (got, r) = read(&hub, day).await;
    assert_eq!(seen(&got), seen(&truth(day)));
    assert_eq!((r.gaps.spans(), r.filling), (&[][..], false));
    assert_eq!(
        fake.asked(),
        Vec::<Span>::new(),
        "nothing asked of the connection"
    );
}

async fn five_minute_volumes(hub: &MarketHub, opens: &[Timestamp], now: i64) -> Vec<Option<f64>> {
    let read = hub
        .bar_flows(&nq(), Timeframe::M5, opens, true, u64::MAX, Timestamp(now))
        .await
        .unwrap();
    read.bars
        .iter()
        .map(|b| b.map(|f| f.sides.volume))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn prints_saved_short_under_whole_coverage_are_asked_again_where_the_minutes_traded() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let day = session(10, 2);
    let (noon, one) = (at(10, 2, 12, 0), at(10, 2, 13, 0));
    let short: Vec<TickRow> = truth(day)
        .iter()
        .filter(|t| t.ts.0 < noon || t.ts.0 >= one)
        .map(TickRow::of)
        .collect();
    saved.save_now(&contract(), CAL, &short, day).unwrap();
    let now = at(10, 2, 17, 30);
    let fake = Replays::new(now);
    let hub = hub(&fake, &saved);
    let opens: Vec<Timestamp> = (0..12)
        .map(|k| Timestamp(noon + k * 5 * NANOS_PER_MINUTE))
        .collect();
    let five = 5 * NANOS_PER_MINUTE;
    let truly: Vec<Option<f64>> = opens
        .iter()
        .map(|o| {
            let traded: Decimal = truth(Span::new(o.0, o.0 + five))
                .iter()
                .map(|t| t.size.0)
                .sum();
            Some(traded.to_string().parse().unwrap())
        })
        .collect();

    assert_eq!(
        five_minute_volumes(&hub, &opens, now).await,
        vec![Some(0.0); 12],
        "with nothing to check against, the saved day reads as it was saved"
    );
    assert!(fake.asked().is_empty());

    hub.router().set_bar_cache(BarCache::new(
        Arc::new(BarStore::open_in_memory().unwrap()) as _,
        Arc::new(ManualClock::new(Timestamp(now))) as _,
    ));
    hub.router()
        .get_bars(BarsRequest {
            instrument: nq(),
            tf: Timeframe::M1,
            from: Some(Timestamp(day.start)),
            to: Some(Timestamp(day.end - 1)),
            limit: None,
            rth_only: false,
        })
        .await
        .unwrap();
    let mut rewritten = saved.rewritten();
    let _chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
    let first = five_minute_volumes(&hub, &opens, now).await;
    assert!(
        first.iter().all(Option::is_none),
        "bars built from the short prints are not served again: {first:?}"
    );
    let Ok(Rewritten { instrument, span }) = rewritten.try_recv() else {
        panic!("the hour the prints miss is announced");
    };
    assert_eq!(instrument, nq());
    assert_eq!(
        span,
        Span::new(noon, one),
        "from the first minute that traded with no saved print"
    );
    assert_eq!(
        saved
            .store()
            .missing(contract().key(), day.start, day.end)
            .unwrap(),
        vec![span]
    );

    let (got, r) = pulled(&hub, &fake, day).await;
    assert_eq!(seen(&got), seen(&truth(day)));
    assert!(r.gaps.is_empty());
    assert!(
        fake.asked()
            .iter()
            .all(|a| a.start >= span.start && a.end <= one),
        "only the hour the prints missed is asked: {:?}",
        fake.asked()
    );
    assert_eq!(five_minute_volumes(&hub, &opens, now).await, truly);
}

#[tokio::test(start_paused = true)]
async fn a_market_quiet_since_it_reconnected_replays_through_the_print_its_quote_shows() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let last_print = at(10, 2, 14, 42);
    let fake = Replays::new(last_print);
    let hub = hub(&fake, &saved);
    let _chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
    settled(&hub, &fake).await;

    let through_the_quote = Span::new(session(10, 2).start, last_print + 1);
    let (got, r) = read(&hub, through_the_quote).await;
    assert_eq!(
        got.last().map(|t| t.ts.0),
        Some(last_print),
        "the print the quote was taken from"
    );
    assert_eq!(seen(&got), seen(&truth(through_the_quote)));
    assert_eq!((r.gaps.spans(), r.filling), (&[][..], false));
}

#[tokio::test(start_paused = true)]
async fn a_partly_saved_session_asks_only_the_span_it_misses() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let day = session(10, 2);
    let (noon, gap_end) = (at(10, 2, 12, 0), at(10, 2, 12, 45));
    seed(
        &saved,
        &[Span::new(day.start, noon), Span::new(gap_end, day.end)],
    );

    let fake = Replays::new(at(10, 2, 17, 30));
    let hub = hub(&fake, &saved);
    let _chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
    settled(&hub, &fake).await;
    assert_eq!(
        fake.asked(),
        vec![Span::new(noon, gap_end)],
        "the missing 45 minutes in one ask"
    );
    let (got, r) = read(&hub, day).await;
    assert_eq!(seen(&got), seen(&truth(day)));
    assert!(r.gaps.is_empty());
    saved.settle();
    assert!(
        saved
            .store()
            .missing(contract().key(), day.start, day.end)
            .unwrap()
            .is_empty()
    );
}

fn asked_once_each(asked: &[Span]) {
    let mut spans = asked.to_vec();
    spans.sort_by_key(|s| s.start);
    assert!(
        spans.windows(2).all(|w| w[0].end <= w[1].start),
        "a span was asked twice: {asked:?}"
    );
}

fn held(saved: &SavedTrades, span: Span) -> bool {
    saved
        .store()
        .missing(contract().key(), span.start, span.end)
        .unwrap()
        .is_empty()
}

fn router_of(fake: &Arc<Replays>) -> Arc<MarketRouter> {
    let router = MarketRouter::new();
    router.add(fake.clone()).unwrap();
    router
}

#[tokio::test(start_paused = true)]
async fn a_chart_reopened_while_its_replay_is_out_waits_for_that_answer_instead_of_asking_again() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let evening = at(10, 2, 17, 30);
    let fake = Replays::new(evening);
    let hub = hub(&fake, &saved);
    fake.held_before.send_replace(Some(i64::MAX));
    let chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
    settle_async(
        "a replay is out",
        || async { fake.asked().len() },
        |n| *n == 1,
    )
    .await;
    drop(chart);
    closed_chart(&hub).await;
    let _chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
    tokio::time::sleep(FILL_WAIT * 4).await;
    assert_eq!(fake.asked().len(), 1);
    fake.held_before.send_replace(None);
    settled(&hub, &fake).await;
    asked_once_each(&fake.asked());
    let today = Span::new(session(10, 2).start, evening);
    let (got, r) = read(&hub, today).await;
    assert_eq!(seen(&got), seen(&truth(today)));
    assert!(r.gaps.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_replay_answered_after_its_chart_closed_is_saved_and_never_asked_again() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let fake = Replays::new(at(10, 2, 17, 30));
    let hub = hub(&fake, &saved);
    fake.held_before.send_replace(Some(i64::MAX));
    let chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
    settle_async(
        "a replay is out",
        || async { fake.asked().len() },
        |n| *n == 1,
    )
    .await;
    let first = fake.asked()[0];
    drop(chart);
    closed_chart(&hub).await;
    fake.held_before.send_replace(None);
    settle_async(
        "the answer is saved",
        || async { held(&saved, first) },
        |h| *h,
    )
    .await;
    let _chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
    settled(&hub, &fake).await;
    assert!(fake.asked().len() > 1, "the reopened chart reads on");
    asked_once_each(&fake.asked());
}

#[tokio::test(start_paused = true)]
async fn a_reply_that_stalls_keeps_what_arrived_and_asks_only_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let now = at(10, 2, 17, 30);
    let fake = Replays::new(now);
    let router = router_of(&fake);
    let span = Span::new(at(10, 2, 9, 30), at(10, 2, 16, 0));
    let stall = at(10, 2, 12, 0);
    *fake.stalls_at.lock() = Some(stall);
    let rows = saved
        .fetch(&router, &contract(), CAL, span, Timestamp(now))
        .await
        .unwrap();
    assert_eq!(fake.asked(), vec![span, Span::new(stall, span.end)]);
    assert_eq!(
        rows,
        truth(span).iter().map(TickRow::of).collect::<Vec<_>>()
    );
    assert!(held(&saved, span));
}

#[tokio::test(start_paused = true)]
async fn a_read_over_a_span_saved_in_its_middle_asks_only_each_side() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let now = at(10, 2, 17, 30);
    let middle = Span::new(at(10, 2, 11, 0), at(10, 2, 13, 0));
    seed(&saved, &[middle]);
    let fake = Replays::new(now);
    let router = router_of(&fake);
    let span = Span::new(at(10, 2, 9, 30), at(10, 2, 16, 0));
    let rows = saved
        .fetch(&router, &contract(), CAL, span, Timestamp(now))
        .await
        .unwrap();
    assert_eq!(
        fake.asked(),
        vec![
            Span::new(span.start, middle.start),
            Span::new(middle.end, span.end)
        ]
    );
    assert_eq!(
        rows,
        truth(span).iter().map(TickRow::of).collect::<Vec<_>>()
    );
}

#[tokio::test(start_paused = true)]
async fn two_overlapping_reads_at_once_ask_each_span_once() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let now = at(10, 2, 17, 30);
    let fake = Replays::new(now);
    let router = router_of(&fake);
    fake.held_before.send_replace(Some(i64::MAX));
    let (a, b) = (
        Span::new(at(10, 2, 9, 30), at(10, 2, 12, 0)),
        Span::new(at(10, 2, 11, 0), at(10, 2, 14, 0)),
    );
    let first = tokio::spawn({
        let (saved, router) = (Arc::clone(&saved), Arc::clone(&router));
        async move {
            saved
                .fetch(&router, &contract(), CAL, a, Timestamp(now))
                .await
        }
    });
    settle_async(
        "the first read is out",
        || async { fake.asked().len() },
        |n| *n == 1,
    )
    .await;
    let second = tokio::spawn({
        let (saved, router) = (Arc::clone(&saved), Arc::clone(&router));
        async move {
            saved
                .fetch(&router, &contract(), CAL, b, Timestamp(now))
                .await
        }
    });
    settle_async(
        "the second read is out",
        || async { fake.asked().len() },
        |n| *n == 2,
    )
    .await;
    fake.held_before.send_replace(None);
    let rows = |s: Span| truth(s).iter().map(TickRow::of).collect::<Vec<_>>();
    assert_eq!(first.await.unwrap().unwrap(), rows(a));
    assert_eq!(second.await.unwrap().unwrap(), rows(b));
    assert_eq!(fake.asked(), vec![a, Span::new(a.end, b.end)]);
}

#[tokio::test(start_paused = true)]
async fn a_refused_read_is_not_marked_held() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let now = at(10, 2, 17, 30);
    let fake = Replays::new(now);
    let router = router_of(&fake);
    let span = Span::new(at(10, 2, 9, 30), at(10, 2, 12, 0));
    *fake.refuse_before.lock() = Some(i64::MAX);
    let refused = saved
        .fetch(&router, &contract(), CAL, span, Timestamp(now))
        .await;
    assert!(
        matches!(refused, Err(MarketError::InvalidRequest(_))),
        "{refused:?}"
    );
    assert_eq!(
        saved
            .store()
            .missing(contract().key(), span.start, span.end)
            .unwrap(),
        vec![span]
    );
}

#[tokio::test(start_paused = true)]
async fn a_studied_instrument_fills_its_session_before_a_watched_market_or_a_download() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let fake = Replays::new(at(10, 2, 17, 30));
    let hub = hub(&fake, &saved);
    let es = InstrumentId::new("ESZ6.CME").unwrap();
    assert_eq!(
        hub.keep_recording(std::slice::from_ref(&es)),
        vec![es.clone()]
    );
    settle(
        "the watched market's first request",
        || fake.asked().len(),
        |n| *n > 0,
    )
    .await;
    let _footprint = hub
        .acquire(PumpKey::Footprint(nq(), Timeframe::M1, 1))
        .unwrap();
    settle(
        "the study's first request",
        || fake.asked_for.lock().contains(&nq()),
        |asked| *asked,
    )
    .await;
    let (router, feed) = (Arc::clone(hub.router()), Arc::clone(&fake));
    let download = tokio::spawn(async move {
        router.foreground().idle().await;
        feed.asked_for.lock().iter().filter(|i| **i == nq()).count()
    });
    settled(&hub, &fake).await;
    let asked = fake.asked_for.lock().clone();
    let charted: Vec<usize> = (0..asked.len()).filter(|&k| asked[k] == nq()).collect();
    assert_eq!(
        charted.len(),
        5,
        "the newest half hour, then pieces of six hours: {asked:?}"
    );
    let (first, last) = (charted[0], charted[charted.len() - 1]);
    assert_eq!(
        last - first + 1,
        charted.len(),
        "the watched market asks nothing while the studied session fills: {asked:?}"
    );
    assert_eq!(
        download.await.unwrap(),
        charted.len(),
        "a download gets the line once the studied session is in, not between its requests"
    );
}

#[tokio::test(start_paused = true)]
async fn a_watched_market_fills_behind_the_chart_and_a_studied_one_in_front() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let fake = Replays::new(at(10, 2, 17, 30));
    let hub = hub(&fake, &saved);
    let es = InstrumentId::new("ESZ6.CME").unwrap();
    hub.keep_recording(std::slice::from_ref(&es));
    let _footprint = hub
        .acquire(PumpKey::Footprint(nq(), Timeframe::M1, 1))
        .unwrap();
    settled(&hub, &fake).await;
    let asked = fake.asked_as.lock().clone();
    let by = |who: &InstrumentId| -> Vec<Priority> {
        asked
            .iter()
            .filter(|(i, _)| i == who)
            .map(|(_, p)| *p)
            .collect()
    };
    let (watched, studied) = (by(&es), by(&nq()));
    assert!(!watched.is_empty() && !studied.is_empty(), "{asked:?}");
    assert!(
        watched.iter().all(|p| *p == Priority::Background),
        "{watched:?}"
    );
    assert_eq!(
        studied.first(),
        Some(&Priority::Foreground),
        "the studied market's newest half hour is the study's: {studied:?}"
    );
    assert!(
        studied[1..].iter().all(|p| *p == Priority::Prints),
        "the rest of its session goes behind the studies: {studied:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_chart_with_big_trades_alone_reads_its_prints_in_front_of_the_background() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let now = at(10, 2, 17, 30);
    let fake = Replays::new(now);
    let hub = hub(&fake, &saved);
    hub.set_linger(RECORDING_LINGER);
    let tool = GetBigTrades(Arc::clone(&hub));
    let _chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
    let reading = big_trades(&tool, now - 30 * NANOS_PER_MINUTE, now).await;
    assert!(reading.filling);
    settled(&hub, &fake).await;
    let asked: Vec<Priority> = fake
        .asked_as
        .lock()
        .iter()
        .filter(|(i, _)| *i == nq())
        .map(|(_, p)| *p)
        .collect();
    assert!(!asked.is_empty());
    assert!(
        asked.iter().all(|p| *p != Priority::Background),
        "big trades on screen are a study, so their prints never wait behind a download: {asked:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_charted_market_keeps_its_five_model_sessions_saved_behind_every_study() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let fake = Replays::new(at(10, 2, 10, 0));
    let hub = hub(&fake, &saved);
    let _chart = hub.acquire(PumpKey::Bars(nq(), Timeframe::M5)).unwrap();
    let model = [(9, 25), (9, 28), (9, 29), (9, 30), (10, 1)].map(|(m, d)| session(m, d));
    settle_async(
        "the model's sessions saved",
        || async { pulled_whole(&hub, &model).await },
        |whole| *whole,
    )
    .await;
    let today = session(10, 2).start;
    let asked = fake.asked();
    let ranks = fake.asked_as.lock().clone();
    let older: Vec<Priority> = asked
        .iter()
        .zip(&ranks)
        .filter(|(span, _)| span.end <= today)
        .map(|(_, (_, p))| *p)
        .collect();
    assert!(!older.is_empty());
    assert!(
        older.iter().all(|p| *p == Priority::Background),
        "with no study on screen the older sessions wait behind everything: {older:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_market_the_desk_shows_big_trades_on_keeps_its_model_before_any_chart_opens() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let fake = Replays::new(at(10, 2, 10, 0));
    let hub = hub(&fake, &saved);
    let es = InstrumentId::new("ESZ6.CME").unwrap();
    hub.keep_recording(std::slice::from_ref(&es));
    assert_eq!(hub.keep_models(&[nq()]), vec![nq()]);
    let model = [(9, 25), (9, 28), (9, 29), (9, 30), (10, 1)].map(|(m, d)| session(m, d));
    settle_async(
        "the model's sessions saved",
        || async { pulled_whole(&hub, &model).await },
        |whole| *whole,
    )
    .await;
    assert_eq!(hub.pump_count(), 2, "no chart opened a feed");
    let asked = fake.asked_as.lock().clone();
    let desk: Vec<Priority> = asked
        .iter()
        .filter(|(i, _)| *i == nq())
        .map(|(_, p)| *p)
        .collect();
    assert!(
        desk.iter().all(|p| *p == Priority::Prints),
        "the desk's market goes behind every chart and ahead of the background: {desk:?}"
    );
    let today = session(10, 2).start;
    let spans = fake.asked();
    let model_piece = |k: usize| asked[k].0 == nq() && spans[k].end <= today;
    let first = (0..asked.len()).find(|k| model_piece(*k)).unwrap();
    let last = (0..asked.len()).rfind(|k| model_piece(*k)).unwrap();
    assert!(
        (first..=last).all(model_piece),
        "the watched market waits until the desk's model is in: {asked:?}"
    );

    assert!(hub.keep_models(&[]).is_empty());
    hub.keep_recording(&[]);
    closed_chart(&hub).await;
}

async fn pulled_whole(hub: &MarketHub, sessions: &[Span]) -> bool {
    for s in sessions {
        let mut got = Vec::new();
        let r = hub
            .each_held_print(&nq(), Timestamp(s.start), Timestamp(s.end), |t| {
                got.push(t.clone());
            })
            .await
            .unwrap();
        if !r.gaps.is_empty() || seen(&got) != seen(&truth(*s)) {
            return false;
        }
    }
    true
}

#[tokio::test(start_paused = true)]
async fn the_tape_tells_its_readers_each_time_more_of_its_session_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let fake = Replays::new(at(10, 2, 17, 30));
    let hub = hub(&fake, &saved);
    let (mut updates, _) = hub.bus().subscribe(names::MARKET_TRADES).unwrap();
    let _chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
    settled(&hub, &fake).await;
    let mut held = Vec::new();
    loop {
        match updates.try_recv() {
            Ok(ev) => {
                let u: TradesUpdate = serde_json::from_str(ev.data.get()).unwrap();
                held.extend(u.past_held);
            }
            Err(broadcast::error::TryRecvError::Lagged(_)) => {}
            Err(_) => break,
        }
    }
    held.dedup();
    let asked = fake.asked().len();
    assert!(held.len() > 1, "{held:?}");
    assert!(held.is_sorted(), "{held:?}");
    assert!(
        held.last().is_some_and(|&n| n as usize > asked),
        "a step for each piece of the session read and one for its end: {held:?} after {asked} asks"
    );
}

#[tokio::test(start_paused = true)]
async fn each_older_session_a_reach_completes_is_announced_before_the_reach_ends() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let today = session(10, 2);
    seed(&saved, &[today]);
    let fake = Replays::new(at(10, 2, 17, 30));
    let hub = hub(&fake, &saved);
    let _chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
    settled(&hub, &fake).await;
    let mut filled = hub.prints_filled(&nq()).unwrap();
    filled.mark_unchanged();
    fake.held_before.send_replace(Some(session(10, 1).start));

    let (_, r) = read(&hub, Span::new(session(9, 30).start, today.end)).await;
    assert!(r.filling, "the older sessions are being pulled");
    settle(
        "Thursday announced",
        || filled.has_changed().unwrap_or(false),
        |changed| *changed,
    )
    .await;
    assert!(hub.pulling(&nq()), "Wednesday is still being pulled");
    let (got, r) = read(&hub, session(10, 1)).await;
    assert!(r.gaps.is_empty());
    assert_eq!(seen(&got), seen(&truth(session(10, 1))));
    fake.held_before.send_replace(None);
}

#[tokio::test(start_paused = true)]
async fn scrolling_back_past_the_saved_days_pulls_older_sessions_one_request_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let today = session(10, 2);
    seed(&saved, &[today]);
    let fake = Replays::new(at(10, 2, 17, 30));
    let hub = hub(&fake, &saved);
    let _chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
    settled(&hub, &fake).await;
    assert!(fake.asked().is_empty(), "today is on disk");

    fake.open.send_replace(false);
    let back = Span::new(session(9, 30).start, today.end);
    let (got, r) = read(&hub, back).await;
    assert_eq!(
        r.gaps.spans(),
        &[session(9, 30), session(10, 1)],
        "the sessions before what is saved, never the closed hours between them"
    );
    assert!(r.filling, "the older sessions are being pulled");
    assert_eq!(seen(&got), seen(&truth(today)), "the read did not wait");

    fake.open.send_replace(true);
    let (got, r) = pulled(&hub, &fake, back).await;
    assert!(r.gaps.is_empty());
    assert_eq!(seen(&got), seen(&truth(back)));

    let mut want = Vec::new();
    for d in [session(10, 1), session(9, 30)] {
        let mut end = d.end;
        while end > d.start {
            let start = (end - PULL_SPAN).max(d.start);
            want.push(Span::new(start, end));
            end = start;
        }
    }
    assert_eq!(fake.asked(), want, "each six hours once, newest first");
    assert_eq!(fake.most_in_flight.load(Ordering::SeqCst), 1);

    saved.settle();
    assert_eq!(days(&saved), vec![date(9, 30), date(10, 1), date(10, 2)]);
    let _ = read(&hub, back).await;
    assert_eq!(fake.asked().len(), want.len(), "a second read asks nothing");
}

#[tokio::test(start_paused = true)]
async fn the_pull_stops_where_the_connection_refuses_and_stops_filling() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let today = session(10, 2);
    seed(&saved, &[today]);
    let fake = Replays::new(at(10, 2, 17, 30));
    *fake.refuse_before.lock() = Some(at(10, 1, 12, 0));
    let hub = hub(&fake, &saved);
    let _chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
    settled(&hub, &fake).await;

    let back = Span::new(session(9, 30).start, today.end);
    let (_, r) = pulled(&hub, &fake, back).await;
    assert_eq!(
        r.gaps.spans(),
        &[
            session(9, 30),
            Span::new(session(10, 1).start, at(10, 1, 12, 0))
        ],
        "what the connection refused stays a gap"
    );
    let asked = fake.asked();
    assert_eq!(
        asked.last(),
        Some(&Span::new(at(10, 1, 11, 30), at(10, 1, 12, 0))),
        "the first refusal ends the pull"
    );
    let _ = read(&hub, back).await;
    assert_eq!(
        fake.asked().len(),
        asked.len(),
        "a refused span is not asked again at once"
    );
}

#[tokio::test(start_paused = true)]
async fn a_span_the_connection_refused_is_asked_again_after_a_wait_and_fills() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let today = session(10, 2);
    let (lost, back_at) = (at(10, 2, 11, 59), at(10, 2, 12, 0));
    seed(
        &saved,
        &[Span::new(today.start, lost), Span::new(back_at, today.end)],
    );
    let fake = Replays::new(at(10, 2, 17, 30));
    *fake.refuse_before.lock() = Some(today.end);
    let hub = hub(&fake, &saved);
    let _chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
    settled(&hub, &fake).await;

    let (_, r) = pulled(&hub, &fake, today).await;
    assert_eq!(
        r.gaps.spans(),
        &[Span::new(lost, back_at)],
        "a minute missing"
    );
    let refused = fake.asked().len();
    assert!(refused > 0, "the minute was asked for");

    *fake.refuse_before.lock() = None;
    tokio::time::sleep(REFUSED_AGAIN / 2).await;
    let (_, r) = pulled(&hub, &fake, today).await;
    assert_eq!(r.gaps.spans(), &[Span::new(lost, back_at)]);
    assert_eq!(fake.asked().len(), refused, "not before the wait is over");

    tokio::time::sleep(REFUSED_AGAIN / 2).await;
    let (_, again) = read(&hub, today).await;
    assert!(
        again.filling,
        "a read after the wait asks the connection again"
    );
    let (got, r) = pulled(&hub, &fake, today).await;
    assert!(r.gaps.is_empty(), "{:?}", r.gaps.spans());
    assert_eq!(
        seen(&got),
        seen(&truth(today)),
        "every print of the day once"
    );
    assert_eq!(fake.asked().len(), refused + 1);
}

struct Footprints {
    rx: broadcast::Receiver<Arc<tessera_host::BusEvent>>,
    closed: std::collections::BTreeMap<(Timeframe, i64), CompactFootprint>,
}

impl Footprints {
    fn of(hub: &MarketHub) -> Self {
        let (rx, _) = hub.bus().subscribe(names::MARKET_FOOTPRINT).unwrap();
        Self {
            rx,
            closed: std::collections::BTreeMap::new(),
        }
    }

    fn take(&mut self) {
        while let Ok(e) = self.rx.try_recv() {
            let u: FootprintUpdate = serde_json::from_str(e.data.get()).unwrap();
            if u.closed {
                self.closed.insert((u.tf, u.bar.t.0), u.bar);
            }
        }
    }

    fn volume(&self, tf: Timeframe, open: i64) -> Option<(Qty, Qty)> {
        self.closed.get(&(tf, open)).map(|b| (b.volume, b.delta))
    }
}

fn volume_of(span: Span) -> Option<(Qty, Qty)> {
    let prints = truth(span);
    (!prints.is_empty()).then(|| {
        prints.iter().fold((Qty::ZERO, Qty::ZERO), |(v, d), t| {
            let signed = match t.aggressor {
                Aggressor::Buy => t.size,
                _ => Qty::ZERO - t.size,
            };
            (v + t.size, d + signed)
        })
    })
}

async fn live_from(fake: &Replays, from: i64, to: i64) {
    for t in (from..=to).step_by(EVERY as usize) {
        *fake.now.lock() = Timestamp(t);
        fake.send(print(t, AggressorSource::Exchange));
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

const CASH_OPEN: (u32, u32) = (9, 30);
const DROPPED_AFTER: (u32, u32) = (9, 31);
const BACK_AT: (u32, u32) = (9, 48);
const NOW: (u32, u32) = (9, 50);

struct Dropped {
    hub: Arc<MarketHub>,
    fake: Arc<Replays>,
    footprints: Footprints,
    held_through: i64,
    asked_before: usize,
    minutes_before: usize,
    _saved: Arc<SavedTrades>,
    _dir: tempfile::TempDir,
    _feeds: Vec<tessera_market::hub::MarketPumpGuard>,
    _writes: Option<HeldWrites>,
}

enum Writes {
    Land,
    Held,
}

async fn flow_read(hub: &MarketHub, from: i64, to: i64) -> (Vec<Span>, bool) {
    let read = || async {
        let r = hub
            .each_flow(&nq(), Timestamp(from), Timestamp(to), Timestamp(to), |_| {})
            .await
            .unwrap();
        (r.gaps.spans().to_vec(), r.filling)
    };
    settle_async("the order-flow read", read, |(_, filling)| !filling).await
}

async fn dropped_at_the_cash_open(
    writes: Writes,
    before_back: impl FnOnce(&Replays, &SavedTrades),
) -> Dropped {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let cash_open = at(10, 2, CASH_OPEN.0, CASH_OPEN.1);
    let fake = Replays::new(cash_open);
    fake.serve_minutes();
    let hub = hub(&fake, &saved);
    let footprints = Footprints::of(&hub);
    let held = match writes {
        Writes::Land => None,
        Writes::Held => Some(saved.hold_writes()),
    };
    let feeds = vec![
        hub.acquire(PumpKey::Trades(nq())).unwrap(),
        hub.acquire(PumpKey::Footprint(nq(), Timeframe::M1, 1))
            .unwrap(),
        hub.acquire(PumpKey::Footprint(nq(), Timeframe::M5, 1))
            .unwrap(),
    ];
    tokio::time::sleep(Duration::from_millis(10)).await;

    let held_through = at(10, 2, DROPPED_AFTER.0, DROPPED_AFTER.1) + 30 * NANOS_PER_SEC;
    live_from(&fake, cash_open, held_through).await;
    settled(&hub, &fake).await;
    flow_read(&hub, session(10, 2).start, held_through).await;
    let asked_before = fake.asked().len();
    let minutes_before = fake.asked_minutes.lock().len();

    fake.drop_live();
    before_back(&fake, &saved);
    tokio::time::sleep(Duration::from_millis(100)).await;
    live_from(
        &fake,
        at(10, 2, BACK_AT.0, BACK_AT.1),
        at(10, 2, NOW.0, NOW.1),
    )
    .await;
    Dropped {
        hub,
        fake,
        footprints,
        held_through,
        asked_before,
        minutes_before,
        _saved: saved,
        _dir: dir,
        _feeds: feeds,
        _writes: held,
    }
}

#[tokio::test(start_paused = true)]
async fn a_reconnect_fills_the_footprints_of_its_gap_and_asks_only_what_was_missed() {
    let Dropped {
        hub,
        fake,
        mut footprints,
        held_through,
        asked_before,
        minutes_before,
        _feeds: _recording,
        ..
    } = dropped_at_the_cash_open(Writes::Land, |_, _| {}).await;
    settled(&hub, &fake).await;
    let cash_open = at(10, 2, CASH_OPEN.0, CASH_OPEN.1);
    let back = at(10, 2, BACK_AT.0, BACK_AT.1);
    let now = at(10, 2, NOW.0, NOW.1);

    let minute = NANOS_PER_MINUTE;
    let hole: Vec<i64> = (at(10, 2, DROPPED_AFTER.0, DROPPED_AFTER.1)..back)
        .step_by(minute as usize)
        .collect();
    let fives: Vec<i64> = (cash_open..back).step_by(5 * minute as usize).collect();
    let missing = settle(
        "the gap's footprints",
        || {
            footprints.take();
            let wrong = |tf: Timeframe, opens: &[i64], width: i64| -> Vec<i64> {
                opens
                    .iter()
                    .copied()
                    .filter(|t| footprints.volume(tf, *t) != volume_of(Span::new(*t, t + width)))
                    .collect()
            };
            (
                wrong(Timeframe::M1, &hole, minute),
                wrong(Timeframe::M5, &fives, 5 * minute),
            )
        },
        |(one, five)| one.is_empty() && five.is_empty(),
    )
    .await;
    assert_eq!(
        missing,
        (Vec::new(), Vec::new()),
        "every 1m and 5m bar of the gap carries its prints"
    );
    assert_eq!(
        flow_read(&hub, cash_open, now).await,
        (Vec::new(), false),
        "footprint, CVD and VP history read the gap whole"
    );

    assert_eq!(
        fake.asked()[asked_before..],
        [Span::new(held_through + 1, back)],
        "the hole is replayed once, from the last print held to the first after the reconnect"
    );
    assert_eq!(
        fake.asked_minutes.lock().len(),
        minutes_before,
        "its prints serve every study, so no minutes are asked for the same span"
    );
}

#[tokio::test(start_paused = true)]
async fn a_read_while_a_reconnect_hole_replays_asks_no_minutes_for_it() {
    let back = at(10, 2, BACK_AT.0, BACK_AT.1);
    let Dropped {
        hub,
        fake,
        minutes_before,
        _feeds: _recording,
        ..
    } = dropped_at_the_cash_open(Writes::Land, |fake, _| {
        fake.held_before.send_replace(Some(back));
    })
    .await;
    let (cash_open, now) = (at(10, 2, CASH_OPEN.0, CASH_OPEN.1), at(10, 2, NOW.0, NOW.1));
    let read = hub
        .each_flow(
            &nq(),
            Timestamp(cash_open),
            Timestamp(now),
            Timestamp(now),
            |_| {},
        )
        .await
        .unwrap();
    assert!(read.filling, "the hole is still being replayed");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        fake.asked_minutes.lock().len(),
        minutes_before,
        "the replay owes the hole its prints, so no minutes are asked for it"
    );
    fake.held_before.send_replace(None);
    assert_eq!(flow_read(&hub, cash_open, now).await, (Vec::new(), false));
    assert_eq!(fake.asked_minutes.lock().len(), minutes_before);
}

#[tokio::test(start_paused = true)]
async fn a_gap_the_replay_refuses_after_a_reconnect_reads_as_a_gap_and_is_not_asked_again() {
    let back = at(10, 2, BACK_AT.0, BACK_AT.1);
    let Dropped {
        hub,
        fake,
        held_through,
        asked_before,
        _feeds: _recording,
        ..
    } = dropped_at_the_cash_open(Writes::Land, |fake, _| {
        *fake.refuse_before.lock() = Some(back)
    })
    .await;
    let (cash_open, now) = (at(10, 2, CASH_OPEN.0, CASH_OPEN.1), at(10, 2, NOW.0, NOW.1));
    let refused = (vec![Span::new(held_through + 1, back)], false);
    assert_eq!(
        flow_read(&hub, cash_open, now).await,
        refused,
        "the hole stays a gap, so the chart can say so"
    );
    let asked = fake.asked().len();
    assert!(
        asked > asked_before,
        "the hole was asked for before it was called a gap"
    );
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(flow_read(&hub, cash_open, now).await, refused);
    }
    assert_eq!(
        fake.asked().len(),
        asked,
        "a refused hole is not asked again at once"
    );
}

#[tokio::test(start_paused = true)]
async fn a_refused_reconnect_hole_is_the_only_gap_while_the_recording_is_still_being_written() {
    let back = at(10, 2, BACK_AT.0, BACK_AT.1);
    let Dropped {
        hub,
        fake,
        held_through,
        asked_before,
        minutes_before,
        _saved: saved,
        _feeds: _recording,
        _writes: _disk_busy,
        ..
    } = dropped_at_the_cash_open(Writes::Held, |fake, _| {
        *fake.refuse_before.lock() = Some(back);
    })
    .await;
    let (cash_open, now) = (at(10, 2, CASH_OPEN.0, CASH_OPEN.1), at(10, 2, NOW.0, NOW.1));
    assert_eq!(
        saved
            .store()
            .covered(contract().key(), cash_open, held_through + 1)
            .unwrap(),
        Vec::new(),
        "nothing recorded before the drop has reached the disk"
    );
    let hole = Span::new(held_through + 1, back);
    assert_eq!(
        flow_read(&hub, cash_open, now).await,
        (vec![hole], false),
        "the prints held in memory are no gap, only the refused hole is"
    );
    assert!(
        fake.asked()[asked_before..].iter().all(|s| *s == hole),
        "nothing the hub holds is asked again"
    );
    assert!(
        fake.asked_minutes.lock()[minutes_before..]
            .iter()
            .all(|m| m.start >= hole.start),
        "nor are its minutes"
    );
}

fn save_minutes_of(saved: &SavedTrades, span: Span) {
    let minutes = tessera_core::profile_minute::ProfileMinute::of_trades(&truth(span));
    saved
        .store()
        .write_minutes(contract().key(), date(10, 2), &minutes, span)
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn minutes_saved_over_a_reconnect_hole_give_way_to_the_prints_replayed_for_it() {
    let hole = Span::new(
        at(10, 2, DROPPED_AFTER.0, DROPPED_AFTER.1 + 1),
        at(10, 2, BACK_AT.0, BACK_AT.1),
    );
    let Dropped {
        hub,
        fake,
        _feeds: _recording,
        ..
    } = dropped_at_the_cash_open(Writes::Land, |_, saved| save_minutes_of(saved, hole)).await;
    settled(&hub, &fake).await;
    let now = Timestamp(at(10, 2, NOW.0, NOW.1));

    let minute = NANOS_PER_MINUTE;
    let opens: Vec<Timestamp> = (hole.start..hole.end)
        .step_by(minute as usize)
        .map(Timestamp)
        .collect();
    let (hub_ref, opens_ref) = (&hub, &opens);
    let read = settle_async(
        "the hole's bar flows",
        || async move {
            hub_ref
                .bar_flows(&nq(), Timeframe::M1, opens_ref, true, u64::MAX, now)
                .await
        },
        |r| r.as_ref().is_ok_and(|r| !r.filling),
    )
    .await
    .unwrap();
    assert_eq!(read.bars.len(), 16, "9:32 to 9:47");
    for (open, bar) in opens.iter().zip(&read.bars) {
        let bar = bar.as_ref().expect("the bar's flow is known");
        let (volume, delta) = volume_of(Span::new(open.0, open.0 + minute)).unwrap();
        assert_eq!(
            (bar.sides.volume, bar.sides.delta),
            (volume.to_f64(), delta.to_f64()),
            "the bar at {open:?} carries its prints"
        );
        assert!(
            bar.sides.delta_high.is_finite() && bar.sides.delta_low.is_finite(),
            "the bar at {open:?} is built from its prints, so its CVD candle has a body and wicks"
        );
    }

    let mut minutes_read = 0;
    hub.each_flow(
        &nq(),
        Timestamp(hole.start),
        Timestamp(hole.end),
        now,
        |p| {
            minutes_read += usize::from(matches!(p, FlowPiece::Minute(_)));
        },
    )
    .await
    .unwrap();
    assert_eq!(
        minutes_read,
        opens.len(),
        "volume profiles still read the saved minutes"
    );
}

#[tokio::test(start_paused = true)]
async fn a_pull_that_meets_a_dropped_connection_waits_for_it_and_fills_every_gap() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let today = session(10, 2);
    seed(&saved, &[today]);
    let fake = Replays::new(at(10, 2, 17, 30));
    let hub = hub(&fake, &saved);
    let _chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
    settled(&hub, &fake).await;

    fake.serving.send_replace(false);
    let back = Span::new(session(10, 1).start, today.end);
    let (_, down) = read(&hub, back).await;
    assert!(
        down.filling,
        "a gap the connection may yet fill keeps the desk asking"
    );
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let (_, r) = read(&hub, back).await;
        assert!(r.filling, "a logged-out connection refuses nothing");
    }

    fake.serving.send_replace(true);
    let (got, r) = pulled(&hub, &fake, back).await;
    assert!(r.gaps.is_empty(), "{:?}", r.gaps.spans());
    assert_eq!(
        got.iter().map(|t| t.ts).collect::<Vec<_>>(),
        truth(back).iter().map(|t| t.ts).collect::<Vec<_>>(),
        "every print of both sessions once"
    );
}

#[tokio::test(start_paused = true)]
async fn a_day_on_screen_outlives_the_prune_until_its_chart_closes() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let sessions = [(9, 28), (9, 29), (9, 30), (10, 1), (10, 2)].map(|(m, d)| session(m, d));
    seed(&saved, &sessions);
    saved.set_keep(2);

    let fake = Replays::new(at(10, 2, 17, 30));
    let hub = hub(&fake, &saved);
    let chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
    settled(&hub, &fake).await;
    let (got, r) = read(&hub, sessions[1]).await;
    assert_eq!(seen(&got), seen(&truth(sessions[1])));
    assert!(r.gaps.is_empty());

    assert_eq!(
        saved.prune(&contract()).unwrap(),
        vec![date(9, 28), date(9, 30)]
    );
    assert_eq!(days(&saved), vec![date(9, 29), date(10, 1), date(10, 2)]);

    drop(chart);
    closed_chart(&hub).await;
    assert_eq!(saved.prune(&contract()).unwrap(), vec![date(9, 29)]);
    assert_eq!(
        days(&saved),
        vec![date(10, 1), date(10, 2)],
        "the current session and the one before stay"
    );
    assert!(fake.asked().is_empty());
}

#[tokio::test(start_paused = true)]
async fn the_live_tape_never_waits_for_the_disk() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let fake = Replays::new(at(10, 2, 14, 42));
    fake.open.send_replace(false);
    let hub = hub(&fake, &saved);
    let chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;

    let held = saved.hold_writes();
    let first = at(10, 2, 14, 42) + 31 * NANOS_PER_SEC;
    let mut pushed = 0;
    for second in 0..40 {
        for k in 0..25 {
            let t = first + second * NANOS_PER_SEC + k * 1_000_000;
            fake.send(print(t, AggressorSource::Exchange));
            pushed += 1;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    let h = hub.history(&nq(), None, None, Some(pushed)).await.unwrap();
    assert_eq!(h.trades.len(), pushed, "the tape took every print");
    assert!(
        saved
            .store()
            .read(contract().key(), first, i64::MAX)
            .unwrap()
            .is_empty(),
        "while the writer was held, the tape wrote nothing itself"
    );
    drop(held);
    drop(chart);
    closed_chart(&hub).await;
    saved.settle();
    let got = saved
        .store()
        .read(contract().key(), first, i64::MAX)
        .unwrap();
    assert_eq!(
        got.len(),
        pushed,
        "and once the disk was free, all of them were"
    );
}

async fn big_trades(tool: &GetBigTrades, from: i64, to: i64) -> BigTradesOutput {
    tool.call(
        &ToolCtx::new(Origin::User, Timestamp(to)),
        GetBigTradesInput {
            instrument: "NQZ6.CME".into(),
            from: Some(Timestamp(from)),
            to: Some(Timestamp(to)),
            tiers: None,
            min_size: None,
            max_size: None,
            join_orders: None,
            reach_limit: None,
            limit: None,
            days_to_load: None,
        },
    )
    .await
    .unwrap()
}

#[tokio::test(start_paused = true)]
async fn on_a_fresh_install_the_first_chart_scores_big_trades_against_five_pulled_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let now = at(10, 4, 18, 30);
    let fake = Replays::new(now);
    let hub = hub(&fake, &saved);
    let tool = GetBigTrades(Arc::clone(&hub));
    let ask = |at: i64| big_trades(&tool, now - 30 * NANOS_PER_MINUTE, at);
    let today = session(10, 5);
    let trailing = [(9, 28), (9, 29), (9, 30), (10, 1), (10, 2)].map(|(m, d)| session(m, d));
    fake.open.send_replace(false);
    fake.held_before.send_replace(Some(today.start));
    let _chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
    ask(now).await;
    tokio::time::sleep(FILL_WAIT + Duration::from_secs(1)).await;
    fake.open.send_replace(true);
    settled(&hub, &fake).await;

    let big = now + NANOS_PER_SEC;
    fake.send(Trade {
        size: Qty::from(60),
        aggressor: Aggressor::Buy,
        aggressor_source: AggressorSource::Exchange,
        ..print(big, AggressorSource::Exchange)
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    let later = now + 2 * NANOS_PER_SEC;
    let pulling = ask(later).await;
    assert_eq!(
        (pulling.filling, pulling.gaps.as_slice()),
        (true, &[][..]),
        "while the sessions are pulled the prints are whole and the answer says ask again"
    );
    assert!(
        pulling.rule.model_sessions < 5,
        "the scores rest on less until they land"
    );
    assert_eq!(
        hub.trades_snapshot(&nq()).await.unwrap().big_trades,
        None,
        "the live stream holds a big trade until it can score it"
    );

    fake.held_before.send_replace(None);
    let whole_on_disk = |s: &Span| {
        saved
            .store()
            .missing(contract().key(), s.start, s.end)
            .unwrap()
            .iter()
            .all(|h| !CAL.is_open(Timestamp(h.start)))
    };
    settle(
        "the model's five trailing sessions pulled and saved",
        || {
            let whole: Vec<bool> = trailing.iter().map(whole_on_disk).collect();
            (whole, fake.asked().len())
        },
        |(whole, _)| whole.iter().all(|w| *w),
    )
    .await;
    let scored = ask(later).await;
    let found: Vec<(Timestamp, Qty, Option<BigTradeTier>)> = scored
        .trades
        .iter()
        .map(|t| (t.t, t.size, t.tier))
        .collect();
    assert_eq!(
        found,
        vec![(Timestamp(big), Qty::from(60), Some(BigTradeTier::High))],
        "the 60 lot alone is big, and High: no event of the five sessions cleared the floors, so the cuts start at the floor"
    );
    assert_eq!(
        (scored.filling, scored.rule.model_sessions),
        (false, 5),
        "with no wait for a cache to lapse, the model read five whole sessions"
    );
    tokio::time::sleep(Duration::from_secs(6)).await;
    let live = hub.trades_snapshot(&nq()).await.unwrap().big_trades;
    assert_eq!(
        live.unwrap_or_default()
            .iter()
            .map(|t| (t.t, t.tier))
            .collect::<Vec<_>>(),
        vec![(Timestamp(big), Some(BigTradeTier::High))],
        "the live stream sends it once scored, as High"
    );

    assert_eq!(
        fake.most_in_flight.load(Ordering::SeqCst),
        1,
        "the session read and the model's pull never asked at once"
    );
    let strays: Vec<Span> = fake
        .asked()
        .into_iter()
        .filter(|a| {
            !trailing
                .iter()
                .chain([&today])
                .any(|s| s.start <= a.start && a.end <= s.end)
        })
        .collect();
    assert_eq!(
        strays,
        Vec::<Span>::new(),
        "asked only today's session and the five the model reads"
    );
}

#[tokio::test(start_paused = true)]
async fn the_models_pull_shares_the_line_with_todays_read_and_asks_no_span_twice() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let now = at(10, 2, 12, 0);
    let fake = Replays::new(now);
    let hub = hub(&fake, &saved);
    let tool = GetBigTrades(Arc::clone(&hub));
    let today = session(10, 2);
    let trailing = [(9, 25), (9, 28), (9, 29), (9, 30), (10, 1)].map(|(m, d)| session(m, d));
    let _footprint = hub
        .acquire(PumpKey::Footprint(nq(), Timeframe::M1, 1))
        .unwrap();
    settle("today's read under way", || fake.asked().len(), |n| *n > 0).await;
    big_trades(&tool, now - 30 * NANOS_PER_MINUTE, now).await;
    let whole_on_disk = |s: &Span| {
        saved
            .store()
            .missing(contract().key(), s.start, s.end)
            .unwrap()
            .iter()
            .all(|h| !CAL.is_open(Timestamp(h.start)))
    };
    settle(
        "the model's five trailing sessions pulled and saved",
        || {
            let whole: Vec<bool> = trailing.iter().map(whole_on_disk).collect();
            (whole, fake.asked().len())
        },
        |(whole, _)| whole.iter().all(|w| *w),
    )
    .await;
    settled(&hub, &fake).await;

    let asked = fake.asked();
    let todays = |a: &Span| today.start <= a.start && a.end <= today.end;
    let last_of_today = asked.iter().rposition(todays).unwrap();
    let first_older = asked.iter().position(|a| a.end <= today.start).unwrap();
    assert!(
        first_older < last_of_today,
        "the model's pull began before today's read ended: {asked:?}"
    );
    let mut sorted = asked.clone();
    sorted.sort_by_key(|a| a.start);
    assert!(
        sorted.windows(2).all(|w| w[0].end <= w[1].start),
        "no span asked twice: {sorted:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn todays_auto_firms_up_once_its_five_sessions_are_in_while_older_days_still_pull() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let now = at(10, 4, 18, 30);
    let fake = Replays::new(now);
    let hub = hub(&fake, &saved);
    let tool = GetBigTrades(Arc::clone(&hub));
    let trailing = [(9, 28), (9, 29), (9, 30), (10, 1), (10, 2)].map(|(m, d)| session(m, d));
    fake.held_before.send_replace(Some(trailing[0].start));
    let _chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
    let friday = session(10, 2);
    big_trades(&tool, friday.start, friday.end).await;
    let today = || big_trades(&tool, now - 30 * NANOS_PER_MINUTE, now);
    assert!(
        today().await.filling,
        "the trailing sessions are still to come"
    );

    let whole_on_disk = |s: &Span| {
        saved
            .store()
            .missing(contract().key(), s.start, s.end)
            .unwrap()
            .iter()
            .all(|h| !CAL.is_open(Timestamp(h.start)))
    };
    settle(
        "today's five trailing sessions pulled and saved",
        || trailing.iter().map(whole_on_disk).collect::<Vec<_>>(),
        |whole| whole.iter().all(|w| *w),
    )
    .await;
    let firm = settle_async(
        "today's Auto answer",
        || async {
            let a = today().await;
            (a.filling, a.rule.model_sessions)
        },
        |(filling, sessions)| !*filling && *sessions == 5,
    )
    .await;
    assert_eq!(firm, (false, 5));
    assert!(
        !whole_on_disk(&session(9, 25)),
        "the older day's session is still being pulled"
    );
}

#[tokio::test(start_paused = true)]
async fn auto_cuts_never_take_todays_prints_while_the_trailing_sessions_are_missing() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let now = at(10, 5, 12, 0);
    let fake = Replays::new(now);
    let hub = hub(&fake, &saved);
    let tool = GetBigTrades(Arc::clone(&hub));
    fake.held_before.send_replace(Some(session(10, 5).start));
    let _chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
    settled(&hub, &fake).await;
    let held_today = read(&hub, Span::new(session(10, 5).start, now)).await.0;
    assert!(
        held_today.len() > 4000,
        "the recording holds today's eighteen hours of prints"
    );

    let burst = now + NANOS_PER_SEC;
    fake.send(Trade {
        size: Qty::from(60),
        aggressor: Aggressor::Buy,
        aggressor_source: AggressorSource::Exchange,
        ..print(burst, AggressorSource::Exchange)
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    let out = big_trades(&tool, now - 30 * NANOS_PER_MINUTE, now + 2 * NANOS_PER_SEC).await;
    assert_eq!(
        out.rule.cuts, None,
        "with none of the five trailing sessions held the model is still sizing; today's prints never size it"
    );
    assert_eq!((out.rule.model_sessions, out.rule.model_orders), (0, 0));
    assert_eq!(
        (out.trades.len(), out.count),
        (0, 0),
        "Auto shows nothing while the model is still sizing, the 60 lot over the floors included"
    );
    assert!(out.filling, "the trailing sessions are still being pulled");
}

#[tokio::test(start_paused = true)]
async fn the_next_day_auto_is_final_once_yesterdays_tail_lands_while_older_days_still_pull() {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let now = at(10, 2, 14, 42);
    let yesterday = session(10, 1);
    let closed_at = at(10, 1, 14, 42);
    let older = [(9, 25), (9, 28), (9, 29), (9, 30)].map(|(m, d)| session(m, d));
    seed(&saved, &older);
    seed(&saved, &[Span::new(yesterday.start, closed_at)]);
    let fake = Replays::new(now);
    let hub = hub(&fake, &saved);
    let tool = GetBigTrades(Arc::clone(&hub));
    let _chart = hub.acquire(PumpKey::Trades(nq())).unwrap();
    settled(&hub, &fake).await;
    let today = || big_trades(&tool, now - 30 * NANOS_PER_MINUTE, now);
    assert!(
        today().await.tiers_filling,
        "yesterday's tail is still to come"
    );

    settle(
        "yesterday's tail pulled and saved",
        || {
            saved
                .store()
                .missing(contract().key(), yesterday.start, yesterday.end)
                .unwrap()
                .iter()
                .all(|h| !CAL.is_open(Timestamp(h.start)))
        },
        |whole| *whole,
    )
    .await;
    fake.held_before.send_replace(Some(older[0].start));
    let before = session(9, 24);
    big_trades(&tool, before.start, before.end).await;
    let firm = settle_async(
        "today's Auto tiers",
        || async {
            let a = today().await;
            (a.tiers_filling, a.rule.model_sessions)
        },
        |(filling, _)| !*filling,
    )
    .await;
    assert_eq!(firm, (false, 5));
    assert!(
        hub.pulling(&nq()),
        "the older day is still held back, so the pull runs on"
    );
}

async fn todays_read_beside_an_auto_size(minutes_today: bool) -> (Vec<Span>, Span, [Span; 5]) {
    let dir = tempfile::tempdir().unwrap();
    let saved = saved_in(&dir);
    let now = at(10, 2, 12, 0);
    let fake = Replays::new(now);
    fake.serve_minutes();
    let today = session(10, 2);
    if !minutes_today {
        *fake.minutes_refused_after.lock() = Some(today.start);
    }
    let hub = hub(&fake, &saved);
    let trailing = [(9, 25), (9, 28), (9, 29), (9, 30), (10, 1)].map(|(m, d)| session(m, d));
    let _footprint = hub
        .acquire(PumpKey::Footprint(nq(), Timeframe::M1, 1))
        .unwrap();
    fake.send(print(now - NANOS_PER_SEC, AggressorSource::Exchange));
    settle("today's read under way", || fake.asked().len(), |n| *n > 0).await;
    hub.each_flow(
        &nq(),
        Timestamp(today.start),
        Timestamp(now),
        Timestamp(now),
        |_| {},
    )
    .await
    .unwrap();
    let sized = || async {
        big_trade_threshold(&hub, &nq(), Timestamp(now))
            .await
            .unwrap()
    };
    sized().await;
    let whole_on_disk = |s: &Span| {
        saved
            .store()
            .missing(contract().key(), s.start, s.end)
            .unwrap()
            .iter()
            .all(|h| !CAL.is_open(Timestamp(h.start)))
    };
    settle(
        "the model's five trailing sessions pulled and saved",
        || trailing.iter().map(whole_on_disk).collect::<Vec<_>>(),
        |whole| whole.iter().all(|w| *w),
    )
    .await;
    settled(&hub, &fake).await;
    assert!(!sized().await.filling, "the Auto size is whole");
    assert!(
        whole_on_disk(&Span::new(today.start, now - NANOS_PER_SEC)),
        "today's read finished too"
    );
    (fake.asked(), today, trailing)
}

async fn todays_older_asks_before_the_model_ends(minutes_today: bool) -> (usize, usize, Vec<Span>) {
    let (asked, today, trailing) = todays_read_beside_an_auto_size(minutes_today).await;
    let newest_half_hour = at(10, 2, 12, 0) - 30 * NANOS_PER_MINUTE;
    let older_today = |a: &&Span| today.start <= a.start && a.end <= newest_half_hour;
    let models = |a: &Span| {
        trailing
            .iter()
            .any(|s| s.start <= a.start && a.end <= s.end)
    };
    let last_of_the_model = asked.iter().rposition(models).unwrap();
    let before = asked[..last_of_the_model]
        .iter()
        .filter(older_today)
        .count();
    let all = asked.iter().filter(older_today).count();
    (before, all, asked)
}

#[tokio::test(start_paused = true)]
async fn todays_older_prints_wait_behind_the_models_sessions_while_an_auto_size_waits_on_them() {
    let (before, all, asked) = todays_older_asks_before_the_model_ends(true).await;
    assert!(
        all >= 2,
        "today's read asks its older prints in pieces: {asked:?}"
    );
    assert!(
        before <= 1,
        "past the piece already asked, today's older prints wait until every session the Auto size reads is asked: {asked:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn todays_older_prints_go_first_when_the_studies_read_today_from_prints() {
    let (before, all, asked) = todays_older_asks_before_the_model_ends(false).await;
    assert!(
        before == all && all >= 2,
        "with today's minutes refused the footprint reads today from prints, so today's read finishes before the model's pull: {asked:?}"
    );
}
