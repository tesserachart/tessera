use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use parking_lot::Mutex;
use rithmic_rs::prost::Message as _;
use rithmic_rs::rti::{
    FrontMonthContractUpdate, RequestFrontMonthContract, RequestReferenceData,
    ResponseDepthByOrderSnapshot, ResponseDepthByOrderUpdates, ResponseFrontMonthContract,
    ResponseHeartbeat, ResponseLogin, ResponseLogout, ResponseMarketDataUpdate,
    ResponseReferenceData, ResponseTimeBarReplay, ResponseTimeBarUpdate,
    ResponseVolumeProfileMinuteBars,
};
use tessera_core::instrument::{ContractMonth, ExchangeContract, FuturesMonth, InstrumentId};
use tessera_core::settle::settle_async;
use tessera_core::time::Timestamp;
use tessera_core::timeframe::Timeframe;
use tessera_market::pull::{PullRequest, Scope, plan};
use tessera_market::saved::SavedTrades;
use tessera_market::{
    BarsRequest, MarketDataProvider, MarketError, MarketRouter, MarketStream, TradesRequest,
};
use tessera_rithmic::{RithmicLogin, RithmicMarket, RithmicOptions, symbols};
use tessera_store::ticks::TickStore;
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message;

const FRONT_MONTH: i32 = 113;
const REFERENCE_DATA: i32 = 14;
const TIME_BAR_REPLAY: i32 = 202;
const EXPIRED_REFUSAL: [&str; 2] = ["7", "reference data not available"];
const LISTED: [&str; 3] = ["NQZ6", "ESZ6", "NQH7"];
const CHART_TIMEFRAMES: [Timeframe; 5] = [
    Timeframe::M1,
    Timeframe::M5,
    Timeframe::M15,
    Timeframe::H1,
    Timeframe::D1,
];

type Log = BTreeMap<(i32, String), usize>;

#[derive(Default)]
struct Wire {
    log: Log,
    fronts: HashMap<String, String>,
    unwatched_front_months: usize,
    silent: HashSet<String>,
    undated: HashSet<String>,
    retired: HashSet<String>,
}

struct Gateway {
    url: String,
    wire: Arc<Mutex<Wire>>,
    pushes: broadcast::Sender<Message>,
}

fn frame(m: &impl rithmic_rs::prost::Message) -> Message {
    let body = m.encode_to_vec();
    let mut out = (body.len() as u32).to_be_bytes().to_vec();
    out.extend(body);
    Message::Binary(out.into())
}

fn far_expiry() -> String {
    (chrono::Utc::now() + chrono::Days::new(90))
        .format("%Y%m%d")
        .to_string()
}

