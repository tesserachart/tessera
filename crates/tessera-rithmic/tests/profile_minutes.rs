use std::sync::Arc;
use std::time::Duration;

use tessera_core::market::{AggressorSource, Trade};
use tessera_core::money::{Price, Qty};
use tessera_core::profile_minute::ProfileMinute;
use tessera_core::time::Timestamp;
use tessera_market::{MarketDataProvider, TradesRequest};
use tessera_rithmic::symbols;

mod tick_gateway;

use tick_gateway::{Feed, Gateway, MINUTES_BEFORE_A_PAUSE, PRICE};

const START: i64 = 1_791_388_020;
const DAY: i64 = 23 * 3_600;

fn every_other_second() -> Feed {
    Feed {
        prints_at: Arc::new(|s| if s < START || s % 2 == 0 { 0 } else { 3 }),
        first_answer: Duration::from_millis(20),
        prints_per_sec: None,
        silent_stop: tick_gateway::SILENT_STOP,
        expired: &[],
        refuses_after_replays: None,
    }
}

fn ask(symbol: &str, from: i64, to: i64) -> TradesRequest {
    TradesRequest {
        instrument: symbols::instrument_id(symbol, "CME"),
        from: Some(Timestamp::from_secs(from)),
        to: Some(Timestamp::from_secs(to)),
        limit: None,
    }
}

fn from_ticks(feed: &Feed, req: &TradesRequest) -> Vec<ProfileMinute> {
    let (from, to) = (req.from.unwrap().secs(), req.to.unwrap().secs());
    let prints: Vec<Trade> = feed
        .prints_between(from, to)
        .into_iter()
        .map(|(ts, aggressor)| Trade {
            instrument: req.instrument.clone(),
            ts,
            price: Price::from_f64(PRICE).unwrap(),
            size: Qty::from(2),
            aggressor,
            aggressor_source: AggressorSource::ReplayMapped,
            order_key: None,
            source: None,
        })
        .collect();
    ProfileMinute::of_trades(&prints)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_day_of_profile_minutes_is_one_resumed_replay_equal_to_the_ticks() {
    let feed = every_other_second();
    let gw = Gateway::start(feed.clone()).await;
    let market = gw.market();
    market.reconnect().await.unwrap();
    let req = ask("NQZ6", START, START + DAY + 30);
    let got = market.replay_profile_minutes(req.clone()).await.unwrap();
    let mut want = from_ticks(&feed, &req);
    want.retain(|m| m.end() <= req.to.unwrap());
    assert_eq!(
        got.len(),
        1_380,
        "every whole minute, the half minute at the end left out"
    );
    assert_eq!(got, want);
    assert_eq!(
        got.iter().map(ProfileMinute::trades).sum::<u64>(),
        feed.count_between(START, START + DAY)
    );
    {
        let seen = gw.seen.lock();
        assert_eq!(seen.asked.len(), 1, "{:?}", seen.asked);
        let a = seen.asked[0];
        assert_eq!(a.template, 208);
        assert!(a.resume, "resume_bars lifts the 10,000-bar stop");
        assert_eq!(a.max_count, None, "no bar limit is asked");
        assert_eq!((a.from, a.to), (START, START + DAY));
        assert_eq!(
            seen.resumed,
            got.len() / MINUTES_BEFORE_A_PAUSE,
            "each pause was resumed with its key"
        );
    }
    market.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn profile_minutes_wait_their_turn_beside_a_tick_replay() {
    let feed = every_other_second();
    let gw = Gateway::start(feed.clone()).await;
    let market = gw.market();
    market.reconnect().await.unwrap();
    let minutes = ask("NQZ6", START, START + 3_600);
    let (ticks, got) = tokio::join!(
        market.replay_trades(ask("NQZ6", START, START + 600)),
        market.replay_profile_minutes(minutes.clone())
    );
    assert!(!ticks.unwrap().is_empty());
    assert_eq!(got.unwrap(), from_ticks(&feed, &minutes));
    {
        let seen = gw.seen.lock();
        assert_eq!(seen.most_in_flight, 1, "one history request at a time");
        let mut templates: Vec<i32> = seen.asked.iter().map(|a| a.template).collect();
        templates.sort_unstable();
        assert_eq!(templates, vec![206, 208]);
        assert!(seen.asked[0].at <= seen.asked[1].at);
    }
    market.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_window_shorter_than_a_whole_minute_asks_nothing() {
    let gw = Gateway::start(every_other_second()).await;
    let market = gw.market();
    market.reconnect().await.unwrap();
    let got = market
        .replay_profile_minutes(ask("NQZ6", START + 10, START + 70))
        .await
        .unwrap();
    assert!(got.is_empty());
    assert!(gw.seen.lock().asked.is_empty());
    market.shutdown().await;
}
