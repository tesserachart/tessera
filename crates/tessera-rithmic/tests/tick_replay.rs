use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tessera_core::market::{Aggressor, AggressorSource};
use tessera_core::time::Timestamp;
use tessera_market::line;
use tessera_market::{MarketDataProvider, MarketError, ReplayedPiece, TradesRequest};
use tessera_rithmic::history::TickPace;
use tessera_rithmic::symbols;

mod tick_gateway;

use tick_gateway::{Feed, Gateway};

const START: i64 = 1_791_388_000;
const SPAN: i64 = 300;
const PULLED: [&str; 9] = [
    "ESZ6", "NQZ6", "YMZ6", "RTYZ6", "CLZ6", "GCZ6", "ZBZ6", "6EZ6", "MNQZ6",
];
const BACK_TO_BACK: Duration = Duration::from_millis(200);

fn steady(prints_per_sec: u32) -> Feed {
    Feed {
        prints_at: Arc::new(move |s| if s < START { 0 } else { prints_per_sec }),
        first_answer: Duration::from_millis(40),
        prints_per_sec: None,
        silent_stop: tick_gateway::SILENT_STOP,
        expired: &[],
        refuses_after_replays: None,
    }
}

fn ask(symbol: &str) -> TradesRequest {
    TradesRequest {
        instrument: symbols::instrument_id(symbol, "CME"),
        from: Some(Timestamp::from_secs(START)),
        to: Some(Timestamp::from_secs(START + SPAN)),
        limit: None,
    }
}