fn reply(wire: &Mutex<Wire>, body: &[u8], watching: &mut bool) -> Option<Message> {
    let req = RequestReferenceData::decode(body).ok()?;
    let symbol = req.symbol.clone().unwrap_or_default();
    let exchange = req.exchange.clone();
    *wire
        .lock()
        .log
        .entry((req.template_id, symbol.clone()))
        .or_default() += 1;
    let um = req.user_msg;
    let ok = || vec!["0".to_owned()];
    Some(match req.template_id {
        10 => {
            let mut r = ResponseLogin::default();
            r.template_id = 11;
            r.user_msg = um;
            r.rp_code = ok();
            r.heartbeat_interval = Some(60.0);
            r.unique_user_id = Some("u".into());
            frame(&r)
        }
        12 => {
            let mut r = ResponseLogout::default();
            r.template_id = 13;
            r.user_msg = um;
            r.rp_code = ok();
            frame(&r)
        }
        18 => {
            let mut r = ResponseHeartbeat::default();
            r.template_id = 19;
            r.user_msg = um;
            r.rp_code = ok();
            frame(&r)
        }
        FRONT_MONTH => {
            let asked = RequestFrontMonthContract::decode(body).ok()?;
            if asked.need_updates == Some(true) {
                *watching = true;
            } else {
                wire.lock().unwatched_front_months += 1;
            }
            let mut r = ResponseFrontMonthContract::default();
            r.template_id = 114;
            r.user_msg = um;
            match wire.lock().fronts.get(&symbol) {
                Some(contract) => {
                    r.rp_code = ok();
                    r.symbol = Some(symbol.clone());
                    r.exchange = exchange.clone();
                    r.is_front_month_symbol = Some(true);
                    r.trading_symbol = Some(contract.clone());
                    r.trading_exchange = exchange;
                }
                None => r.rp_code = vec!["7".into(), "no data".into()],
            }
            frame(&r)
        }
        REFERENCE_DATA if wire.lock().silent.contains(&symbol) => return None,
        REFERENCE_DATA => {
            let mut r = ResponseReferenceData::default();
            r.template_id = 15;
            r.user_msg = um;
            let undated = wire.lock().undated.contains(&symbol);
            if LISTED.contains(&symbol.as_str()) || undated {
                r.rp_code = ok();
                r.product_code = Some(symbol[..2].to_owned());
                r.symbol = Some(symbol);
                r.exchange = exchange;
                r.currency = Some("USD".into());
                r.min_qprice_change = Some(0.25);
                r.min_qprice_change_precision = Some(2);
                r.single_point_value = Some(20.0);
                r.expiration_date = (!undated).then(far_expiry);
            } else {
                r.rp_code = vec!["7".into(), "no data".into()];
            }
            frame(&r)
        }
        100 => {
            let mut r = ResponseMarketDataUpdate::default();
            r.template_id = 101;
            r.user_msg = um;
            r.rp_code = ok();
            frame(&r)
        }
        115 => {
            let mut r = ResponseDepthByOrderSnapshot::default();
            r.template_id = 116;
            r.user_msg = um;
            r.rp_code = ok();
            frame(&r)
        }
        117 => {
            let mut r = ResponseDepthByOrderUpdates::default();
            r.template_id = 118;
            r.user_msg = um;
            r.rp_code = ok();
            frame(&r)
        }
        200 => {
            let mut r = ResponseTimeBarUpdate::default();
            r.template_id = 201;
            r.user_msg = um;
            r.rp_code = ok();
            frame(&r)
        }
        TIME_BAR_REPLAY => {
            let mut r = ResponseTimeBarReplay::default();
            r.template_id = 203;
            r.user_msg = um;
            r.rp_code = if wire.lock().retired.contains(&symbol) {
                EXPIRED_REFUSAL.map(String::from).to_vec()
            } else {
                ok()
            };
            frame(&r)
        }
        208 => {
            let mut r = ResponseVolumeProfileMinuteBars::default();
            r.template_id = 209;
            r.user_msg = um;
            r.rp_code = ok();
            frame(&r)
        }
        _ => return None,
    })
}

impl Gateway {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let wire = Arc::new(Mutex::new(Wire::default()));
        {
            let mut w = wire.lock();
            w.fronts.insert("NQ".into(), "NQZ6".into());
            w.fronts.insert("ES".into(), "ESZ6".into());
        }
        let (pushes, _) = broadcast::channel(16);
        let (shared, pusher) = (Arc::clone(&wire), pushes.clone());
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let wire = Arc::clone(&shared);
                let mut pushed = pusher.subscribe();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    let mut watching = false;
                    loop {
                        let out = tokio::select! {
                            m = ws.next() => match m {
                                Some(Ok(Message::Binary(bytes))) => {
                                    match reply(&wire, &bytes[4..], &mut watching) {
                                        Some(out) => out,
                                        None => continue,
                                    }
                                }
                                Some(Ok(_)) => continue,
                                _ => return,
                            },
                            p = pushed.recv() => match p {
                                Ok(p) if watching => p,
                                Ok(_) => continue,
                                Err(_) => return,
                            },
                        };
                        if ws.send(out).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        Self { url, wire, pushes }
    }

