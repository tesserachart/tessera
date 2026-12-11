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
}

impl Default for TickPace {
    fn default() -> Self {
        Self {
            prints_per_sec: SLOWEST_PRINTS_PER_SEC,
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
        fits.clamp(fewest.max(1), MOST_PRINTS_PER_REPLY)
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

#[derive(Debug)]
pub struct TickPager {
    todo: Vec<Window>,
}

impl TickPager {
    pub fn new(window: Window) -> Self {
        Self {
            todo: (!window.is_empty()).then_some(window).into_iter().collect(),
        }
    }

    pub fn next_window(&self) -> Option<Window> {
        self.todo.last().copied()
    }

    pub fn again(&mut self, window: Window) {
        self.todo.push(window);
    }

    pub fn judge(&mut self, rows: usize, cap: usize, seconds: Option<(i64, i64)>) -> TickVerdict {
        let Some(asked) = self.todo.pop() else {
            return TickVerdict::Stuck;
        };
        if rows < cap {
            return TickVerdict::Whole;
        }
        let Some((first, last)) = seconds.filter(|(first, last)| first + 1 < *last) else {
            return TickVerdict::Stuck;
        };
        let complete = Window {
            start: first + 1,
            end: last,
        };
        for rest in [
            Window {
                start: asked.start,
                end: complete.start,
            },
            Window {
                start: complete.end,
                end: asked.end,
            },
        ] {
            if !rest.is_empty() {
                self.todo.push(rest);
            }
        }
        TickVerdict::Complete(complete)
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

    fn replay(
        prints_at: &dyn Fn(i64) -> i64,
        asked: Window,
        cap: usize,
        newest: bool,
    ) -> (usize, Vec<(i64, i64)>) {
        let all: Vec<(i64, i64)> = (asked.start..=asked.end)
            .flat_map(|s| (0..prints_at(s)).map(move |k| (s, k)))
            .collect();
        let served = if newest {
            all[all.len().saturating_sub(cap)..].to_vec()
        } else {
            all.into_iter().take(cap).collect()
        };
        let rows = served.len();
        (
            rows,
            served.into_iter().filter(|p| p.0 < asked.end).collect(),
        )
    }

    fn pull(
        prints_at: &dyn Fn(i64) -> i64,
        window: Window,
        cap: usize,
        newest: bool,
    ) -> (Vec<(i64, i64)>, usize, usize) {
        let mut pager = TickPager::new(window);
        let (mut kept, mut asked, mut streamed) = (Vec::new(), 0, 0);
        while let Some(w) = pager.next_window() {
            asked += 1;
            let (rows, prints) = replay(prints_at, w, cap, newest);
            streamed += rows;
            let seconds = prints.first().zip(prints.last()).map(|(a, b)| (a.0, b.0));
            match pager.judge(rows, cap, seconds) {
                TickVerdict::Whole => kept.extend(prints),
                TickVerdict::Complete(c) => {
                    kept.extend(prints.into_iter().filter(|p| p.0 >= c.start && p.0 < c.end))
                }
                TickVerdict::Stuck => panic!("{w:?} stuck"),
            }
        }
        kept.sort_unstable();
        (kept, asked, streamed)
    }

    #[test]
    fn a_window_that_fits_one_reply_is_asked_once_and_kept_whole() {
        let busy = |s: i64| if s < 600 { 40 } else { 3 };
        let session = Window {
            start: 0,
            end: 3_600,
        };
        let (kept, asked, streamed) = pull(&busy, session, 1_000_000, false);
        assert_eq!(asked, 1);
        assert_eq!(kept.len(), 600 * 40 + 3_000 * 3);
        assert_eq!(
            streamed,
            kept.len() + 3,
            "the end second is asked and dropped"
        );
        assert_eq!(
            TickPager::new(Window { start: 5, end: 5 }).next_window(),
            None
        );
    }

    #[test]
    fn a_capped_reply_keeps_its_inner_seconds_from_either_end_and_asks_only_its_edges_again() {
        let busy = |s: i64| match s {
            0..600 => 40 + s % 7,
            600..3_000 => 2 + s % 3,
            _ => 25,
        };
        let session = Window {
            start: 0,
            end: 3_600,
        };
        let (want, ..) = pull(&busy, session, usize::MAX, false);
        for newest in [false, true] {
            let cap = 10_000;
            let (kept, asked, streamed) = pull(&busy, session, cap, newest);
            assert_eq!(kept, want, "every print once, whichever end the cap keeps");
            assert!(asked <= 2 * want.len().div_ceil(cap) + 1, "{asked} replies");
            let again = streamed - want.len();
            assert!(
                again <= asked * 2 * 47,
                "{again} prints asked twice over {asked} replies"
            );
        }
    }

    #[test]
    fn two_seconds_that_hold_a_whole_reply_are_refused_rather_than_cut() {
        let mut pager = TickPager::new(Window { start: 0, end: 10 });
        assert_eq!(pager.judge(500, 500, Some((3, 4))), TickVerdict::Stuck);
        let mut pager = TickPager::new(Window { start: 0, end: 10 });
        assert_eq!(pager.judge(500, 500, None), TickVerdict::Stuck);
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
