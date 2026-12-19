mod common;

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tessera_core::session::SessionCalendar;
use tessera_core::settle::settle;
use tessera_core::time::NANOS_PER_MINUTE;
use tessera_core::{InstrumentId, Origin, Timestamp};
use tessera_market::saved::{Contract, by_trade_date};
use tessera_protocol::tools::ToolErrorCode;
use tessera_runtime::secrets::Secrets;
use tessera_runtime::{Runtime, RuntimeConfig, RuntimeHandle};
use tessera_store::ticks::{Span, TickRow, TickStore};
use tessera_testkit::rithmic::{self, GOOD_PASSWORD, MinutesInProgress, ReplayLog, SYSTEM, Serves};
use tessera_testkit::{Fakes, frozen_clock};
use tessera_tools::Invoker;

use common::{call_user, try_call, try_call_code};

const THROTTLED: Duration = Duration::from_millis(400);
const FIRST_BARS_WITHIN: Duration = Duration::from_secs(5);
const SETTLED_WITHIN: Duration = Duration::from_secs(120);
const ASK_AGAIN: Duration = Duration::from_millis(250);
const TODAY_OPENED: &str = "2026-10-01T18:00:00-04:00";
const UNSETTLED_FROM: &str = "2026-10-02T14:40:00-04:00";

async fn start(data: &std::path::Path, secrets: &Secrets, replays: &ReplayLog) -> RuntimeHandle {
    start_with(data, secrets, replays, false).await
}

async fn start_with(
    data: &std::path::Path,
    secrets: &Secrets,
    replays: &ReplayLog,
    refuses_replays: bool,
) -> RuntimeHandle {
    start_serving(
        data,
        secrets,
        Serves {
            replay_pause: THROTTLED,
            replays: replays.clone(),
            refuses_replays,
            ..Serves::default()
        },
    )
    .await
}

async fn start_serving(data: &std::path::Path, secrets: &Secrets, serves: Serves) -> RuntimeHandle {
    let clock = frozen_clock();
    let h = Runtime::build(
        RuntimeConfig {
            data_dir: Some(data.to_path_buf()),
            clock: clock.clone(),
            secrets: Some(secrets.clone()),
            rithmic: rithmic::factory_serving_mock(clock, serves),
            ..RuntimeConfig::default()
        },
        vec![
            Fakes {
                mock_connected: false,
                gamma: false,
                ..Fakes::still(20)
            }
            .module(),
        ],
    )
    .await
    .unwrap()
    .spawn();
    call_user(
        &h.state.invoker,
        "settings.set",
        json!({"key": "market.recordWatchlists", "value": false}),
    )
    .await;
    h
}

async fn connect(inv: &Invoker) {
    call_user(
        inv,
        "connections.add_rithmic",
        json!({"system": SYSTEM, "gateway": "Chicago Area", "user": "alice", "password": GOOD_PASSWORD}),
    )
    .await;
}

async fn settled_footprint(inv: &Invoker) -> Value {
    let began = Instant::now();
    loop {
        match footprint_if_connected(inv).await {
            Some(fp) if fp["filling"] == false => return fp,
            Some(_) | None => {}
        }
        assert!(
            began.elapsed() < SETTLED_WITHIN,
            "not connected or still filling after {SETTLED_WITHIN:?}"
        );
        tokio::time::sleep(ASK_AGAIN).await;
    }
}

async fn footprint_if_connected(inv: &Invoker) -> Option<Value> {
    match try_call_code(inv, &Origin::User, "market.get_footprint", footprint_ask()).await {
        Ok(fp) => Some(fp),
        Err(ToolErrorCode::Unavailable) => None,
        Err(code) => panic!("market.get_footprint: {code:?}"),
    }
}

async fn today_held_from_its_open(h: &RuntimeHandle, id: &InstrumentId) {
    let saved = h.state.market.hub().saved_trades().unwrap();
    let today = Contract::new(rithmic::CONNECTION_ID, id);
    let open = Timestamp::parse(TODAY_OPENED).unwrap().0;
    let forming = Timestamp::parse(UNSETTLED_FROM).unwrap().0;
    let began = Instant::now();
    loop {
        saved.settle();
        let missing = saved.store().missing(today.key(), open, forming).unwrap();
        if missing.is_empty() {
            return;
        }
        assert!(
            began.elapsed() < SETTLED_WITHIN,
            "today's prints are not all held after {SETTLED_WITHIN:?}: {missing:?}"
        );
        tokio::time::sleep(ASK_AGAIN).await;
    }
}

fn footprint_ask() -> Value {
    json!({"instrument": "NQ", "tf": "1m", "limit": 200})
}

async fn footprint(inv: &Invoker) -> Value {
    call_user(inv, "market.get_footprint", footprint_ask()).await
}

fn bars(fp: &Value) -> usize {
    fp["bars"].as_array().unwrap().len()
}

