use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use parking_lot::Mutex;
use rithmic_rs::prost::Message as _;
use rithmic_rs::rti::{
    RequestLogin, RequestReferenceData, RequestResumeBars, RequestTickBarReplay,
    RequestVolumeProfileMinuteBars, ResponseHeartbeat, ResponseLogin, ResponseLogout,
    ResponseReferenceData, ResponseResumeBars, ResponseTickBarReplay,
    ResponseVolumeProfileMinuteBars,
};
use tessera_core::market::Aggressor;
use tessera_core::time::{NANOS_PER_MICRO, NANOS_PER_SEC, Timestamp};
use tessera_rithmic::{RithmicLogin, RithmicMarket, RithmicOptions};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

pub const ROWS_WITHOUT_RESUME: usize = 10_000;
pub const MINUTES_BEFORE_A_PAUSE: usize = 600;
pub const PRICE: f64 = 7_745.25;
pub const SILENT_STOP: usize = 500_000;
const SEND_BATCH: usize = 500;

pub type PrintsAt = Arc<dyn Fn(i64) -> u32 + Send + Sync>;

#[derive(Clone)]
pub struct Feed {
    pub prints_at: PrintsAt,
    pub first_answer: Duration,
    pub prints_per_sec: Option<f64>,
    pub silent_stop: usize,
    pub expired: &'static [&'static str],
    pub refuses_after_replays: Option<usize>,
}

impl Feed {
    pub fn print(second: i64, k: u32, of: u32) -> (Timestamp, Aggressor) {
        let usecs = i64::from(k) * 1_000_000 / i64::from(of.max(1));
        let aggressor = if (second + i64::from(k)) % 3 == 0 {
            Aggressor::Buy
        } else {
            Aggressor::Sell
        };
        (
            Timestamp(second * NANOS_PER_SEC + usecs * NANOS_PER_MICRO),
            aggressor,
        )
    }

    pub fn prints_between(&self, from: i64, to: i64) -> Vec<(Timestamp, Aggressor)> {
        (from..to)
            .flat_map(|s| {
                let n = (self.prints_at)(s);
                (0..n).map(move |k| Self::print(s, k, n))
            })
            .collect()
    }

