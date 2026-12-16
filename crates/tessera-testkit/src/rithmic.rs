use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use tessera_broker::BrokerProvider;
use tessera_core::accounts::Environment;
use tessera_core::capabilities::MarketCapabilities;
use tessera_core::health::{ConnectionPhase, HealthStatus, ProviderHealth, ProviderKind};
use tessera_core::instrument::{AssetClass, ContractSpec, Instrument};
use tessera_core::market::{AggressorSource, DataSource, Quote, Trade};
use tessera_core::profile_minute::ProfileMinute;
use tessera_core::{InstrumentId, SharedClock, Timeframe};
use tessera_market::mock::DEFAULT_SEED;
use tessera_market::provider::HistoryUse;
use tessera_market::{
    BarSeries, BarsRequest, LiveBar, MarketDataProvider, MarketError, MarketStream, MockConfig,
    MockMarket, TradesRequest,
};
use tessera_rithmic::directory::{DirectoryError, Gateway};
use tessera_rithmic::{OpenError, RithmicLogin, RithmicOptions};
use tessera_runtime::connectors::{ConnectError, Connector, RithmicFactory};

use crate::firm::{FirmBroker, FirmLogin, Link};
use crate::line::Line;

pub const SYSTEM: &str = "Tessera Test";
pub const GOOD_PASSWORD: &str = "demo";
pub const LATENCY_MS: f64 = 18.0;
pub const REFUSAL: &str = "permission denied (code 13)";
pub const REPLAY_PAUSE: Duration = Duration::from_millis(40);
pub const CONNECTION_ID: &str = "rithmic-tessera-test";
pub const GATEWAYS: [(&str, &str); 2] = [
    ("Chicago Area", "wss://chicago.tessera-test.invalid:443"),
    ("Europe", "wss://europe.tessera-test.invalid:443"),
];
const DIRECTORY: &str = "wss://directory.tessera-test.invalid:443";

pub fn account_name(user: &str) -> String {
    format!("SIM-{}", user.to_ascii_uppercase())
}

pub const TICK_ROW_BYTES: u64 = 64;
pub const BAR_ROW_BYTES: u64 = 96;
pub const LIVE_TICK_WIRE_BYTES: u64 = 175;
pub const LIVE_MINUTE_WIRE_BYTES: u64 = 150;
pub const LIVE_MINUTE_ROW_WIRE_BYTES: u64 = 41;

pub fn minutes_on_the_wire(minutes: &[ProfileMinute]) -> u64 {
    minutes
        .iter()
        .map(|m| LIVE_MINUTE_WIRE_BYTES + LIVE_MINUTE_ROW_WIRE_BYTES * m.rows.len() as u64)
        .sum()
}

pub fn prints_on_the_wire(minutes: &[ProfileMinute]) -> usize {
    usize::try_from(minutes_on_the_wire(minutes).div_ceil(LIVE_TICK_WIRE_BYTES))
        .unwrap_or(usize::MAX)
}

type Asked = (InstrumentId, i64, i64);
type AskedBars = (InstrumentId, Timeframe, i64, i64);

#[derive(Clone, Debug, Default)]
pub struct ReplayLog {
    ticks: Arc<Mutex<Vec<Asked>>>,
    bars: Arc<Mutex<Vec<AskedBars>>>,
    minutes: Arc<Mutex<Vec<Asked>>>,
}