fn loading(fp: &Value) -> bool {
    let loaded = &fp["loaded"];
    fp["filling"] == true && loaded["held"].as_u64() < loaded["sessions"].as_u64()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_nq_footprint_shows_its_first_bars_within_seconds_and_a_second_open_asks_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let secrets = Secrets::in_memory();
    let replays = ReplayLog::default();
    let h = start(&data, &secrets, &replays).await;
    let inv = h.state.invoker.clone();
    call_user(
        &inv,
        "connections.add_rithmic",
        json!({"system": SYSTEM, "gateway": "Chicago Area", "user": "alice", "password": GOOD_PASSWORD}),
    )
    .await;

    let began = Instant::now();
    let mut first_bars = None;
    let mut answers = Vec::new();
    let settled = loop {
        let fp = footprint(&inv).await;
        if first_bars.is_none() && bars(&fp) > 0 {
            first_bars = Some(began.elapsed());
        }
        if fp["filling"] == false {
            break fp;
        }
        answers.push(fp);
        assert!(
            began.elapsed() < SETTLED_WITHIN,
            "still filling after {SETTLED_WITHIN:?}"
        );
        tokio::time::sleep(ASK_AGAIN).await;
    };
    let first_bars = first_bars.expect("the footprint drew bars");
    eprintln!(
        "first bars after {first_bars:?}, settled after {:?}, {} answers while loading, {} history requests",
        began.elapsed(),
        answers.len(),
        replays.requests()
    );
    assert!(
        first_bars < FIRST_BARS_WITHIN,
        "first bars after {first_bars:?}"
    );
    assert!(
        answers.iter().all(loading),
        "every answer before it settled says it is loading: {:?}",
        answers
            .iter()
            .map(|a| (&a["filling"], &a["loaded"]))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        settled["loaded"],
        json!({"sessions": 1, "held": 1, "refused": false}),
        "200 one-minute bars lie in today's session"
    );
    assert_eq!(bars(&settled), 200);
    let nq = replays.asked_bars()[0].0.clone();
    today_held_from_its_open(&h, &nq).await;
    let hub = h.state.market.hub();
    settle("the first open stops pulling", || hub.pulling(&nq), |p| !p).await;
    let forming = Timestamp::parse(UNSETTLED_FROM).unwrap().0;
    assert!(
        replays.asked().iter().any(|(_, _, to)| *to > forming),
        "today's newest prints came from a tick replay: {:?}",
        replays.asked()
    );
    let session_open = Timestamp::parse(TODAY_OPENED).unwrap().0;
    assert!(
        replays
            .asked()
            .iter()
            .all(|(_, from, _)| *from >= session_open),
        "nothing older than today's session was replayed: {:?}",
        replays.asked()
    );
    let asked = replays.requests();
    let again = footprint(&inv).await;
    assert_eq!(again["filling"], false);
    assert_eq!(bars(&again), 200);
    assert_eq!(
        replays.requests(),
        asked,
        "a second open asks nothing: ticks {:?} bars {:?}",
        replays.asked(),
        replays.asked_bars()
    );

    let pulled = call_user(&inv, "market.saved_trades", json!({})).await["pulled"].clone();
    assert_eq!(pulled[0]["source"], rithmic::CONNECTION_ID);
    assert_eq!(pulled[0]["today"]["requests"], asked);
    assert!(pulled[0]["today"]["bytes"].as_u64().unwrap() > 0);

    let (ticks_asked, bars_before_restart) = (replays.asked().len(), replays.asked_bars().len());
    h.shutdown().await.unwrap();
    let h = start(&data, &secrets, &replays).await;
    let inv = h.state.invoker.clone();
    let reopened = loop {
        if let Some(fp) = footprint_if_connected(&inv).await
            && fp["filling"] == false
            && bars(&fp) == 200
        {
            break fp;
        }
        assert!(began.elapsed() < 2 * SETTLED_WITHIN);
        tokio::time::sleep(ASK_AGAIN).await;
    };
    assert_eq!(reopened["loaded"], settled["loaded"]);
    assert_eq!(
        replays.asked().len(),
        ticks_asked,
        "after a restart the saved prints are not replayed again"
    );
    let unsettled = Timestamp::parse(UNSETTLED_FROM).unwrap().0;
    let bars_asked = replays.asked_bars();
    assert!(
        bars_asked[bars_before_restart..]
            .iter()
            .all(|(_, _, from, _)| *from >= unsettled),
        "after a restart only the minutes still forming are asked: {:?}",
        &bars_asked[bars_before_restart..]
    );
    let pulled = call_user(&inv, "market.saved_trades", json!({})).await["pulled"].clone();
    assert_eq!(
        pulled[0]["total"]["requests"],
        replays.requests(),
        "the count outlives the restart"
    );
    h.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_desk_showing_big_trades_saves_the_auto_sessions_once_signed_in_with_no_chart_open() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let secrets = Secrets::in_memory();
    let replays = ReplayLog::default();
    let h = start_serving(
        &data,
        &secrets,
        Serves {
            replay_pause: Duration::ZERO,
            replays: replays.clone(),
            ..Serves::default()
        },
    )
    .await;
    let inv = h.state.invoker.clone();
    connect(&inv).await;
    settle(
        "the default chart opens on the login",
        || {
            h.state
                .layouts
                .get(Some("default"))
                .is_ok_and(|l| l.charts.contains_key("chart-1"))
        },
        |placed| *placed,
    )
    .await;
    let chart = json!({"layoutId": "default", "tileId": "chart-1"});
    let with = |more: Value| {
        let mut input = chart.clone();
        input
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        input
    };
    call_user(&inv, "chart.set_symbol", with(json!({"instrument": "NQ"}))).await;
    call_user(&inv, "chart.add_layer", with(json!({"kind": "big_trades"}))).await;

    let saved = h.state.market.hub().saved_trades().unwrap();
    let cal = SessionCalendar::CmeEquityIndex;
    let model = [
        "2026-09-25",
        "2026-09-28",
        "2026-09-29",
        "2026-09-30",
        "2026-10-01",
    ]
    .map(|d| cal.session(d.parse().unwrap()).unwrap());
    let began = Instant::now();
    let nq = loop {
        saved.settle();
        let asked = replays.asked();
        if let Some((id, _, _)) = asked.first() {
            let held = Contract::new(rithmic::CONNECTION_ID, id);
            let whole = model.iter().all(|s| {
                saved
                    .store()
                    .missing(held.key(), s.open.0, s.close.0)
                    .unwrap()
                    .is_empty()
            });
            if whole {
                break id.clone();
            }
        }
        assert!(
            began.elapsed() < SETTLED_WITHIN,
            "Auto's five sessions are not saved after {SETTLED_WITHIN:?}: {asked:?}"
        );
        tokio::time::sleep(ASK_AGAIN).await;
    };
    assert!(nq.symbol().starts_with("NQ"), "{nq}");
    assert!(
        replays.asked_bars().is_empty(),
        "no chart asked for bars: {:?}",
        replays.asked_bars()
    );
    h.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refused_history_says_so_and_is_not_asked_again_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let secrets = Secrets::in_memory();
    let replays = ReplayLog::default();
    let h = start_with(&data, &secrets, &replays, true).await;
    let inv = h.state.invoker.clone();
    connect(&inv).await;
    let fp = settled_footprint(&inv).await;
    assert_eq!(
        fp["loaded"],
        json!({"sessions": 1, "held": 0, "refused": true}),
        "{}",
        fp["loaded"]
    );
    assert_eq!(bars(&fp), 0);
    let refused = replays.asked().len();
    assert!(refused > 0);
    h.shutdown().await.unwrap();

    let h = start_with(&data, &secrets, &replays, true).await;
    let inv = h.state.invoker.clone();
    let fp = settled_footprint(&inv).await;
    assert_eq!(fp["loaded"]["refused"], true);
    assert_eq!(
        replays.asked().len(),
        refused,
        "a span refused this session is not asked again after a restart: {:?}",
        &replays.asked()[refused..]
    );
    h.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_seconds_chart_is_built_from_stored_one_second_bars() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let secrets = Secrets::in_memory();
    let replays = ReplayLog::default();
    let h = start(&data, &secrets, &replays).await;
    let inv = h.state.invoker.clone();
    connect(&inv).await;
    let ask = json!({"instrument": "NQ", "tf": "15s", "limit": 300});
    let first = call_user(&inv, "market.get_candles", ask.clone()).await;
    let n = first["bars"].as_array().unwrap().len();
    assert!(n > 250, "{n} bars");
    let asked = replays.asked_bars();
    assert!(
        asked
            .iter()
            .all(|(_, tf, _, _)| *tf == tessera_core::Timeframe::S1),
        "seconds charts ask for one-second bars: {asked:?}"
    );
    let again = call_user(&inv, "market.get_candles", ask).await;
    assert_eq!(again["bars"], first["bars"]);
    let unsettled = Timestamp::parse(UNSETTLED_FROM).unwrap().0;
    let later = &replays.asked_bars()[asked.len()..];
    assert!(
        later
            .iter()
            .all(|(_, tf, from, _)| *tf == tessera_core::Timeframe::S1 && *from >= unsettled),
        "the second read is served from the stored one-second bars and asks only the forming minutes: {later:?}"
    );
    h.shutdown().await.unwrap();
}

