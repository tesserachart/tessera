use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{NaiveDate, Timelike};
use tessera_core::session::SessionCalendar;
use tessera_core::time::{NANOS_PER_SEC, Timestamp};
use tessera_market::pull::{Asks, Scope, day_spans, pieces};
use tessera_market::{MarketDataProvider, TradesRequest};
use tessera_rithmic::symbols;

mod tick_gateway;

use tick_gateway::{Feed, Gateway};

const CAL: SessionCalendar = SessionCalendar::CmeEquityIndex;
const LIVE_FIRST_ANSWER: Duration = Duration::from_millis(160);
const LIVE_PRINTS_PER_SEC: f64 = 15_000.0;
const HEARTBEAT_DROP: Duration = Duration::from_secs(50);

const MINUTE_BURSTS: f64 = 0.5;
const MOST_ASKS_PER_HALF_HOUR: usize = 12;

fn unit(seed: i64) -> f64 {
    let mut z = (seed as u64).wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    (z >> 11) as f64 / (1u64 << 53) as f64
}

fn spread(second: i64) -> f64 {
    0.5 + unit(second)
}

fn burst(second: i64) -> f64 {
    let minute = second.div_euclid(60);
    let (u1, u2) = (
        unit(minute * 2 + 1_000_003).max(1e-12),
        unit(minute * 2 + 7),
    );
    let normal = (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos();
    (MINUTE_BURSTS * normal - MINUTE_BURSTS * MINUTE_BURSTS / 2.0).exp()
}

fn nq_prints_per_sec(second: i64) -> f64 {
    let local = Timestamp::from_secs(second)
        .to_datetime()
        .with_timezone(&CAL.tz());
    let minute = f64::from(local.hour() * 60 + local.minute()) + f64::from(local.second()) / 60.0;
    let (cash_open, cash_close, data, europe) = (570.0, 960.0, 510.0, 180.0);
    if (cash_open..cash_close).contains(&minute) {
        let into = minute - cash_open;
        let left = cash_close - minute;
        return 15.0 + 80.0 * (-into / 20.0).exp() + 25.0 * (-left / 15.0).exp();
    }
    let mut rate = 5.0;
    if (data..cash_open).contains(&minute) {
        rate += 60.0 * (-(minute - data) / 10.0).exp();
    }
    if (europe..cash_open).contains(&minute) {
        rate += 20.0 * (-(minute - europe) / 60.0).exp();
    }
    rate
}

fn nq_feed(silent_stop: usize) -> Feed {
    Feed {
        prints_at: Arc::new(|s| (nq_prints_per_sec(s) * burst(s) * spread(s)) as u32),
        first_answer: LIVE_FIRST_ANSWER,
        prints_per_sec: Some(LIVE_PRINTS_PER_SEC),
        silent_stop,
        expired: &[],
        refuses_after_replays: None,
    }
}

fn asks_a_pull_makes(feed: &Feed, dates: &[NaiveDate], scope: Scope) -> Vec<(i64, i64, usize)> {
    let mut out = Vec::new();
    for d in dates {
        let pieces = pieces(&day_spans(CAL, *d, scope));
        let mut asks = Asks::default();
        let mut n = 0;
        while n < pieces.len() {
            let k = asks.next(&pieces[n..]);
            let (from, to) = (pieces[n].start, pieces[n + k - 1].end);
            asks.answered(
                k,
                feed.count_between(from / NANOS_PER_SEC, to / NANOS_PER_SEC),
            );
            out.push((from, to, k));
            n += k;
        }
    }
    out
}

struct Scene {
    name: &'static str,
    dates: Vec<NaiveDate>,
    scope: Scope,
    rithmic_stops_at: usize,
}

async fn measure(scene: &Scene) {
    let feed = nq_feed(scene.rithmic_stops_at);
    let gw = Gateway::start(feed.clone()).await;
    let market = gw.market();
    market.reconnect().await.unwrap();
    let instrument = symbols::instrument_id("NQZ6", "CME");
    let spans = asks_a_pull_makes(&feed, &scene.dates, scene.scope);
    let began = Instant::now();
    let mut pulled = 0u64;
    let mut most_per_piece = 0usize;
    for (from, to, pieces) in &spans {
        let before = gw.seen.lock().asked.len();
        let got = market
            .replay_trades(TradesRequest {
                instrument: instrument.clone(),
                from: Some(Timestamp(*from)),
                to: Some(Timestamp(*to)),
                limit: None,
            })
            .await
            .unwrap();
        assert!(
            got.iter()
                .map(|t| (t.ts, t.aggressor))
                .eq(feed.prints_between(from / NANOS_PER_SEC, to / NANOS_PER_SEC)),
            "the prints of {from}..{to} are the feed's, once each, in order"
        );
        pulled += got.len() as u64;
        let asked = gw.seen.lock().asked.len() - before;
        most_per_piece = most_per_piece.max(asked.div_ceil(*pieces));
    }
    let took = began.elapsed();
    let whole: u64 = spans
        .iter()
        .map(|(f, t, _)| feed.count_between(f / NANOS_PER_SEC, t / NANOS_PER_SEC))
        .sum();
    let used = market.history_use();
    {
        let seen = gw.seen.lock();
        let longest = seen
            .asked
            .iter()
            .zip(&seen.answered)
            .map(|(a, (done, _))| done.duration_since(a.at))
            .max()
            .unwrap_or_default();
        let streamed: usize = seen.answered.iter().map(|(_, rows)| rows).sum();
        let floor = LIVE_FIRST_ANSWER.as_secs_f64() + whole as f64 / LIVE_PRINTS_PER_SEC;
        println!(
            "{:<16} {:>7.1} s  {:>4} requests (at most {:>2} a half hour)  {:>9} prints (one full pull: {:>9})  \
         {:>9} rows streamed ({:+.1}%)  {:>7.1} MB  longest reply {:>5.1} s  feed floor {:>5.1} s",
            scene.name,
            took.as_secs_f64(),
            seen.asked.len(),
            most_per_piece,
            pulled,
            whole,
            streamed,
            100.0 * (streamed as f64 / whole as f64 - 1.0),
            used.bytes as f64 / 1e6,
            longest.as_secs_f64(),
            floor,
        );
        assert_eq!(pulled, whole, "every print once, as many as one full pull");
        assert_eq!(seen.most_in_flight, 1, "one replay at a time");
        assert_eq!(seen.resumed, 0, "a tick replay is never paused");
        assert!(
            seen.asked
                .iter()
                .all(|a| a.template == 206 && a.resume && a.max_count.is_some() && a.from < a.to),
            "every replay lifts the 10,000-row cap and says how many prints it takes"
        );
        assert!(longest < HEARTBEAT_DROP, "a reply took {longest:?}");
        assert!(
            most_per_piece <= MOST_ASKS_PER_HALF_HOUR,
            "{most_per_piece} requests for one half hour"
        );
    }
    market.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement, not a check"]
async fn tick_pulls_against_a_feed_paced_like_live_rithmic() {
    let date = |d| NaiveDate::from_ymd_opt(2026, 12, d).unwrap();
    let (stops_at_40k, stops_at_10k) = (40_000, 10_000);
    let scenes = [
        Scene {
            name: "NQ RTH",
            dates: vec![date(8)],
            scope: Scope::Rth,
            rithmic_stops_at: tick_gateway::SILENT_STOP,
        },
        Scene {
            name: "NQ two sessions",
            dates: vec![date(7), date(8)],
            scope: Scope::Session,
            rithmic_stops_at: tick_gateway::SILENT_STOP,
        },
        Scene {
            name: "NQ RTH, 40k",
            dates: vec![date(8)],
            scope: Scope::Rth,
            rithmic_stops_at: stops_at_40k,
        },
        Scene {
            name: "NQ 2 sess, 40k",
            dates: vec![date(7), date(8)],
            scope: Scope::Session,
            rithmic_stops_at: stops_at_40k,
        },
        Scene {
            name: "NQ RTH, 10k",
            dates: vec![date(8)],
            scope: Scope::Rth,
            rithmic_stops_at: stops_at_10k,
        },
        Scene {
            name: "NQ 2 sess, 10k",
            dates: vec![date(7), date(8)],
            scope: Scope::Session,
            rithmic_stops_at: stops_at_10k,
        },
    ];
    for scene in &scenes {
        measure(scene).await;
    }
}