impl ReplayLog {
    pub fn asked(&self) -> Vec<Asked> {
        self.ticks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn asked_bars(&self) -> Vec<AskedBars> {
        self.bars
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn asked_minutes(&self) -> Vec<Asked> {
        self.minutes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn requests(&self) -> usize {
        self.asked().len() + self.asked_bars().len() + self.asked_minutes().len()
    }

    fn push(&self, req: &TradesRequest) {
        Self::log(&self.ticks, req);
    }

    fn push_minutes(&self, req: &TradesRequest) {
        Self::log(&self.minutes, req);
    }

    fn log(into: &Mutex<Vec<Asked>>, req: &TradesRequest) {
        into.lock().unwrap_or_else(PoisonError::into_inner).push((
            req.instrument.clone(),
            req.from.map_or(i64::MIN, |t| t.0),
            req.to.map_or(i64::MAX, |t| t.0),
        ));
    }

    fn push_bars(&self, req: &BarsRequest) {
        self.bars
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((
                req.instrument.clone(),
                req.tf,
                req.from.map_or(i64::MIN, |t| t.0),
                req.to.map_or(i64::MAX, |t| t.0),
            ));
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MinutesInProgress {
    #[default]
    Served,
    Silent,
    Refused,
}

pub const MINUTES_REFUSED: &str =
    "Rithmic refused the volume-profile replay: no data for this trade date (code 7)";

#[derive(Clone, Debug)]
pub struct Serves {
    pub seed: u64,
    pub intraday_sessions: usize,
    pub replay_pause: Duration,
    pub replays: ReplayLog,
    pub refuses_replays: bool,
    pub prints_per_second: Option<NonZeroU32>,
    pub profile_minutes: bool,
    pub minutes_in_progress: MinutesInProgress,
    pub reply_stop: Option<NonZeroU32>,
}

impl Default for Serves {
    fn default() -> Self {
        Self {
            seed: DEFAULT_SEED,
            intraday_sessions: 20,
            replay_pause: REPLAY_PAUSE,
            replays: ReplayLog::default(),
            refuses_replays: false,
            prints_per_second: None,
            profile_minutes: true,
            minutes_in_progress: MinutesInProgress::Served,
            reply_stop: None,
        }
    }
}

pub fn factory(clock: SharedClock) -> Option<Arc<dyn RithmicFactory>> {
    factory_with(clock, None, AfterLogin::Stays, AccountDay::Quiet)
}

pub fn factory_serving_mock(clock: SharedClock, serves: Serves) -> Option<Arc<dyn RithmicFactory>> {
    factory_with(clock, Some(serves), AfterLogin::Stays, AccountDay::Quiet)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountDay {
    Quiet,
    Traded,
}

pub const FILL_SOURCE: &str = "rithmic";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterLogin {
    Stays,
    DropsOnItsSecondTry,
}

pub const DROPPED: &str = "connection closed";

pub fn factory_with(
    clock: SharedClock,
    serves: Option<Serves>,
    after_login: AfterLogin,
    day: AccountDay,
) -> Option<Arc<dyn RithmicFactory>> {
    Some(Arc::new(FakeRithmic {
        clock,
        serves,
        after_login,
        day,
        mock: OnceLock::new(),
    }))
}

fn check(login: &RithmicLogin) -> Result<(), ConnectError> {
    if login.password == GOOD_PASSWORD {
        Ok(())
    } else {
        Err(OpenError::Refused(REFUSAL.to_owned()).into())
    }
}

#[derive(Debug)]
struct FakeRithmic {
    clock: SharedClock,
    serves: Option<Serves>,
    after_login: AfterLogin,
    day: AccountDay,
    mock: OnceLock<MockMarket>,
}

impl FakeRithmic {
    fn market(&self, id: String, display_name: String, link: Link) -> Arc<dyn MarketDataProvider> {
        match &self.serves {
            None => Arc::new(ServesNothing {
                id,
                display_name,
                link,
                clock: Arc::clone(&self.clock),
            }),
            Some(serves) => {
                let mock = self.mock.get_or_init(|| {
                    let mut config = MockConfig::new(Arc::clone(&self.clock));
                    config.seed = serves.seed;
                    config.intraday_sessions = serves.intraday_sessions;
                    config.keeps_trade_history = false;
                    config.refuses_replays = serves.refuses_replays;
                    MockMarket::new(config)
                });
                Arc::new(ServesMock {
                    id,
                    display_name,
                    link,
                    clock: Arc::clone(&self.clock),
                    mock: mock.clone(),
                    replay_pause: serves.replay_pause,
                    line: serves
                        .prints_per_second
                        .map(|pps| Line::new(pps, serves.replay_pause, serves.reply_stop)),
                    replays: serves.replays.clone(),
                    profile_minutes: serves.profile_minutes,
                    minutes_in_progress: serves.minutes_in_progress,
                    used: Mutex::default(),
                })
            }
        }
    }
}

#[async_trait]
impl RithmicFactory for FakeRithmic {
    fn open(&self, login: RithmicLogin) -> Result<Arc<dyn Connector>, ConnectError> {
        let options = RithmicOptions::for_system(&login.system_name);
        let link = Link::new(HealthStatus::Disconnected);
        let broker = FirmBroker::linked(
            &options.provider_id,
            &options.display_name,
            FirmLogin {
                system: login.system_name.clone(),
                accounts: vec![account_name(&login.user)],
                environment: Some(Environment::Eval),
            },
            Arc::clone(&self.clock),
            link.clone(),
        );
        let broker = match self.day {
            AccountDay::Quiet => broker,
            AccountDay::Traded => broker.traded_today(FILL_SOURCE),
        };
        let market = self.market(options.provider_id, options.display_name, link.clone());
        Ok(Arc::new(FakeConnector {
            login,
            link,
            after_login: self.after_login,
            market,
            broker: Arc::new(broker),
        }))
    }

    async fn test(&self, login: RithmicLogin) -> Result<(), ConnectError> {
        check(&login)
    }

    fn directory(&self) -> Vec<String> {
        vec![DIRECTORY.to_owned()]
    }

    async fn systems(&self, _url: &str) -> Result<Vec<String>, DirectoryError> {
        Ok(vec![SYSTEM.to_owned()])
    }

    async fn gateways(&self, _url: &str, system: &str) -> Result<Vec<Gateway>, DirectoryError> {
        if system != SYSTEM {
            return Err(DirectoryError::Refused("no such system (code 7)".into()));
        }
        Ok(GATEWAYS
            .map(|(name, uri)| Gateway {
                name: name.to_owned(),
                uri: uri.to_owned(),
            })
            .to_vec())
    }
}

struct FakeConnector {
    login: RithmicLogin,
    link: Link,
    after_login: AfterLogin,
    market: Arc<dyn MarketDataProvider>,
    broker: Arc<FirmBroker>,
}

#[async_trait]
impl Connector for FakeConnector {
    fn id(&self) -> &str {
        self.market.id()
    }

    fn market(&self) -> Arc<dyn MarketDataProvider> {
        Arc::clone(&self.market)
    }

    fn broker(&self) -> Option<Arc<dyn BrokerProvider>> {
        Some(Arc::clone(&self.broker) as _)
    }

    async fn connect(&self) -> Result<(), ConnectError> {
        self.link.enter(ConnectionPhase::Connecting, None);
        match (check(&self.login), self.after_login) {
            (Ok(()), AfterLogin::Stays) => {
                self.link.enter(ConnectionPhase::Live, Some(LATENCY_MS));
                Ok(())
            }
            (Ok(()), AfterLogin::DropsOnItsSecondTry) => {
                let second_try = ConnectionPhase::Reconnecting {
                    attempt: 2,
                    reason: DROPPED.to_owned(),
                };
                self.link.enter(second_try, None);
                Ok(())
            }
            (Err(e), _) => {
                let refused = ConnectionPhase::Refused {
                    reason: REFUSAL.to_owned(),
                };
                self.link.enter(refused, None);
                Err(e)
            }
        }
    }

    async fn shutdown(&self) {
        self.link.enter(ConnectionPhase::Stopped, None);
    }
}

struct ServesNothing {
    id: String,
    display_name: String,
    link: Link,
    clock: SharedClock,
}

fn not_served(what: impl std::fmt::Display) -> MarketError {
    MarketError::UnknownInstrument(what.to_string())
}

fn no_stream() -> MarketError {
    MarketError::Unsupported("the test Rithmic login serves no instruments".into())
}

#[async_trait]
impl MarketDataProvider for ServesNothing {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        &self.display_name
    }

    fn capabilities(&self) -> MarketCapabilities {
        MarketCapabilities {
            history_timeframes: Vec::new(),
            live_timeframes: Vec::new(),
            quotes: false,
            trades: false,
            depth_levels: None,
            footprint: false,
            asset_classes: Vec::new(),
            max_intraday_history_days: None,
            max_daily_history_days: None,
            realtime: false,
            aggressor_source: None,
        }
    }

    fn health(&self) -> ProviderHealth {
        self.link.health(
            &self.id,
            ProviderKind::MarketData,
            &self.display_name,
            self.clock.now(),
        )
    }

    async fn search(
        &self,
        _query: &str,
        _asset_class: Option<AssetClass>,
        _limit: usize,
    ) -> Result<Vec<Instrument>, MarketError> {
        Ok(Vec::new())
    }

    async fn resolve(&self, input: &str) -> Result<InstrumentId, MarketError> {
        Err(not_served(input))
    }

    async fn spec(
        &self,
        instrument: &InstrumentId,
    ) -> Result<(Instrument, ContractSpec), MarketError> {
        Err(not_served(instrument))
    }

    async fn get_bars(&self, req: BarsRequest) -> Result<BarSeries, MarketError> {
        Err(not_served(req.instrument))
    }

    async fn quote(&self, instrument: &InstrumentId) -> Result<Quote, MarketError> {
        Err(not_served(instrument))
    }

    fn subscribe_quotes(&self, _: &[InstrumentId]) -> Result<MarketStream<Quote>, MarketError> {
        Err(no_stream())
    }

    fn subscribe_trades(&self, _: &[InstrumentId]) -> Result<MarketStream<Trade>, MarketError> {
        Err(no_stream())
    }

    fn subscribe_bars(
        &self,
        _: &InstrumentId,
        _: Timeframe,
    ) -> Result<MarketStream<LiveBar>, MarketError> {
        Err(no_stream())
    }
}

struct ServesMock {
    id: String,
    display_name: String,
    link: Link,
    clock: SharedClock,
    mock: MockMarket,
    replay_pause: Duration,
    line: Option<Line>,
    replays: ReplayLog,
    profile_minutes: bool,
    minutes_in_progress: MinutesInProgress,
    used: Mutex<HistoryUse>,
}

impl ServesMock {
    async fn touches_trade_date_in_progress(&self, req: &TradesRequest) -> bool {
        let Ok((_, spec)) = self.mock.spec(&req.instrument).await else {
            return false;
        };
        let Some(session) = spec.sessions.session_containing(self.clock.now()) else {
            return false;
        };
        req.to.is_none_or(|to| to > session.open) && req.from.is_none_or(|f| f < session.close)
    }

    async fn unanswered(&self) -> MarketError {
        let deadline = tessera_rithmic::history::TICK_REPLY_DEADLINE;
        match &self.line {
            Some(line) => line.silent(deadline).await,
            None => tokio::time::sleep(deadline).await,
        }
        MarketError::Unavailable(format!(
            "Rithmic did not answer template 208 within {deadline:?}"
        ))
    }

    fn sent(&self) {
        self.used
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .requests += 1;
    }

    fn answered(&self, rows: usize, row_bytes: u64) {
        self.used
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .bytes += rows as u64 * row_bytes;
    }

    fn up(&self) -> Result<(), MarketError> {
        match self.link.status() {
            HealthStatus::Ok => Ok(()),
            _ => Err(MarketError::Unavailable(format!(
                "{} is not connected",
                self.display_name
            ))),
        }
    }
}

#[async_trait]
impl MarketDataProvider for ServesMock {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        &self.display_name
    }

    fn capabilities(&self) -> MarketCapabilities {
        self.mock.capabilities()
    }

    fn health(&self) -> ProviderHealth {
        self.link.health(
            &self.id,
            ProviderKind::MarketData,
            &self.display_name,
            self.clock.now(),
        )
    }

    async fn search(
        &self,
        query: &str,
        asset_class: Option<AssetClass>,
        limit: usize,
    ) -> Result<Vec<Instrument>, MarketError> {
        self.up()?;
        self.mock.search(query, asset_class, limit).await
    }

    async fn resolve(&self, input: &str) -> Result<InstrumentId, MarketError> {
        self.up()?;
        self.mock.resolve(input).await
    }

    async fn spec(
        &self,
        instrument: &InstrumentId,
    ) -> Result<(Instrument, ContractSpec), MarketError> {
        self.up()?;
        self.mock.spec(instrument).await
    }

    async fn contract_for(
        &self,
        want: &tessera_core::instrument::ExchangeContract,
    ) -> Result<Option<Instrument>, MarketError> {
        self.up()?;
        self.mock.contract_for(want).await
    }

    fn continuous_of(&self, contract: &InstrumentId) -> Option<InstrumentId> {
        self.mock.continuous_of(contract)
    }

    async fn get_bars(&self, req: BarsRequest) -> Result<BarSeries, MarketError> {
        self.up()?;
        self.replays.push_bars(&req);
        self.sent();
        let asked = tokio::time::Instant::now();
        let (instrument, tf, from, to) = (req.instrument.clone(), req.tf, req.from, req.to);
        let series = match &self.line {
            Some(line) => {
                line.serve(self.mock.get_bars(req), |s| {
                    s.as_ref().map_or(0, |s| s.bars.len())
                })
                .await?
            }
            None => {
                let series = self.mock.get_bars(req).await?;
                tokio::time::sleep(self.replay_pause).await;
                series
            }
        };
        self.answered(series.bars.len(), BAR_ROW_BYTES);
        tracing::debug!(%instrument, %tf, ?from, ?to, bars = series.bars.len(), priority = ?tessera_market::line::priority(), ms = asked.elapsed().as_millis() as u64, "fake gateway served bars");
        Ok(series)
    }

    async fn quote(&self, instrument: &InstrumentId) -> Result<Quote, MarketError> {
        self.up()?;
        self.mock.quote(instrument).await
    }

    fn history_use(&self) -> HistoryUse {
        *self.used.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn subscribe_quotes(
        &self,
        instruments: &[InstrumentId],
    ) -> Result<MarketStream<Quote>, MarketError> {
        self.mock.subscribe_quotes(instruments)
    }

    fn subscribe_trades(
        &self,
        instruments: &[InstrumentId],
    ) -> Result<MarketStream<Trade>, MarketError> {
        let source = DataSource {
            provider: self.id.clone(),
        };
        Ok(self
            .mock
            .subscribe_trades(instruments)?
            .map(move |mut t| {
                t.source = Some(source.clone());
                t
            })
            .boxed())
    }

    fn subscribe_bars(
        &self,
        instrument: &InstrumentId,
        tf: Timeframe,
    ) -> Result<MarketStream<LiveBar>, MarketError> {
        self.mock.subscribe_bars(instrument, tf)
    }

    fn subscribe_depth(
        &self,
        instrument: &InstrumentId,
        levels: u32,
    ) -> Result<MarketStream<tessera_core::market::BookSnapshot>, MarketError> {
        self.mock.subscribe_depth(instrument, levels)
    }

    fn keeps_trade_history(&self) -> bool {
        false
    }

    async fn replay_trades(&self, req: TradesRequest) -> Result<Vec<Trade>, MarketError> {
        self.up()?;
        self.replays.push(&req);
        self.sent();
        let _pages = self.line.as_ref().map(crate::line::Line::claim);
        let asked = tokio::time::Instant::now();
        let (instrument, from, to) = (req.instrument.clone(), req.from, req.to);
        let replayed = match &self.line {
            Some(line) => {
                line.serve_replies(self.mock.replay_trades(req), |t| {
                    t.as_ref().map_or(0, Vec::len)
                })
                .await?
            }
            None => {
                let replayed = self.mock.replay_trades(req).await?;
                tokio::time::sleep(self.replay_pause).await;
                replayed
            }
        };
        let trades: Vec<Trade> = replayed
            .into_iter()
            .map(|t| Trade {
                aggressor_source: AggressorSource::ReplayMapped,
                ..t
            })
            .collect();
        self.answered(trades.len(), TICK_ROW_BYTES);
        tracing::debug!(%instrument, ?from, ?to, prints = trades.len(), priority = ?tessera_market::line::priority(), ms = asked.elapsed().as_millis() as u64, "fake gateway served a tick replay");
        Ok(trades)
    }

    fn serves_profile_minutes(&self) -> bool {
        self.profile_minutes
    }

    async fn replay_profile_minutes(
        &self,
        req: TradesRequest,
    ) -> Result<Vec<ProfileMinute>, MarketError> {
        self.up()?;
        self.replays.push_minutes(&req);
        self.sent();
        if self.minutes_in_progress != MinutesInProgress::Served
            && self.touches_trade_date_in_progress(&req).await
        {
            tracing::debug!(instrument = %req.instrument, from = ?req.from, to = ?req.to, how = ?self.minutes_in_progress, "fake gateway gave no volume-profile minutes for the trade date in progress");
            return Err(match self.minutes_in_progress {
                MinutesInProgress::Silent => self.unanswered().await,
                _ => {
                    match &self.line {
                        Some(line) => line.send(0).await,
                        None => tokio::time::sleep(self.replay_pause).await,
                    }
                    MarketError::Unsupported(MINUTES_REFUSED.to_owned())
                }
            });
        }
        let asked = tokio::time::Instant::now();
        let (instrument, from, to) = (req.instrument.clone(), req.from, req.to);
        let replayed = match &self.line {
            Some(line) => {
                line.serve(self.mock.replay_profile_minutes(req), |m| {
                    m.as_ref().map_or(0, |m| prints_on_the_wire(m))
                })
                .await?
            }
            None => {
                let replayed = self.mock.replay_profile_minutes(req).await?;
                tokio::time::sleep(self.replay_pause).await;
                replayed
            }
        };
        let minutes: Vec<ProfileMinute> = replayed
            .into_iter()
            .map(|m| ProfileMinute {
                aggressor_source: AggressorSource::ReplayMapped,
                ..m
            })
            .collect();
        self.answered(1, minutes_on_the_wire(&minutes));
        tracing::debug!(%instrument, ?from, ?to, minutes = minutes.len(), priority = ?tessera_market::line::priority(), ms = asked.elapsed().as_millis() as u64, "fake gateway served volume-profile minutes");
        Ok(minutes)
    }
}