async fn settled_answer(inv: &Invoker, tool: &str, ask: &Value) -> Value {
    let began = Instant::now();
    loop {
        match try_call(inv, &Origin::User, tool, ask.clone()).await {
            Ok(out) if out["filling"] != true && out["loading"] != true => return out,
            Ok(_) => {}
            Err(e) if e["code"] == json!(ToolErrorCode::Unavailable) => {}
            Err(e) => panic!("{tool}: {e}"),
        }
        assert!(
            began.elapsed() < SETTLED_WITHIN,
            "{tool} still loading after {SETTLED_WITHIN:?}"
        );
        tokio::time::sleep(ASK_AGAIN).await;
    }
}

fn flow_asks() -> [(&'static str, Value); 4] {
    [
        (
            "market.get_footprint",
            json!({"instrument": "NQ", "tf": "5m", "limit": 200, "rowTicks": 1}),
        ),
        (
            "market.get_footprint",
            json!({"instrument": "NQ", "tf": "15m", "limit": 200, "rowTicks": 4}),
        ),
        (
            "market.get_volume_profile",
            json!({"instrument": "NQ", "period": "session", "count": 2}),
        ),
        (
            "market.get_delta",
            json!({"instrument": "NQ", "tf": "15m", "limit": 200}),
        ),
    ]
}

fn without_print_order(mut v: Value) -> Value {
    match &mut v {
        Value::Object(o) => {
            for k in ["deltaHigh", "deltaLow"] {
                o.remove(k);
            }
            for k in ["firstPrint", "lastPrint"] {
                if let Some(t) = o.get(k).and_then(Value::as_i64) {
                    o.insert(k.into(), json!(t - t.rem_euclid(NANOS_PER_MINUTE)));
                }
            }
            for (_, x) in o.iter_mut() {
                *x = without_print_order(x.take());
            }
        }
        Value::Array(a) => {
            for x in a.iter_mut() {
                *x = without_print_order(x.take());
            }
        }
        _ => {}
    }
    v
}

async fn flow_of(serves: Serves) -> (Vec<Value>, ReplayLog) {
    let dir = tempfile::tempdir().unwrap();
    let replays = serves.replays.clone();
    let h = start_serving(&dir.path().join("data"), &Secrets::in_memory(), serves).await;
    let inv = h.state.invoker.clone();
    connect(&inv).await;
    let mut answers = Vec::new();
    for (tool, ask) in flow_asks() {
        answers.push(settled_answer(&inv, tool, &ask).await);
    }
    h.shutdown().await.unwrap();
    (answers, replays)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn footprints_profiles_and_cvd_from_profile_minutes_equal_the_ones_built_from_ticks() {
    let (from_ticks, tick_log) = flow_of(Serves {
        replay_pause: Duration::ZERO,
        profile_minutes: false,
        ..Serves::default()
    })
    .await;
    let (from_minutes, minute_log) = flow_of(Serves {
        replay_pause: Duration::ZERO,
        ..Serves::default()
    })
    .await;
    assert!(tick_log.asked_minutes().is_empty());
    assert!(!minute_log.asked_minutes().is_empty());
    for ((tool, _), (ticks, minutes)) in
        flow_asks().iter().zip(from_ticks.iter().zip(&from_minutes))
    {
        assert_eq!(
            without_print_order(minutes.clone()),
            without_print_order(ticks.clone()),
            "{tool} from profile minutes equals the one from ticks"
        );
    }
    assert_eq!(bars(&from_minutes[0]), 200);
    let session_open = Timestamp::parse(TODAY_OPENED).unwrap().0;
    let fifteens = from_minutes[1]["bars"].as_array().unwrap();
    assert!(
        fifteens.first().unwrap()["t"].as_i64().unwrap() < session_open,
        "the 15m footprint reaches into the session before today's"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_minutes_for_the_trade_date_in_progress_the_flow_equals_the_one_built_from_ticks() {
    let (from_ticks, _) = flow_of(Serves {
        replay_pause: Duration::ZERO,
        profile_minutes: false,
        ..Serves::default()
    })
    .await;
    let (refused, log) = flow_of(Serves {
        replay_pause: Duration::ZERO,
        minutes_in_progress: MinutesInProgress::Refused,
        ..Serves::default()
    })
    .await;
    for ((tool, _), (ticks, minutes)) in flow_asks().iter().zip(from_ticks.iter().zip(&refused)) {
        assert_eq!(
            without_print_order(minutes.clone()),
            without_print_order(ticks.clone()),
            "{tool} without today's minutes equals the one from ticks"
        );
    }
    let today_open = Timestamp::parse(TODAY_OPENED).unwrap().0;
    let asked_today = log
        .asked_minutes()
        .iter()
        .filter(|(_, _, to)| *to > today_open)
        .count();
    assert_eq!(asked_today, 1, "today's minutes are asked once");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn profile_minutes_are_asked_once_and_kept_across_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let secrets = Secrets::in_memory();
    let replays = ReplayLog::default();
    let serves = || Serves {
        replay_pause: Duration::ZERO,
        replays: replays.clone(),
        ..Serves::default()
    };
    let h = start_serving(&data, &secrets, serves()).await;
    let inv = h.state.invoker.clone();
    connect(&inv).await;
    let mut first = Vec::new();
    for (tool, ask) in flow_asks() {
        first.push(settled_answer(&inv, tool, &ask).await);
    }
    let asked = replays.asked_minutes();
    let mut spans: Vec<(i64, i64)> = asked.iter().map(|(_, f, t)| (*f, *t)).collect();
    spans.sort_unstable();
    assert!(
        spans.windows(2).all(|w| w[0].1 <= w[1].0),
        "no minute is asked twice: {spans:?}"
    );
    for (tool, ask) in flow_asks() {
        settled_answer(&inv, tool, &ask).await;
    }
    assert_eq!(
        replays.asked_minutes(),
        asked,
        "a second read asks no minutes"
    );
    h.shutdown().await.unwrap();

    let h = start_serving(&data, &secrets, serves()).await;
    let inv = h.state.invoker.clone();
    for ((tool, ask), before) in flow_asks().iter().zip(&first) {
        let again = settled_answer(&inv, tool, ask).await;
        assert_eq!(
            without_print_order(again),
            without_print_order(before.clone()),
            "{tool} reads back the same after a restart"
        );
    }
    assert_eq!(
        replays.asked_minutes(),
        asked,
        "after a restart the saved minutes are not asked again"
    );
    h.shutdown().await.unwrap();
}

fn saved_short_with_whole_coverage(data: &std::path::Path, id: &InstrumentId, hole: Span) {
    let store = TickStore::open_in_dir(data).unwrap();
    let contract = Contract::new(rithmic::CONNECTION_ID, id);
    let covered = store.covered(contract.key(), i64::MIN, i64::MAX).unwrap();
    let rows = store.read(contract.key(), i64::MIN, i64::MAX).unwrap();
    store.prune(contract.key(), 0, &BTreeSet::new()).unwrap();
    assert!(store.days(contract.key()).unwrap().is_empty());
    let short: Vec<TickRow> = rows.into_iter().filter(|r| !hole.contains(r.t)).collect();
    for span in covered {
        for (date, part) in by_trade_date(SessionCalendar::CmeEquityIndex, span) {
            store.write(contract.key(), date, &short, part).unwrap();
        }
    }
    assert_eq!(
        store.missing(contract.key(), hole.start, hole.end).unwrap(),
        Vec::<Span>::new()
    );
    assert!(
        store
            .read(contract.key(), hole.start, hole.end)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_hour_saved_short_under_whole_coverage_is_drawn_from_minutes_not_as_empty_bars() {
    let ask = json!({"instrument": "NQ", "tf": "5m", "limit": 200, "rowTicks": 1});
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let secrets = Secrets::in_memory();
    let first = ReplayLog::default();
    let h = start_serving(
        &data,
        &secrets,
        Serves {
            replay_pause: Duration::ZERO,
            profile_minutes: false,
            replays: first.clone(),
            ..Serves::default()
        },
    )
    .await;
    let inv = h.state.invoker.clone();
    connect(&inv).await;
    let whole = settled_answer(&inv, "market.get_footprint", &ask).await;
    let candles = json!({"instrument": "NQ", "tf": "5m", "limit": 200});
    settled_answer(&inv, "market.get_candles", &candles).await;
    let cvd = json!({"indicator": "delta", "instrument": "NQ", "tf": "5m", "limit": 200});
    let cvd_whole = call_user(&inv, "indicators.compute", cvd.clone()).await;
    let nq = first.asked()[0].0.clone();
    today_held_from_its_open(&h, &nq).await;
    h.shutdown().await.unwrap();

    let hole = Span::new(
        Timestamp::parse("2026-10-02T03:00:00-04:00").unwrap().0,
        Timestamp::parse("2026-10-02T04:00:00-04:00").unwrap().0,
    );
    saved_short_with_whole_coverage(&data, &nq, hole);

    let again = ReplayLog::default();
    let h = start_serving(
        &data,
        &secrets,
        Serves {
            replay_pause: Duration::ZERO,
            replays: again.clone(),
            ..Serves::default()
        },
    )
    .await;
    let inv = h.state.invoker.clone();
    let hour_of = |answer: &Value| -> Vec<(Value, Value)> {
        let plot = |key: &str| {
            answer["plots"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["key"] == key)
                .unwrap()["values"]
                .clone()
        };
        let (volume, delta) = (plot("volume"), plot("delta"));
        answer["time"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .filter(|(_, t)| hole.contains(t.as_i64().unwrap()))
            .map(|(i, _)| (volume[i].clone(), delta[i].clone()))
            .collect()
    };
    assert_eq!(hour_of(&cvd_whole).len(), 12);
    let began = Instant::now();
    loop {
        if let Ok(read) = try_call(&inv, &Origin::User, "indicators.compute", cvd.clone()).await {
            let hour = hour_of(&read);
            assert!(
                hour.iter().all(|(volume, _)| volume != &json!(0)),
                "the hour the saved prints miss is unknown until filled, never empty: {hour:?}"
            );
            if hour == hour_of(&cvd_whole) {
                break;
            }
        }
        assert!(
            began.elapsed() < SETTLED_WITHIN,
            "the CVD of the hour the saved prints miss never came back"
        );
        tokio::time::sleep(ASK_AGAIN).await;
    }
    let reopened = settled_answer(&inv, "market.get_footprint", &ask).await;
    let in_hole = |fp: &Value| -> Vec<Value> {
        fp["bars"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| hole.contains(b["t"].as_i64().unwrap()))
            .cloned()
            .collect()
    };
    assert_eq!(in_hole(&whole).len(), 12);
    assert_eq!(
        without_print_order(Value::Array(in_hole(&reopened))),
        without_print_order(Value::Array(in_hole(&whole))),
        "the hour the saved prints miss is drawn whole again"
    );
    assert_eq!(without_print_order(reopened), without_print_order(whole));
    let mut asked: Vec<Span> = again
        .asked_minutes()
        .iter()
        .map(|(_, from, to)| Span::new(*from, *to))
        .collect();
    asked.sort_by_key(|s| s.start);
    assert_eq!(
        tessera_store::ticks::holes(&asked, hole),
        Vec::<Span>::new(),
        "the hour comes from profile minutes: {asked:?}"
    );
    h.shutdown().await.unwrap();
}

const ORDER_FLOW_TF: &str = "5m";
const SWITCHED_TO: [&str; 3] = ["15m", "1m", ORDER_FLOW_TF];

fn order_flow_chart(tf: &str) -> Vec<(&'static str, Value)> {
    vec![
        (
            "market.get_candles",
            json!({"instrument": "NQ", "tf": tf, "limit": 1_500}),
        ),
        (
            "market.get_footprint",
            json!({"instrument": "NQ", "tf": tf, "limit": 200, "rowTicks": 1}),
        ),
        (
            "market.get_volume_profile",
            json!({"instrument": "NQ", "mode": "session", "sessions": 5, "rowTicks": 1, "maxRows": 500}),
        ),
        (
            "market.get_delta",
            json!({"instrument": "NQ", "tf": tf, "limit": 200}),
        ),
        (
            "market.get_trades",
            json!({"instrument": "NQ", "minSize": "auto", "aggregate": true, "limit": 1}),
        ),
        (
            "market.get_big_trades",
            json!({"instrument": "NQ", "limit": 5_000}),
        ),
    ]
}

struct Desk {
    client: common::Client,
    history: String,
}

async fn open_order_flow_chart(h: &RuntimeHandle, tf: &str) -> Desk {
    let desk = subscribe_order_flow_chart(h, tf).await;
    for (tool, ask) in order_flow_chart(tf) {
        settled_answer(&h.state.invoker, tool, &ask).await;
    }
    desk
}

async fn subscribe_order_flow_chart(h: &RuntimeHandle, tf: &str) -> Desk {
    let mut client = common::Client::new(h).await;
    let mut history = String::new();
    for (topic, params) in [
        ("market.bars", json!({"instrument": "NQ", "tf": tf})),
        ("market.history", json!({"instrument": "NQ", "tf": tf})),
        (
            "market.footprint",
            json!({"instrument": "NQ", "tf": tf, "rowTicks": 1}),
        ),
        ("market.trades", json!({"instruments": ["NQ"]})),
    ] {
        let sub = client
            .ok("subscribe", json!({"topic": topic, "params": params}))
            .await;
        if topic == "market.history" {
            history = sub["subscriptionId"].as_str().unwrap().to_owned();
        }
    }
    Desk { client, history }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Asked {
    ticks: usize,
    minutes: usize,
    bars: usize,
}

impl Asked {
    fn of(log: &ReplayLog) -> Self {
        Self {
            ticks: log.asked().len(),
            minutes: log.asked_minutes().len(),
            bars: log.asked_bars().len(),
        }
    }
}

struct HeldBefore {
    ticks: Vec<Span>,
    minutes: Vec<Span>,
}

fn held(h: &RuntimeHandle, id: &InstrumentId) -> HeldBefore {
    let saved = h.state.market.hub().saved_trades().unwrap();
    saved.settle();
    let contract = Contract::new(rithmic::CONNECTION_ID, id);
    let store = saved.store();
    HeldBefore {
        ticks: store.covered(contract.key(), i64::MIN, i64::MAX).unwrap(),
        minutes: store
            .minutes_covered(contract.key(), i64::MIN, i64::MAX)
            .unwrap(),
    }
}

fn overlapping(asked: &[(InstrumentId, i64, i64)], held: &[Span]) -> Vec<Span> {
    asked
        .iter()
        .map(|(_, from, to)| Span::new(*from, *to))
        .filter(|a| held.iter().any(|h| h.start < a.end && a.start < h.end))
        .collect()
}

async fn quiet(h: &RuntimeHandle, id: &InstrumentId, desk: &mut Desk) {
    let hub = h.state.market.hub();
    settle("the chart stops pulling", || hub.pulling(id), |p| !p).await;
    desk.client
        .event(&desk.history, |e| e["data"]["filling"] == false)
        .await;
    hub.saved_trades().unwrap().settle();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reopening_the_order_flow_chart_and_switching_timeframes_asks_nothing_already_saved() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let secrets = Secrets::in_memory();
    let replays = ReplayLog::default();
    let h = start_serving(
        &data,
        &secrets,
        Serves {
            replay_pause: Duration::ZERO,
            replays: replays.clone(),
            ..Serves::default()
        },
    )
    .await;
    connect(&h.state.invoker).await;

    let mut steps: Vec<(String, Asked)> = Vec::new();
    let mut desk = open_order_flow_chart(&h, ORDER_FLOW_TF).await;
    let nq = replays.asked_bars()[0].0.clone();
    quiet(&h, &nq, &mut desk).await;
    steps.push((format!("open {ORDER_FLOW_TF}"), Asked::of(&replays)));
    drop(desk);

    let unsettled = Timestamp::parse(UNSETTLED_FROM).unwrap().0;
    let mut again = Vec::new();
    for (step, tf) in std::iter::once(("reopen", ORDER_FLOW_TF))
        .chain(SWITCHED_TO.iter().map(|tf| ("switch to", *tf)))
    {
        let before = Asked::of(&replays);
        let held_before = held(&h, &nq);
        let mut desk = open_order_flow_chart(&h, tf).await;
        quiet(&h, &nq, &mut desk).await;
        drop(desk);
        let ticks = &replays.asked()[before.ticks..];
        let minutes = &replays.asked_minutes()[before.minutes..];
        let bars = &replays.asked_bars()[before.bars..];
        again.push((
            format!("{step} {tf}"),
            overlapping(ticks, &held_before.ticks),
            overlapping(minutes, &held_before.minutes),
            bars.iter()
                .filter(|(_, _, from, _)| *from < unsettled)
                .cloned()
                .collect::<Vec<_>>(),
        ));
        steps.push((format!("{step} {tf}"), Asked::of(&replays)));
    }

    eprintln!("History requests to the fake Rithmic gateway, NQ order-flow chart:");
    eprintln!(
        "  {:<14} {:>7} {:>8} {:>5}",
        "step", "ticks", "minutes", "bars"
    );
    let mut last = Asked::default();
    for (step, total) in &steps {
        eprintln!(
            "  {step:<14} {:>7} {:>8} {:>5}",
            total.ticks - last.ticks,
            total.minutes - last.minutes,
            total.bars - last.bars
        );
        last = *total;
    }
    for (step, ticks, minutes, settled_bars) in &again {
        assert!(
            ticks.is_empty(),
            "{step} asked prints already saved: {ticks:?}"
        );
        assert!(
            minutes.is_empty(),
            "{step} asked profile minutes already saved: {minutes:?}"
        );
        assert!(
            settled_bars.is_empty(),
            "{step} asked settled bars again: {settled_bars:?}"
        );
    }
    h.shutdown().await.unwrap();
}

fn asked_twice(asked: &[(InstrumentId, i64, i64)]) -> Vec<(Span, Span)> {
    let spans: Vec<Span> = asked.iter().map(|(_, f, t)| Span::new(*f, *t)).collect();
    spans
        .iter()
        .enumerate()
        .flat_map(|(i, a)| {
            spans[i + 1..]
                .iter()
                .filter(|b| a.start < b.end && b.start < a.end)
                .map(move |b| (*a, *b))
        })
        .collect()
}

fn print_requests(kind: &str, asked: &[(InstrumentId, i64, i64)], reopened_at: usize) {
    for (n, (_, from, to)) in asked.iter().enumerate() {
        let step = if n < reopened_at {
            "open, closed"
        } else {
            "reopen"
        };
        eprintln!(
            "  {step:<13} {kind:<8} {} .. {}",
            Timestamp(*from),
            Timestamp(*to)
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_the_order_flow_chart_mid_load_and_reopening_never_asks_a_range_twice() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let secrets = Secrets::in_memory();
    let replays = ReplayLog::default();
    let h = start_serving(
        &data,
        &secrets,
        Serves {
            replay_pause: THROTTLED,
            replays: replays.clone(),
            ..Serves::default()
        },
    )
    .await;
    connect(&h.state.invoker).await;
    h.state.market.hub().set_linger(Duration::ZERO);

    let desk = subscribe_order_flow_chart(&h, ORDER_FLOW_TF).await;
    settle(
        "the chart asks its first prints",
        || replays.asked().len(),
        |n| *n > 0,
    )
    .await;
    drop(desk);
    let closed_with = (replays.asked().len(), replays.asked_minutes().len());

    let mut desk = open_order_flow_chart(&h, ORDER_FLOW_TF).await;
    let nq = replays.asked_bars()[0].0.clone();
    quiet(&h, &nq, &mut desk).await;
    drop(desk);

    let (ticks, minutes) = (replays.asked(), replays.asked_minutes());
    eprintln!("History requests to the fake Rithmic gateway, NQ 5m closed mid-load and reopened:");
    print_requests("ticks", &ticks, closed_with.0);
    print_requests("minutes", &minutes, closed_with.1);
    let saved = h.state.market.hub().saved_trades().unwrap();
    saved.settle();
    let kept = Contract::new(rithmic::CONNECTION_ID, &nq);
    let answered_with_prints = |(again, _): &(Span, Span)| {
        saved
            .store()
            .missing(kept.key(), again.start, again.end)
            .unwrap()
            .is_empty()
    };
    let twice: Vec<(Span, Span)> = asked_twice(&ticks)
        .into_iter()
        .filter(answered_with_prints)
        .collect();
    assert_eq!(
        twice,
        vec![],
        "prints asked twice (a recent span answered with none is asked again by design)"
    );
    assert_eq!(asked_twice(&minutes), vec![], "profile minutes asked twice");
    h.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_composite_asks_its_sessions_together() {
    let dir = tempfile::tempdir().unwrap();
    let replays = ReplayLog::default();
    let h = start_serving(
        &dir.path().join("data"),
        &Secrets::in_memory(),
        Serves {
            replay_pause: THROTTLED,
            replays: replays.clone(),
            ..Serves::default()
        },
    )
    .await;
    let inv = h.state.invoker.clone();
    connect(&inv).await;
    let composite = settled_answer(
        &inv,
        "market.get_volume_profile",
        &json!({"instrument": "NQ", "mode": "composite", "period": "session", "count": 5}),
    )
    .await;
    assert_eq!(
        composite["loaded"],
        json!({"sessions": 5, "held": 5, "refused": false}),
        "{composite}"
    );
    let calendar = SessionCalendar::CmeEquityIndex;
    let sessions_in = |from: i64, to: i64| {
        by_trade_date(calendar, Span::new(from, to))
            .into_iter()
            .filter(|(date, part)| {
                calendar
                    .session(*date)
                    .is_some_and(|s| part.start <= s.open.0 && s.close.0 <= part.end)
            })
            .count()
    };
    let asked = replays.asked_minutes();
    assert_eq!(
        asked.len(),
        1,
        "five sessions, one still trading, take one ask: {asked:?}"
    );
    assert!(
        asked
            .iter()
            .any(|(_, from, to)| sessions_in(*from, *to) >= 4),
        "the finished sessions share the ask: {asked:?}"
    );
    h.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_profile_asked_to_wait_answers_once_a_session_is_whole() {
    let dir = tempfile::tempdir().unwrap();
    let secrets = Secrets::in_memory();
    let h = start_serving(
        &dir.path().join("data"),
        &secrets,
        Serves {
            replay_pause: Duration::from_secs(2),
            ..Serves::default()
        },
    )
    .await;
    let inv = h.state.invoker.clone();
    connect(&inv).await;
    let ask = json!({"instrument": "NQ", "count": 5, "waitMs": 30_000});
    let began = Instant::now();
    let out = loop {
        match try_call_code(
            &inv,
            &Origin::User,
            "market.get_volume_profile",
            ask.clone(),
        )
        .await
        {
            Ok(out) => break out,
            Err(ToolErrorCode::Unavailable) => tokio::time::sleep(ASK_AGAIN).await,
            Err(code) => panic!("market.get_volume_profile: {code:?}"),
        }
    };
    let whole = out["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["gaps"].as_array().is_none_or(Vec::is_empty))
        .count();
    assert!(whole >= 1, "no whole session in {out}");
    assert!(
        began.elapsed() < Duration::from_secs(25),
        "answered after {:?}, not when a session became whole",
        began.elapsed()
    );
    let asked_again = Instant::now();
    let again = call_user(
        &inv,
        "market.get_volume_profile",
        json!({"instrument": "NQ", "count": 5, "waitMs": 30_000, "knownWhole": whole - 1}),
    )
    .await;
    assert!(
        asked_again.elapsed() < Duration::from_secs(1),
        "a caller that holds fewer whole profiles than there are waited {:?} for {again}",
        asked_again.elapsed()
    );
    h.shutdown().await.unwrap();
}