    fn market(&self) -> Arc<RithmicMarket> {
        let login = RithmicLogin {
            user: "nobody".into(),
            password: "unused".into(),
            system_name: "Rithmic Test".into(),
            gateway_url: self.url.clone(),
        };
        let mut opts = RithmicOptions::for_system("Rithmic Test");
        opts.connect_timeout = Duration::from_secs(5);
        opts.request_timeout = Duration::from_secs(2);
        opts.linger = Duration::from_secs(60);
        RithmicMarket::new(login, opts).unwrap()
    }

    fn roll(&self, root: &str, to: &str) {
        self.wire.lock().fronts.insert(root.into(), to.into());
        let mut u = FrontMonthContractUpdate::default();
        u.template_id = 159;
        u.symbol = Some(root.into());
        u.exchange = Some("CME".into());
        u.is_front_month_symbol = Some(true);
        u.trading_symbol = Some(to.into());
        u.trading_exchange = Some("CME".into());
        let _ = self.pushes.send(frame(&u));
    }

    fn lookups(&self) -> Log {
        self.wire
            .lock()
            .log
            .iter()
            .filter(|((template, _), _)| [FRONT_MONTH, REFERENCE_DATA].contains(template))
            .map(|(k, n)| (k.clone(), *n))
            .collect()
    }

    fn print_log(&self, after: &str) {
        let name = |t: i32| match t {
            FRONT_MONTH => "front month (113)",
            REFERENCE_DATA => "reference data (14)",
            10 => "login (10)",
            12 => "logout (12)",
            18 => "heartbeat (18)",
            100 => "market data (100)",
            115 => "depth snapshot (115)",
            117 => "depth updates (117)",
            TIME_BAR_REPLAY => "time bar replay (202)",
            208 => "profile minutes (208)",
            _ => "other",
        };
        println!("\nRithmic requests after {after}:");
        for ((template, symbol), n) in &self.wire.lock().log {
            println!("  {:<24} {:<6} {n}", name(*template), symbol);
        }
    }
}

fn log(entries: &[(i32, &str, usize)]) -> Log {
    entries
        .iter()
        .map(|(t, s, n)| ((*t, (*s).to_owned()), *n))
        .collect()
}

struct Chart {
    _streams: Vec<MarketStream<()>>,
}

async fn open_chart(market: &Arc<RithmicMarket>, root: &str, tf: Timeframe) -> Chart {
    let id = market.resolve(root).await.unwrap();
    market.spec(&id).await.unwrap();
    let _ = market
        .get_bars(BarsRequest::latest(id.clone(), tf, 50))
        .await;
    let now = Timestamp::now().secs();
    let _ = market
        .replay_profile_minutes(TradesRequest {
            instrument: id.clone(),
            from: Some(Timestamp::from_secs(now - 3_600)),
            to: Some(Timestamp::from_secs(now)),
            limit: None,
        })
        .await;
    let ids = std::slice::from_ref(&id);
    Chart {
        _streams: vec![
            market.subscribe_quotes(ids).unwrap().map(|_| ()).boxed(),
            market.subscribe_trades(ids).unwrap().map(|_| ()).boxed(),
            market
                .subscribe_order_book(&id)
                .unwrap()
                .map(|_| ())
                .boxed(),
        ],
    }
}

fn contract(root: &str, year: i32, month: FuturesMonth) -> ExchangeContract {
    ExchangeContract {
        exchange: "CME".into(),
        root: root.into(),
        expiry: Some(ContractMonth { year, month }),
    }
}

async fn open_desk(market: &Arc<RithmicMarket>) -> Vec<Chart> {
    let depth_first = symbols::instrument_id("ESZ6", "CME");
    let (charts, ..) = tokio::join!(
        futures::future::join_all(
            ["NQ", "ES"]
                .into_iter()
                .flat_map(|root| CHART_TIMEFRAMES.map(|tf| (root, tf)))
                .map(|(root, tf)| open_chart(market, root, tf)),
        ),
        async { market.search("NQ", None, 5).await.unwrap() },
        async {
            market
                .contract_for(&contract("NQ", 2026, FuturesMonth::Z))
                .await
                .unwrap()
        },
        async {
            market
                .contract_for(&contract("NQ", 2026, FuturesMonth::U))
                .await
                .unwrap()
        },
        async { market.resolve("ES").await.unwrap() },
    );
    let mut charts = charts;
    charts.push(Chart {
        _streams: vec![
            market
                .subscribe_order_book(&depth_first)
                .unwrap()
                .map(|_| ())
                .boxed(),
        ],
    });
    charts
}

