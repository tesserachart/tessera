//! A Rithmic time-bar replay returns at most 10,000 rows and says nothing when it stops there.
//! Rithmic's intraday time bars are aligned to the clock.

use std::collections::VecDeque;
use std::time::Duration;

use rithmic_rs::TimeBarType;
use tessera_core::market::Bar;
use tessera_core::session::SessionCalendar;
use tessera_core::time::{NANOS_PER_DAY, NANOS_PER_SEC, Timestamp};
use tessera_core::timeframe::{TimeUnit, Timeframe};
use tessera_market::aggregate::aggregate;

use crate::map::BarUnit;

pub const MAX_ROWS_PER_PAGE: usize = 10_000;

pub const TARGET_ROWS_PER_PAGE: i64 = 9_000;

pub const LONG_PULL_ROWS: i64 = 30_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BarPlan {
    pub bar_type: TimeBarType,
    pub period: i32,
    pub unit: BarUnit,
}

impl BarPlan {
    pub fn for_timeframe(tf: Timeframe) -> Self {
        let aligned = |count: u32| gcd(count, 60) as i32;
        match tf.unit() {
            TimeUnit::Second => {
                let period = aligned(tf.count());
                BarPlan {
                    bar_type: TimeBarType::SecondBar,
                    period,
                    unit: BarUnit::Seconds(i64::from(period)),
                }
            }
            TimeUnit::Minute | TimeUnit::Hour => {
                let period = aligned(tf.minutes() as u32);
                BarPlan {
                    bar_type: TimeBarType::MinuteBar,
                    period,
                    unit: BarUnit::Seconds(i64::from(period) * 60),
                }
            }
            TimeUnit::Day => BarPlan {
                bar_type: TimeBarType::DailyBar,
                period: 1,
                unit: BarUnit::Days,
            },
        }
    }