    pub fn count_between(&self, from: i64, to: i64) -> u64 {
        (from..to).map(|s| u64::from((self.prints_at)(s))).sum()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Asked {
    pub template: i32,
    pub at: Instant,
    pub from: i64,
    pub to: i64,
    pub max_count: Option<i32>,
    pub resume: bool,
}

#[derive(Default)]
pub struct Seen {
    pub asked: Vec<Asked>,
    pub resumed: usize,
    pub answered: Vec<(Instant, usize)>,
    pub most_in_flight: usize,
}

pub struct Gateway {
    pub url: String,
    pub seen: Arc<Mutex<Seen>>,
}

fn frame(m: &impl rithmic_rs::prost::Message) -> Message {
    let body = m.encode_to_vec();
    let mut out = (body.len() as u32).to_be_bytes().to_vec();
    out.extend(body);
    Message::Binary(out.into())
}

fn replay_of(bytes: &[u8]) -> Option<RequestTickBarReplay> {
    RequestTickBarReplay::decode(bytes.get(4..)?)
        .ok()
        .filter(|r| r.template_id == 206)
}

fn profile_of(bytes: &[u8]) -> Option<RequestVolumeProfileMinuteBars> {
    RequestVolumeProfileMinuteBars::decode(bytes.get(4..)?)
        .ok()
        .filter(|r| r.template_id == 208)
}

fn resume_of(bytes: &[u8]) -> Option<RequestResumeBars> {
    RequestResumeBars::decode(bytes.get(4..)?)
        .ok()
        .filter(|r| r.template_id == 210)
}

fn served_rows(req: &RequestTickBarReplay, silent_stop: usize) -> usize {
    let asked = req.user_max_count.map(|c| usize::try_from(c).unwrap_or(0));
    let cap = if req.resume_bars == Some(true) {
        asked.unwrap_or(usize::MAX)
    } else {
        asked
            .unwrap_or(ROWS_WITHOUT_RESUME)
            .min(ROWS_WITHOUT_RESUME)
    };
    cap.min(silent_stop)
}

fn tick_row(req: &RequestTickBarReplay, second: i64, k: u32, of: u32) -> Message {
    let (ts, aggressor) = Feed::print(second, k, of);
    let bought = aggressor == Aggressor::Buy;
    let mut r = ResponseTickBarReplay::default();
    r.template_id = 207;
    r.user_msg = req.user_msg.clone();
    r.rq_handler_rp_code = vec!["0".into()];
    r.symbol = req.symbol.clone();
    r.exchange = req.exchange.clone();
    r.volume = Some(2);
    r.bid_volume = Some(if bought { 2 } else { 0 });
    r.ask_volume = Some(if bought { 0 } else { 2 });
    r.close_price = Some(7_745.25);
    let secs = i32::try_from(ts.0.div_euclid(NANOS_PER_SEC)).unwrap();
    let usecs = i32::try_from(ts.0.rem_euclid(NANOS_PER_SEC) / NANOS_PER_MICRO).unwrap();
    r.data_bar_ssboe = vec![secs, secs];
    r.data_bar_usecs = vec![usecs, usecs];
    frame(&r)
}

pub const EXPIRED_REFUSAL: [&str; 2] = ["7", "reference data not available"];

fn expired_refusal(req: &RequestTickBarReplay) -> Message {
    let mut end = ResponseTickBarReplay::default();
    end.template_id = 207;
    end.user_msg = req.user_msg.clone();
    end.rp_code = EXPIRED_REFUSAL.map(String::from).to_vec();
    frame(&end)
}

fn end_marker(req: &RequestTickBarReplay) -> Message {
    let mut end = ResponseTickBarReplay::default();
    end.template_id = 207;
    end.user_msg = req.user_msg.clone();
    end.rp_code = vec!["0".into()];
    frame(&end)
}

async fn stream_reply<S>(
    feed: &Feed,
    req: &RequestTickBarReplay,
    replays_before: usize,
    out: &mut S,
) -> Option<usize>
where
    S: futures::Sink<Message> + Unpin,
{
    tokio::time::sleep(feed.first_answer).await;
    let (from, to) = (
        i64::from(req.start_index.unwrap_or(0)),
        i64::from(req.finish_index.unwrap_or(0)),
    );
    let refused = req
        .symbol
        .as_deref()
        .is_some_and(|s| feed.expired.contains(&s))
        || feed
            .refuses_after_replays
            .is_some_and(|served| replays_before >= served);
    if refused {
        out.send(expired_refusal(req)).await.ok()?;
        return Some(0);
    }
    let most = served_rows(req, feed.silent_stop);
    let began = Instant::now();
    let mut sent = 0usize;
    'seconds: for second in from..=to {
        let n = (feed.prints_at)(second);
        for k in 0..n {
            if sent == most {
                break 'seconds;
            }
            out.feed(tick_row(req, second, k, n)).await.ok()?;
            sent += 1;
            if sent.is_multiple_of(SEND_BATCH) {
                out.flush().await.ok()?;
                if let Some(rate) = feed.prints_per_sec {
                    let due = began + Duration::from_secs_f64(sent as f64 / rate);
                    tokio::time::sleep_until(due.into()).await;
                }
            }
        }
    }
    out.send(end_marker(req)).await.ok()?;
    Some(sent)
}

fn minute_row(req: &RequestVolumeProfileMinuteBars, feed: &Feed, open: i64) -> Option<Message> {
    let prints = feed.prints_between(open, open + 60);
    if prints.is_empty() {
        return None;
    }
    let bought = |a: &Aggressor| *a == Aggressor::Buy;
    let buys = i32::try_from(prints.iter().filter(|(_, a)| bought(a)).count()).ok()?;
    let sells = i32::try_from(prints.len()).ok()? - buys;
    let mut r = ResponseVolumeProfileMinuteBars::default();
    r.template_id = 209;
    r.user_msg = req.user_msg.clone();
    r.rq_handler_rp_code = vec!["0".into()];
    r.symbol = req.symbol.clone();
    r.exchange = req.exchange.clone();
    r.marker = i32::try_from(open + 60).ok();
    r.num_trades = Some(prints.len() as u64);
    r.volume = Some(2 * prints.len() as u64);
    r.profile_price = vec![PRICE];
    r.profile_bid_volume = vec![2 * buys];
    r.profile_ask_volume = vec![2 * sells];
    r.profile_no_aggressor_volume = vec![0];
    r.profile_bid_aggressor_trades = vec![buys];
    r.profile_ask_aggressor_trades = vec![sells];
    r.profile_no_aggressor_trades = vec![0];
    Some(frame(&r))
}

fn profile_end(req: &RequestVolumeProfileMinuteBars, key: Option<String>) -> Message {
    let mut end = ResponseVolumeProfileMinuteBars::default();
    end.template_id = 209;
    end.user_msg = req.user_msg.clone();
    match key {
        Some(k) => end.request_key = Some(k),
        None => end.rp_code = vec!["0".into()],
    }
    frame(&end)
}

async fn await_resume<S>(
    out: &mut S,
    todo: &mut mpsc::UnboundedReceiver<Vec<u8>>,
    seen: &Mutex<Seen>,
    key: &str,
) -> Option<()>
where
    S: futures::Sink<Message> + Unpin,
{
    while let Some(bytes) = todo.recv().await {
        if let Some(r) = resume_of(&bytes) {
            if r.request_key.as_deref() != Some(key) {
                return None;
            }
            seen.lock().resumed += 1;
            let mut ack = ResponseResumeBars::default();
            ack.template_id = 211;
            ack.user_msg = r.user_msg;
            ack.rp_code = vec!["0".into()];
            out.send(frame(&ack)).await.ok()?;
            return Some(());
        }
        if let Some(reply) = session_reply(&bytes) {
            out.send(reply).await.ok()?;
        }
    }
    None
}

async fn stream_profile<S>(
    feed: &Feed,
    req: &RequestVolumeProfileMinuteBars,
    out: &mut S,
    todo: &mut mpsc::UnboundedReceiver<Vec<u8>>,
    seen: &Mutex<Seen>,
) -> Option<usize>
where
    S: futures::Sink<Message> + Unpin,
{
    tokio::time::sleep(feed.first_answer).await;
    let (from, to) = (
        i64::from(req.start_index.unwrap_or(0)),
        i64::from(req.finish_index.unwrap_or(0)),
    );
    let resumes = req.resume_bars == Some(true);
    let mut sent = 0usize;
    let mut open = from.div_euclid(60) * 60;
    while open + 60 <= to {
        if let Some(row) = minute_row(req, feed, open) {
            out.feed(row).await.ok()?;
            sent += 1;
            if !resumes && sent == ROWS_WITHOUT_RESUME {
                break;
            }
            if resumes && sent.is_multiple_of(MINUTES_BEFORE_A_PAUSE) {
                let key = format!("pause-{sent}");
                out.send(profile_end(req, Some(key.clone()))).await.ok()?;
                await_resume(out, todo, seen, &key).await?;
            }
        }
        open += 60;
    }
    out.send(profile_end(req, None)).await.ok()?;
    Some(sent)
}

fn session_reply(bytes: &[u8]) -> Option<Message> {
    let req = RequestLogin::decode(bytes.get(4..)?).ok()?;
    let user_msg = req.user_msg.clone();
    Some(match req.template_id {
        10 => {
            let mut r = ResponseLogin::default();
            r.template_id = 11;
            r.user_msg = user_msg;
            r.rp_code = vec!["0".into()];
            r.heartbeat_interval = Some(60.0);
            r.unique_user_id = Some("u".into());
            frame(&r)
        }
        12 => {
            let mut r = ResponseLogout::default();
            r.template_id = 13;
            r.user_msg = user_msg;
            r.rp_code = vec!["0".into()];
            frame(&r)
        }
        14 => {
            let asked = RequestReferenceData::decode(bytes.get(4..)?).ok()?;
            let mut r = ResponseReferenceData::default();
            r.template_id = 15;
            r.user_msg = user_msg;
            r.rp_code = vec!["0".into()];
            r.symbol = asked.symbol.clone();
            r.exchange = asked.exchange.clone();
            r.trading_symbol = asked.symbol;
            r.trading_exchange = asked.exchange;
            r.currency = Some("USD".into());
            r.min_qprice_change = Some(0.25);
            r.min_qprice_change_precision = Some(2);
            frame(&r)
        }
        18 => {
            let mut r = ResponseHeartbeat::default();
            r.template_id = 19;
            r.user_msg = user_msg;
            r.rp_code = vec!["0".into()];
            frame(&r)
        }
        _ => return None,
    })
}

impl Gateway {
    pub async fn start(feed: Feed) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let seen: Arc<Mutex<Seen>> = Arc::default();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let shared = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let (seen, in_flight, feed) =
                    (Arc::clone(&shared), Arc::clone(&in_flight), feed.clone());
                tokio::spawn(async move {
                    let Ok(ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    let (mut out, mut inbox) = ws.split();
                    let (jobs, mut todo) = mpsc::unbounded_channel::<Vec<u8>>();
                    let replier = {
                        let (seen, in_flight) = (Arc::clone(&seen), Arc::clone(&in_flight));
                        tokio::spawn(async move {
                            let mut replays = 0;
                            while let Some(bytes) = todo.recv().await {
                                if let Some(req) = profile_of(&bytes) {
                                    let Some(rows) =
                                        stream_profile(&feed, &req, &mut out, &mut todo, &seen)
                                            .await
                                    else {
                                        return;
                                    };
                                    in_flight.fetch_sub(1, Ordering::SeqCst);
                                    seen.lock().answered.push((Instant::now(), rows));
                                    continue;
                                }
                                if let Some(req) = replay_of(&bytes) {
                                    let Some(rows) =
                                        stream_reply(&feed, &req, replays, &mut out).await
                                    else {
                                        return;
                                    };
                                    replays += 1;
                                    in_flight.fetch_sub(1, Ordering::SeqCst);
                                    seen.lock().answered.push((Instant::now(), rows));
                                    continue;
                                }
                                if let Some(reply) = session_reply(&bytes)
                                    && out.send(reply).await.is_err()
                                {
                                    return;
                                }
                            }
                        })
                    };
                    while let Some(Ok(msg)) = inbox.next().await {
                        let Message::Binary(bytes) = msg else {
                            continue;
                        };
                        let asked = replay_of(&bytes)
                            .map(|r| {
                                (
                                    206,
                                    r.start_index,
                                    r.finish_index,
                                    r.user_max_count,
                                    r.resume_bars,
                                )
                            })
                            .or_else(|| {
                                profile_of(&bytes).map(|r| {
                                    (
                                        208,
                                        r.start_index,
                                        r.finish_index,
                                        r.user_max_count,
                                        r.resume_bars,
                                    )
                                })
                            });
                        if let Some((template, from, to, max_count, resume)) = asked {
                            let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                            let mut s = seen.lock();
                            s.most_in_flight = s.most_in_flight.max(now);
                            s.asked.push(Asked {
                                template,
                                at: Instant::now(),
                                from: i64::from(from.unwrap_or(0)),
                                to: i64::from(to.unwrap_or(0)),
                                max_count,
                                resume: resume == Some(true),
                            });
                        }
                        if jobs.send(bytes.to_vec()).is_err() {
                            break;
                        }
                    }
                    replier.abort();
                });
            }
        });
        Self { url, seen }
    }

    pub fn market(&self) -> Arc<RithmicMarket> {
        let login = RithmicLogin {
            user: "nobody".into(),
            password: "unused".into(),
            system_name: "Rithmic Test".into(),
            gateway_url: self.url.clone(),
        };
        let mut opts = RithmicOptions::for_system("Rithmic Test");
        opts.connect_timeout = Duration::from_secs(5);
        RithmicMarket::new(login, opts).unwrap()
    }
}