fn exactly_the_feed(feed: &Feed, got: &[tessera_core::market::Trade]) {
    let want: Vec<(Timestamp, Aggressor)> = feed.prints_between(START, START + SPAN);
    assert_eq!(
        got.iter().map(|t| (t.ts, t.aggressor)).collect::<Vec<_>>(),
        want,
        "every print of the span once, oldest first"
    );
    assert!(
        got.iter()
            .all(|t| t.aggressor_source == AggressorSource::ReplayMapped)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_tick_pull_is_one_uncapped_replay_asked_back_to_back_one_at_a_time() {
    let feed = steady(10);
    let gw = Gateway::start(feed.clone()).await;
    let market = gw.market();
    market.reconnect().await.unwrap();
    let pulls = futures::future::join_all(
        PULLED
            .iter()
            .map(|symbol| market.replay_trades(ask(symbol))),
    )
    .await;
    for got in pulls {
        exactly_the_feed(&feed, &got.unwrap());
    }

    {
        let seen = gw.seen.lock();
        assert_eq!(seen.most_in_flight, 1, "never two replays at once");
        assert_eq!(
            seen.asked.len(),
            PULLED.len(),
            "one replay per pull: {:?}",
            seen.asked
        );
        assert_eq!(seen.resumed, 0, "a tick replay is never paused");
        for a in &seen.asked {
            assert_eq!(a.template, 206);
            assert_eq!((a.from, a.to), (START, START + SPAN + 1));
            assert!(a.resume, "the 10,000-row cap is lifted");
            assert_eq!(
                a.max_count,
                i32::try_from(TickPace::default().reply_cap()).ok()
            );
        }
        let mut gaps: Vec<Duration> = seen
            .answered
            .iter()
            .zip(&seen.asked[1..])
            .map(|((answered, _), next)| next.at.duration_since(*answered))
            .collect();
        gaps.sort();
        let typical = gaps[gaps.len() / 2];
        assert!(
            typical < BACK_TO_BACK,
            "a replay typically waited {typical:?} after the one before was answered: {gaps:?}"
        );
    }
    market.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reply_that_reaches_its_cap_is_kept_and_only_its_edge_seconds_are_asked_again() {
    let per_sec = 800u32;
    let feed = steady(per_sec);
    let total = feed.count_between(START, START + SPAN);
    let cap = TickPace::default().reply_cap();
    assert!(total as usize > cap, "the span outgrows one reply");
    let gw = Gateway::start(feed.clone()).await;
    let market = gw.market();
    market.reconnect().await.unwrap();
    let got = market.replay_trades(ask("NQZ6")).await.unwrap();
    exactly_the_feed(&feed, &got);

    {
        let seen = gw.seen.lock();
        assert!(seen.asked.len() >= 2, "{:?}", seen.asked);
        assert_eq!(
            seen.answered[0].1, cap,
            "the first reply stopped at its cap"
        );
        let streamed: usize = seen.answered.iter().map(|(_, rows)| rows).sum();
        let again = streamed - usize::try_from(total).unwrap();
        assert!(
            again <= 4 * seen.asked.len() * per_sec as usize,
            "{again} prints streamed twice over {} replies, more than their edge seconds",
            seen.asked.len()
        );
        let first = seen.asked[0];
        assert!(
            seen.asked[1..]
                .iter()
                .all(|a| a.from >= first.from && a.to <= first.to && a.from < a.to),
            "{:?}",
            seen.asked
        );
    }
    market.shutdown().await;
}

fn streaming(prints_per_sec: u32, line_rate: f64) -> Feed {
    Feed {
        prints_per_sec: Some(line_rate),
        ..steady(prints_per_sec)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chart_replay_waits_for_at_most_one_small_background_reply() {
    let feed = streaming(800, 20_000.0);
    let gw = Gateway::start(feed.clone()).await;
    let market = gw.market();
    market.reconnect().await.unwrap();
    let background_symbols = ["ESZ6", "YMZ6", "RTYZ6"];
    for symbol in background_symbols.iter().chain(&["NQZ6"]) {
        market
            .spec(&symbols::instrument_id(symbol, "CME"))
            .await
            .unwrap();
    }
    let downloads: Vec<_> = background_symbols
        .into_iter()
        .map(|symbol| {
            let m = Arc::clone(&market);
            tokio::spawn(line::behind(
                async move { m.replay_trades(ask(symbol)).await },
            ))
        })
        .collect();
    tokio::time::timeout(Duration::from_secs(30), async {
        while gw.seen.lock().asked.len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the downloads take turns on the line");
    let asked = Instant::now();
    let chart = market
        .replay_trades(TradesRequest {
            to: Some(Timestamp::from_secs(START + 2)),
            ..ask("NQZ6")
        })
        .await
        .unwrap();
    let most_in_flight = gw.seen.lock().most_in_flight;
    for d in &downloads {
        d.abort();
    }
    assert_eq!(most_in_flight, 1, "never two replays at once");
    assert_eq!(chart.len(), feed.prints_between(START, START + 2).len());
    let a_second_of_prints = TickPace::default().reply_cap_within(Duration::from_secs(1));
    {
        let seen = gw.seen.lock();
        let is_download = |a: &&tick_gateway::Asked| a.to - a.from > 3;
        assert!(
            seen.asked.iter().filter(is_download).all(|a| a
                .max_count
                .and_then(|c| usize::try_from(c).ok())
                .is_some_and(|c| c <= a_second_of_prints)),
            "each download reply asks about a second of prints: {:?}",
            seen.asked
        );
        let chart_at = seen
            .asked
            .iter()
            .position(|a| !is_download(&a))
            .expect("the chart's replay was asked");
        let waited_behind = seen.answered[..chart_at]
            .iter()
            .filter(|(answered, _)| *answered > asked)
            .count();
        assert!(
            waited_behind <= 1,
            "the chart waited behind {waited_behind} download replies: {:?}",
            seen.asked
        );
    }
    market.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replay_promoted_while_it_waits_asks_the_reply_of_its_new_rank() {
    let feed = streaming(800, 20_000.0);
    let gw = Gateway::start(feed.clone()).await;
    let market = gw.market();
    market.reconnect().await.unwrap();
    let download = {
        let m = Arc::clone(&market);
        tokio::spawn(line::behind(
            async move { m.replay_trades(ask("ESZ6")).await },
        ))
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let studied = Arc::new(AtomicBool::new(false));
    let rank: line::Rank = {
        let studied = Arc::clone(&studied);
        Arc::new(move || {
            if studied.load(Ordering::SeqCst) {
                line::Priority::Foreground
            } else {
                line::Priority::Background
            }
        })
    };
    let edge = {
        let m = Arc::clone(&market);
        tokio::spawn(line::ranked(rank, async move {
            m.replay_trades(TradesRequest {
                to: Some(Timestamp::from_secs(START + 2)),
                ..ask("NQZ6")
            })
            .await
        }))
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    studied.store(true, Ordering::SeqCst);
    let got = edge.await.unwrap().unwrap();
    download.abort();
    assert_eq!(got.len(), feed.prints_between(START, START + 2).len());
    let foreground = TickPace::default().reply_cap_within(line::FOREGROUND_TURN);
    {
        let seen = gw.seen.lock();
        let edge_asks: Vec<_> = seen.asked.iter().filter(|a| a.to - a.from <= 3).collect();
        assert!(!edge_asks.is_empty(), "{:?}", seen.asked);
        assert!(
            edge_asks
                .iter()
                .all(|a| a.max_count == i32::try_from(foreground).ok()),
            "a replay promoted before its turn asks a foreground reply: {:?}",
            seen.asked
        );
    }
    market.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_background_second_too_dense_for_a_small_reply_is_asked_whole() {
    let feed = steady(12_000);
    let gw = Gateway::start(feed.clone()).await;
    let market = gw.market();
    market.reconnect().await.unwrap();
    let got = line::behind(market.replay_trades(TradesRequest {
        to: Some(Timestamp::from_secs(START + 1)),
        ..ask("NQZ6")
    }))
    .await
    .unwrap();
    assert_eq!(
        got.iter().map(|t| (t.ts, t.aggressor)).collect::<Vec<_>>(),
        feed.prints_between(START, START + 1)
    );
    market.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_stops_every_reply_below_our_cap_still_gives_the_whole_span() {
    let rithmic_stops_at = 40_000;
    let feed = Feed {
        silent_stop: rithmic_stops_at,
        ..steady(700)
    };
    let total = usize::try_from(feed.count_between(START, START + SPAN)).unwrap();
    let cap = TickPace::default().reply_cap();
    assert!(rithmic_stops_at < cap && total > 2 * cap);
    let gw = Gateway::start(feed.clone()).await;
    let market = gw.market();
    market.reconnect().await.unwrap();
    let got = market.replay_trades(ask("NQZ6")).await.unwrap();
    exactly_the_feed(&feed, &got);

    {
        let seen = gw.seen.lock();
        assert_eq!(seen.answered[0].1, rithmic_stops_at);
        assert!(
            seen.asked
                .iter()
                .skip(2)
                .all(|a| a.max_count == Some(rithmic_stops_at as i32)),
            "once the server's stop is seen, replies are asked at it: {:?}",
            seen.asked
        );
        assert!(
            seen.asked.len() <= 2 * total.div_ceil(rithmic_stops_at) + 2,
            "{} replies for {total} prints",
            seen.asked.len()
        );
    }
    market.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_expired_contract_refused_by_its_replay_reads_from_the_roots_continuous_symbol() {
    let feed = Feed {
        expired: &["NQU6"],
        ..steady(10)
    };
    let gw = Gateway::start(feed.clone()).await;
    let market = gw.market();
    market.reconnect().await.unwrap();
    let dated = ask("NQU6");
    let refused = market.replay_trades(dated.clone()).await;
    assert!(
        matches!(&refused, Err(MarketError::Expired(why)) if why.contains("(code 7)")),
        "{refused:?}"
    );

    let continuous = market
        .continuous_of(&dated.instrument)
        .expect("a dated contract names its root's continuous symbol");
    assert_eq!(continuous, symbols::instrument_id("NQ", "CME"));
    let got = market
        .replay_trades(TradesRequest {
            instrument: continuous,
            ..dated
        })
        .await
        .unwrap();
    exactly_the_feed(&feed, &got);

    let listed = market.replay_trades(ask("NQZ6")).await.unwrap();
    exactly_the_feed(&feed, &listed);
    market.shutdown().await;
}

const REPLY_PACE_SAMPLED: f64 = 40_000.0;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replay_refused_partway_hands_over_each_whole_page_before_the_refusal() {
    for prints_per_sec in [None, Some(REPLY_PACE_SAMPLED)] {
        refused_on_its_second_page(Feed {
            refuses_after_replays: Some(1),
            prints_per_sec,
            ..steady(800)
        })
        .await;
    }
}

async fn refused_on_its_second_page(feed: Feed) {
    let gw = Gateway::start(feed.clone()).await;
    let market = gw.market();
    market.reconnect().await.unwrap();
    let pieces = parking_lot::Mutex::new(Vec::<ReplayedPiece>::new());
    let refused = market
        .replay_trades_piecewise(ask("NQZ6"), &|p| pieces.lock().push(p))
        .await;
    assert!(
        matches!(refused, Err(MarketError::Expired(_))),
        "{:?}: {refused:?}",
        feed.prints_per_sec
    );
    let pieces = pieces.into_inner();
    let mut at = Timestamp::from_secs(START);
    for p in &pieces {
        assert_eq!(p.from, at, "the pieces run on from the start");
        assert_eq!(
            p.trades
                .iter()
                .map(|t| (t.ts, t.aggressor))
                .collect::<Vec<_>>(),
            feed.prints_between(p.from.secs(), p.to.secs()),
            "each piece holds every print of its seconds"
        );
        at = p.to;
    }
    let replays: Vec<i64> = gw
        .seen
        .lock()
        .asked
        .iter()
        .filter(|a| a.template == 206)
        .map(|a| a.from)
        .collect();
    assert_eq!(
        replays.len(),
        2,
        "one page served, one refused: {replays:?}"
    );
    assert!(
        at > Timestamp::from_secs(START) && at < Timestamp::from_secs(START + SPAN),
        "the first page is kept and the refused rest is not: {at}"
    );
    assert_eq!(
        at.secs(),
        replays[1],
        "the pieces end where the refused page starts"
    );
    market.shutdown().await;
}