    pub fn bar_secs(&self) -> i64 {
        match self.unit {
            BarUnit::Seconds(s) => s,
            BarUnit::Days => NANOS_PER_DAY / NANOS_PER_SEC,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub start: i64,
    pub end: i64,
}

impl Window {
    pub fn len(&self) -> i64 {
        self.end - self.start
    }

    pub fn is_empty(&self) -> bool {
        self.end <= self.start
    }

    pub fn split(&self, bar_secs: i64) -> Option<(Window, Window)> {
        let bars = self.len() / bar_secs.max(1);
        if bars < 2 {
            return None;
        }
        let mid = self.start + (bars / 2) * bar_secs;
        Some((
            Window {
                start: self.start,
                end: mid,
            },
            Window {
                start: mid,
                end: self.end,
            },
        ))
    }
}

pub fn pages(window: Window, bar_secs: i64) -> Vec<Window> {
    let span = TARGET_ROWS_PER_PAGE * bar_secs.max(1);
    let mut out = Vec::new();
    let mut start = window.start;
    while start < window.end {
        let end = (start + span).min(window.end);
        out.push(Window { start, end });
        start = end;
    }
    out
}

pub fn max_rows(window: Window, bar_secs: i64) -> i64 {
    window.len().max(0) / bar_secs.max(1)
}

pub fn check_long_pull(rows: i64, now: Timestamp) -> Result<(), String> {
    if rows > LONG_PULL_ROWS && SessionCalendar::UsEquities.is_rth(now) {
        return Err(format!(
            "this history pull needs up to {rows} rows; pulls over {LONG_PULL_ROWS} run outside \
             US cash hours (after 16:00 ET)"
        ));
    }
    Ok(())
}

#[derive(Debug)]
pub struct Pager {
    queue: VecDeque<Window>,
    bar_secs: i64,
    pub splits: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PageVerdict {
    Keep,
    Split,
    KeepCapped,
}

impl Pager {
    pub fn new(window: Window, bar_secs: i64) -> Self {
        Self {
            queue: pages(window, bar_secs).into(),
            bar_secs,
            splits: 0,
        }
    }

    pub fn next_window(&mut self) -> Option<Window> {
        self.queue.pop_front()
    }

    pub fn judge(&mut self, window: Window, rows: usize) -> PageVerdict {
        if rows < MAX_ROWS_PER_PAGE {
            return PageVerdict::Keep;
        }
        match window.split(self.bar_secs) {
            Some((a, b)) => {
                self.queue.push_front(b);
                self.queue.push_front(a);
                self.splits += 1;
                PageVerdict::Split
            }
            None => PageVerdict::KeepCapped,
        }
    }
}

pub const REPLY_STREAMS: Duration = tessera_market::line::FOREGROUND_TURN;

pub const TICK_REPLY_DEADLINE: Duration = Duration::from_secs(45);

pub const SLOWEST_PRINTS_PER_SEC: f64 = 9_000.0;

pub const FEWEST_PRINTS_PER_REPLY: usize = 20_000;

pub const MOST_PRINTS_PER_REPLY: usize = 450_000;

const PACE_SAMPLE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TickPace {
    prints_per_sec: f64,
    server_cut_at: Option<usize>,
    proven_whole_up_to: usize,
}

impl Default for TickPace {
    fn default() -> Self {
        Self {
            prints_per_sec: SLOWEST_PRINTS_PER_SEC,
            server_cut_at: None,
            proven_whole_up_to: 0,
        }
    }
}

impl TickPace {
    pub fn reply_cap(&self) -> usize {
        self.reply_cap_within(REPLY_STREAMS)
    }

    pub fn reply_cap_within(&self, turn: Duration) -> usize {
        let share = turn.as_secs_f64() / REPLY_STREAMS.as_secs_f64();
        let fewest = (FEWEST_PRINTS_PER_REPLY as f64 * share) as usize;
        let fits = (self.prints_per_sec * turn.as_secs_f64()) as usize;
        let paced = fits.clamp(fewest.max(1), MOST_PRINTS_PER_REPLY);
        self.server_cut_at.map_or(paced, |cut| paced.min(cut))
    }

    pub fn server_cut_at(&self) -> Option<usize> {
        self.server_cut_at
    }

    fn full_at(&self, cap: usize) -> usize {
        self.server_cut_at.map_or(cap, |cut| cap.min(cut))
    }

    fn known_whole(&self, rows: usize) -> bool {
        self.server_cut_at.is_some() || rows <= self.proven_whole_up_to
    }

    fn learn(&mut self, rows: usize, cut: bool) {
        if cut {
            self.server_cut_at = Some(self.server_cut_at.map_or(rows, |c| c.min(rows)));
        } else {
            self.proven_whole_up_to = self.proven_whole_up_to.max(rows);
        }
    }

    pub fn answered(&mut self, prints: usize, took: Duration) {
        if took >= PACE_SAMPLE {
            self.prints_per_sec = prints as f64 / took.as_secs_f64();
        }
    }

    pub fn timed_out(&mut self) {
        self.prints_per_sec /= 2.0;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TickVerdict {
    Whole,
    Complete(Window),
    Stuck,
}

#[derive(Clone, Copy, Debug)]
pub struct TickAnswer<'a> {
    pub rows: usize,
    pub cap: usize,
    pub seconds: &'a [i64],
    pub reached_end: bool,
}

#[derive(Clone, Copy, Debug)]
struct TailCheck {
    reply_rows: usize,
    prints_in_first_second: usize,
}

#[derive(Clone, Copy, Debug)]
struct TickAsk {
    window: Window,
    tail_check: Option<TailCheck>,
}

#[derive(Debug)]
pub struct TickPager {
    todo: Vec<TickAsk>,
}

impl TickPager {
    pub fn new(window: Window) -> Self {
        Self {
            todo: (!window.is_empty())
                .then_some(TickAsk {
                    window,
                    tail_check: None,
                })
                .into_iter()
                .collect(),
        }
    }

    pub fn next_window(&self) -> Option<Window> {
        self.todo.last().map(|a| a.window)
    }

    pub fn again(&mut self, window: Window) {
        self.todo.push(TickAsk {
            window,
            tail_check: None,
        });
    }

    pub fn judge(&mut self, pace: &mut TickPace, reply: TickAnswer<'_>) -> TickVerdict {
        let TickAnswer {
            rows,
            cap,
            seconds,
            reached_end,
        } = reply;
        let Some(TickAsk {
            window: asked,
            tail_check,
        }) = self.todo.pop()
        else {
            return TickVerdict::Stuck;
        };
        if let Some(c) = tail_check {
            pace.learn(c.reply_rows, seconds.len() > c.prints_in_first_second);
        }
        if rows >= pace.full_at(cap) {
            return self.keep_whole_seconds(asked, seconds);
        }
        if reached_end {
            pace.learn(rows, false);
            return TickVerdict::Whole;
        }
        let Some(&last) = seconds.last() else {
            return TickVerdict::Whole;
        };
        if pace.known_whole(rows) {
            return TickVerdict::Whole;
        }
        let tail = Window {
            start: last,
            end: asked.end,
        };
        self.todo.push(TickAsk {
            window: tail,
            tail_check: Some(TailCheck {
                reply_rows: rows,
                prints_in_first_second: seconds.iter().rev().take_while(|s| **s == last).count(),
            }),
        });
        TickVerdict::Complete(Window {
            start: asked.start,
            end: last,
        })
    }

    fn keep_whole_seconds(&mut self, asked: Window, seconds: &[i64]) -> TickVerdict {
        let Some(&last) = seconds.last().filter(|last| **last > asked.start) else {
            return TickVerdict::Stuck;
        };
        self.todo.push(TickAsk {
            window: Window {
                start: last,
                end: asked.end,
            },
            tail_check: None,
        });
        TickVerdict::Complete(Window {
            start: asked.start,
            end: last,
        })
    }
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

pub fn finish(
    mut bars: Vec<Bar>,
    tf: Timeframe,
    calendar: SessionCalendar,
    from: Option<Timestamp>,
    to: Option<Timestamp>,
    limit: Option<usize>,
    rth_only: bool,
) -> Vec<Bar> {
    bars.sort_by_key(|b| b.t);
    bars.dedup_by_key(|b| b.t);
    if rth_only && !tf.is_session() {
        bars.retain(|b| calendar.is_rth(b.t));
    }
    let mut out = if tf == Timeframe::D1 {
        bars
    } else {
        aggregate(&bars, tf, calendar)
    };
    out.retain(|b| from.is_none_or(|f| b.t >= f) && to.is_none_or(|t| b.t <= t));
    if let Some(n) = limit
        && out.len() > n
    {
        out.drain(..out.len() - n);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tessera_core::money::{Price, Qty};

    #[test]
    fn plans_match_tessera_buckets() {
        assert_eq!(BarPlan::for_timeframe(Timeframe::M5).period, 5);
        assert_eq!(BarPlan::for_timeframe(Timeframe::H4).period, 60);
        assert_eq!(BarPlan::for_timeframe(Timeframe::S1).bar_secs(), 1);
        assert_eq!(BarPlan::for_timeframe(Timeframe::D1).unit, BarUnit::Days);
        let plan = |s: &str| BarPlan::for_timeframe(s.parse().unwrap());
        assert_eq!(plan("15s").period, 15);
        assert_eq!(plan("15s").bar_type, TimeBarType::SecondBar);
        assert_eq!(
            plan("7s").period,
            1,
            "7s buckets start at the session anchor"
        );
        assert_eq!(plan("45s").period, 15);
        assert_eq!(plan("7m").period, 1);
        assert_eq!(plan("90m").period, 30);
        assert_eq!(plan("3h").period, 60);
        assert_eq!(plan("2D").unit, BarUnit::Days);
    }

    #[test]
    fn pages_stay_under_the_cap() {
        let two_days = Window {
            start: 0,
            end: 2 * 86_400,
        };
        assert_eq!(pages(two_days, 60), vec![two_days]);
        let ten = Window {
            start: 0,
            end: 10 * 86_400,
        };
        let p = pages(ten, 60);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].end, 9_000 * 60);
        assert_eq!(p[1].start, p[0].end);
        assert_eq!(p[1].end, ten.end);
        assert!(p.iter().all(|w| max_rows(*w, 60) <= TARGET_ROWS_PER_PAGE));
    }

    #[test]
    fn a_full_page_is_split_and_asked_again() {
        let w = Window {
            start: 0,
            end: 9_000,
        };
        let mut pager = Pager::new(w, 1);
        let first = pager.next_window().unwrap();
        assert_eq!(pager.judge(first, 9_999), PageVerdict::Keep);
        let mut pager = Pager::new(w, 1);
        let first = pager.next_window().unwrap();
        assert_eq!(pager.judge(first, MAX_ROWS_PER_PAGE), PageVerdict::Split);
        assert_eq!(
            pager.next_window(),
            Some(Window {
                start: 0,
                end: 4_500
            })
        );
        assert_eq!(
            pager.next_window(),
            Some(Window {
                start: 4_500,
                end: 9_000
            })
        );
        assert_eq!(pager.next_window(), None);
        let one = Window { start: 0, end: 1 };
        assert_eq!(pager.judge(one, MAX_ROWS_PER_PAGE), PageVerdict::KeepCapped);
        assert_eq!(pager.splits, 1);
    }

    struct Server<'a> {
        prints_at: &'a dyn Fn(i64) -> i64,
        stops_after: usize,
    }

    impl<'a> Server<'a> {
        fn whole(prints_at: &'a dyn Fn(i64) -> i64) -> Self {
            Self {
                prints_at,
                stops_after: usize::MAX,
            }
        }

        fn replay(&self, asked: Window, cap: usize) -> (usize, bool, Vec<(i64, i64)>) {
            let all: Vec<(i64, i64)> = (asked.start..=asked.end)
                .flat_map(|s| (0..(self.prints_at)(s)).map(move |k| (s, k)))
                .collect();
            let served: Vec<(i64, i64)> = all.into_iter().take(cap.min(self.stops_after)).collect();
            let rows = served.len();
            let reached_end = served.last().is_some_and(|p| p.0 >= asked.end);
            (
                rows,
                reached_end,
                served.into_iter().filter(|p| p.0 < asked.end).collect(),
            )
        }
    }

    struct Pulled {
        kept: Vec<(i64, i64)>,
        asked: usize,
        streamed: usize,
    }

    fn pull(server: &Server<'_>, pace: &mut TickPace, window: Window, cap: usize) -> Pulled {
        let mut pager = TickPager::new(window);
        let mut out = Pulled {
            kept: Vec::new(),
            asked: 0,
            streamed: 0,
        };
        while let Some(w) = pager.next_window() {
            out.asked += 1;
            let cap = pace.full_at(cap);
            let (rows, reached_end, prints) = server.replay(w, cap);
            out.streamed += rows;
            let seconds: Vec<i64> = prints.iter().map(|p| p.0).collect();
            let answer = TickAnswer {
                rows,
                cap,
                seconds: &seconds,
                reached_end,
            };
            match pager.judge(pace, answer) {
                TickVerdict::Whole => out.kept.extend(prints),
                TickVerdict::Complete(c) => out
                    .kept
                    .extend(prints.into_iter().filter(|p| p.0 >= c.start && p.0 < c.end)),
                TickVerdict::Stuck => panic!("{w:?} stuck"),
            }
        }
        out.kept.sort_unstable();
        out
    }

    fn every_print(prints_at: &dyn Fn(i64) -> i64, window: Window) -> Vec<(i64, i64)> {
        (window.start..window.end)
            .flat_map(|s| (0..prints_at(s)).map(move |k| (s, k)))
            .collect()
    }

    #[test]
    fn a_reply_that_runs_into_its_end_second_is_asked_once_and_kept_whole() {
        let busy = |s: i64| if s < 600 { 40 } else { 3 };
        let session = Window {
            start: 0,
            end: 3_600,
        };
        let mut pace = TickPace::default();
        let got = pull(&Server::whole(&busy), &mut pace, session, 1_000_000);
        assert_eq!(got.kept, every_print(&busy, session));
        assert_eq!(got.asked, 1);
        assert_eq!(
            got.streamed,
            got.kept.len() + 3,
            "the end second is asked and dropped"
        );
        assert_eq!(
            TickPager::new(Window { start: 5, end: 5 }).next_window(),
            None
        );
    }

    #[test]
    fn a_capped_reply_keeps_its_whole_seconds_and_asks_again_only_from_its_last_one() {
        let busy = |s: i64| match s {
            0..600 => 40 + s % 7,
            600..3_000 => 2 + s % 3,
            _ => 25,
        };
        let session = Window {
            start: 0,
            end: 3_600,
        };
        let want = every_print(&busy, session);
        let cap = 10_000;
        let server = Server {
            prints_at: &busy,
            stops_after: usize::MAX,
        };
        let mut pace = TickPace::default();
        pace.learn(want.len(), false);
        let got = pull(&server, &mut pace, session, cap);
        assert_eq!(got.kept, want, "every print once");
        assert!(
            got.asked <= want.len().div_ceil(cap) + 1,
            "{} replies for {} prints",
            got.asked,
            want.len()
        );
        let again = got.streamed - want.len();
        assert!(
            again <= got.asked * 47,
            "{again} prints asked twice over {} replies",
            got.asked
        );
    }

    #[test]
    fn a_server_that_stops_each_reply_below_our_cap_still_yields_every_print_once() {
        let rth = |s: i64| 20 + (s * 7) % 31;
        let session = Window {
            start: 0,
            end: 23_400,
        };
        let want = every_print(&rth, session);
        let server = Server {
            prints_at: &rth,
            stops_after: 40_000,
        };
        let mut pace = TickPace::default();
        let cap = pace.reply_cap();
        assert_eq!(cap, 90_000);
        let got = pull(&server, &mut pace, session, cap);
        assert_eq!(got.kept.len(), want.len());
        assert_eq!(got.kept, want);
        assert_eq!(pace.server_cut_at(), Some(40_000));
        assert_eq!(pace.reply_cap(), 40_000);
        assert!(
            got.asked <= want.len().div_ceil(40_000) + 2,
            "{} replies for {} prints",
            got.asked,
            want.len()
        );
    }

    #[test]
    fn a_reply_cut_inside_its_last_second_is_not_kept_whole() {
        let flat = |_: i64| 10;
        let window = Window { start: 0, end: 100 };
        let server = Server {
            prints_at: &flat,
            stops_after: 995,
        };
        let mut pace = TickPace::default();
        let got = pull(&server, &mut pace, window, 5_000);
        assert_eq!(got.kept, every_print(&flat, window));
        assert_eq!(pace.server_cut_at(), Some(995));
    }

    #[test]
    fn a_reply_the_server_sent_whole_teaches_that_smaller_ones_need_no_check() {
        let quiet = |s: i64| i64::from(s % 60 == 7);
        let hour = Window {
            start: 0,
            end: 3_600,
        };
        let mut pace = TickPace::default();
        let first = pull(&Server::whole(&quiet), &mut pace, hour, 90_000);
        assert_eq!(first.kept, every_print(&quiet, hour));
        assert_eq!(first.asked, 2);
        assert_eq!(pace.server_cut_at(), None);
        let half = Window {
            start: 0,
            end: 1_800,
        };
        assert_eq!(
            pull(&Server::whole(&quiet), &mut pace, half, 90_000).asked,
            1
        );
    }

    #[test]
    fn a_reply_that_fills_only_its_first_second_is_refused_rather_than_cut() {
        let mut pace = TickPace::default();
        let full = |seconds| TickAnswer {
            rows: 500,
            cap: 500,
            seconds,
            reached_end: false,
        };
        let mut pager = TickPager::new(Window { start: 3, end: 10 });
        assert_eq!(pager.judge(&mut pace, full(&[3; 500])), TickVerdict::Stuck);
        let mut pager = TickPager::new(Window { start: 0, end: 10 });
        assert_eq!(pager.judge(&mut pace, full(&[])), TickVerdict::Stuck);
        let two: Vec<i64> = [3; 250].into_iter().chain([4; 250]).collect();
        let mut pager = TickPager::new(Window { start: 0, end: 10 });
        assert_eq!(
            pager.judge(&mut pace, full(&two)),
            TickVerdict::Complete(Window { start: 0, end: 4 })
        );
        assert_eq!(pager.next_window(), Some(Window { start: 4, end: 10 }));
    }

    #[test]
    fn a_reply_is_sized_to_what_the_feed_streams_well_inside_the_heartbeat() {
        let mut pace = TickPace::default();
        assert_eq!(pace.reply_cap(), 90_000);
        pace.answered(300_000, Duration::from_secs(20));
        assert_eq!(pace.reply_cap(), 150_000);
        pace.answered(10, Duration::from_millis(200));
        assert_eq!(
            pace.reply_cap(),
            150_000,
            "a short reply says little of the pace"
        );
        pace.timed_out();
        assert_eq!(pace.reply_cap(), 75_000);
        pace.answered(10_000_000, Duration::from_secs(10));
        assert_eq!(pace.reply_cap(), MOST_PRINTS_PER_REPLY);
        pace.answered(2_000, Duration::from_secs(10));
        assert_eq!(pace.reply_cap(), FEWEST_PRINTS_PER_REPLY);
        assert!(
            REPLY_STREAMS * 4 < TICK_REPLY_DEADLINE,
            "a reply four times slower than planned still lands"
        );
    }

    #[test]
    fn long_pulls_wait_for_the_cash_close() {
        let midday = Timestamp::parse("2026-10-07T12:00:00-04:00").unwrap();
        let evening = Timestamp::parse("2026-10-07T18:30:00-04:00").unwrap();
        assert!(check_long_pull(2_880, midday).is_ok());
        assert!(check_long_pull(LONG_PULL_ROWS + 1, midday).is_err());
        assert!(check_long_pull(LONG_PULL_ROWS + 1, evening).is_ok());
    }

    #[test]
    fn finish_dedups_aggregates_and_limits() {
        let t0 = Timestamp::parse("2026-10-07T10:00:00-04:00").unwrap();
        let bar = |i: i64| {
            let mut b = Bar::flat(
                t0.add_nanos(i * 60 * NANOS_PER_SEC),
                Price::from(100 + i),
                Qty::from(1),
            );
            b.h = Price::from(101 + i);
            b
        };
        let mut bars: Vec<Bar> = (0..10).map(bar).collect();
        bars.push(bar(3));
        bars.reverse();
        let out = finish(
            bars,
            Timeframe::M5,
            SessionCalendar::CmeEquityIndex,
            None,
            None,
            Some(1),
            false,
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].t, t0.add_nanos(5 * 60 * NANOS_PER_SEC));
        assert_eq!(out[0].v, Qty::from(5));
        assert_eq!(out[0].h, Price::from(110));
    }
}