async fn front_of(market: &Arc<RithmicMarket>, root: &str) -> InstrumentId {
    market.resolve(root).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn charts_timeframes_and_reloads_ask_each_front_month_and_reference_data_once() {
    let gw = Gateway::start().await;
    let market = gw.market();
    market.reconnect().await.unwrap();

    let desk = open_desk(&market).await;
    drop(desk);
    let reloaded = open_desk(&market).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    gw.print_log("two NQ and ES desks of five timeframes each, then a reload");
    let once = log(&[
        (FRONT_MONTH, "ES", 1),
        (FRONT_MONTH, "NQ", 1),
        (REFERENCE_DATA, "ESZ6", 1),
        (REFERENCE_DATA, "NQU6", 1),
        (REFERENCE_DATA, "NQZ6", 1),
    ]);
    assert_eq!(gw.lookups(), once);
    assert_eq!(gw.wire.lock().unwatched_front_months, 0);
    drop(reloaded);
    market.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_roll_rithmic_pushes_moves_the_front_month_without_asking_again() {
    let gw = Gateway::start().await;
    let market = gw.market();
    market.reconnect().await.unwrap();
    let _desk = open_desk(&market).await;
    let nqz6 = symbols::instrument_id("NQZ6", "CME");
    let nqh7 = symbols::instrument_id("NQH7", "CME");
    assert_eq!(front_of(&market, "NQ").await, nqz6);
    assert!(market.spec(&nqz6).await.unwrap().0.is_front);

    gw.roll("NQ", "NQH7");
    settle_async(
        "the pushed roll is read",
        || front_of(&market, "NQ"),
        |id| *id == nqh7,
    )
    .await;
    let _rolled = open_desk(&market).await;
    gw.print_log("a desk, a roll of NQ to NQH7 that Rithmic pushed, and the desk again");
    assert!(market.spec(&nqh7).await.unwrap().0.is_front);
    assert!(!market.spec(&nqz6).await.unwrap().0.is_front);
    assert_eq!(
        gw.lookups(),
        log(&[
            (FRONT_MONTH, "ES", 1),
            (FRONT_MONTH, "NQ", 1),
            (REFERENCE_DATA, "ESZ6", 1),
            (REFERENCE_DATA, "NQH7", 1),
            (REFERENCE_DATA, "NQU6", 1),
            (REFERENCE_DATA, "NQZ6", 1),
        ])
    );
    market.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reconnect_asks_each_front_month_once_more_and_keeps_the_reference_data() {
    let gw = Gateway::start().await;
    let market = gw.market();
    market.reconnect().await.unwrap();
    let desk = open_desk(&market).await;
    gw.wire.lock().fronts.insert("NQ".into(), "NQH7".into());

    market.reconnect().await.unwrap();
    drop(desk);
    let _again = open_desk(&market).await;
    gw.print_log("a desk, a reconnect while NQ rolled to NQH7, and the desk again");
    assert_eq!(
        front_of(&market, "NQ").await,
        symbols::instrument_id("NQH7", "CME")
    );
    assert_eq!(
        gw.lookups(),
        log(&[
            (FRONT_MONTH, "ES", 2),
            (FRONT_MONTH, "NQ", 2),
            (REFERENCE_DATA, "ESZ6", 1),
            (REFERENCE_DATA, "NQH7", 1),
            (REFERENCE_DATA, "NQU6", 2),
            (REFERENCE_DATA, "NQZ6", 1),
        ]),
        "a refusal is asked once more after a new login; data Rithmic gave is kept"
    );
    market.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_expired_month_rithmic_never_answers_is_unlisted_and_its_days_come_from_the_continuous_series()
 {
    let gw = Gateway::start().await;
    gw.wire.lock().silent.insert("NQU6".into());
    let market = gw.market();
    market.reconnect().await.unwrap();
    let router = MarketRouter::new();
    router
        .add(Arc::clone(&market) as Arc<dyn MarketDataProvider>)
        .unwrap();
    let saved = SavedTrades::new(Arc::new(TickStore::open_in_memory().unwrap()));
    let july = chrono::NaiveDate::from_ymd_opt(2026, 7, 1).unwrap();
    let req = PullRequest {
        instrument: "NQ".into(),
        from: july,
        to: july,
        scope: Scope::Rth,
    };
    let continuous = symbols::instrument_id("NQ", "CME");

    let planned = plan(&router, &saved, &req, Timestamp::now()).await.unwrap();
    assert_eq!(planned.days.len(), 1);
    assert_eq!(planned.days[0].contract, continuous);
    assert_eq!(planned.days[0].continuous.as_ref(), Some(&continuous));

    let again = plan(&router, &saved, &req, Timestamp::now()).await.unwrap();
    assert_eq!(again.days, planned.days);
    assert_eq!(
        gw.lookups().get(&(REFERENCE_DATA, "NQU6".to_owned())),
        Some(&1),
        "the silence is kept for the session: NQU6 is asked once"
    );

    gw.wire.lock().silent.insert("NQH7".into());
    let later = market
        .contract_for(&contract("NQ", 2027, FuturesMonth::H))
        .await;
    assert!(
        matches!(later, Err(MarketError::Unavailable(_))),
        "silence on a month after the front is still an error: {later:?}"
    );
    market.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_undated_month_before_the_front_rithmic_refuses_as_expired_takes_no_orders() {
    let gw = Gateway::start().await;
    {
        let mut w = gw.wire.lock();
        w.undated
            .extend(["NQU6".to_owned(), "ESU6".to_owned(), "NQM7".to_owned()]);
        w.retired.extend(["NQU6".to_owned(), "NQM7".to_owned()]);
    }
    let market = gw.market();
    market.reconnect().await.unwrap();
    let replays = |symbol: &str| {
        gw.wire
            .lock()
            .log
            .get(&(TIME_BAR_REPLAY, symbol.to_owned()))
            .copied()
            .unwrap_or(0)
    };
    let expired = symbols::instrument_id("NQU6", "CME");

    assert!(
        market.spec(&expired).await.unwrap().0.tradable,
        "with no front month known yet, nothing is replayed"
    );
    assert_eq!(replays("NQU6"), 0);

    front_of(&market, "NQ").await;
    front_of(&market, "ES").await;
    let (gone, spec) = market.spec(&expired).await.unwrap();
    assert_eq!(
        (gone.expiry, spec.expiry, spec.last_trade),
        (None, None, None),
        "Rithmic's missing dates stay missing"
    );
    assert!(!gone.tradable, "Rithmic refused its replay as expired");
    assert!(!market.spec(&expired).await.unwrap().0.tradable);
    assert_eq!(replays("NQU6"), 1, "the verdict is kept for the session");

    let trading = symbols::instrument_id("ESU6", "CME");
    assert!(market.spec(&trading).await.unwrap().0.tradable);
    assert_eq!(replays("ESU6"), 1, "Rithmic still replays it");

    let later = symbols::instrument_id("NQM7", "CME");
    assert!(market.spec(&later).await.unwrap().0.tradable);
    assert_eq!(replays("NQM7"), 0, "a month after the front is never asked");

    let dated = symbols::instrument_id("NQZ6", "CME");
    assert!(market.spec(&dated).await.unwrap().0.tradable);
    assert_eq!(replays("NQZ6"), 0, "a dated month is never asked");
    market.shutdown().await;
}
