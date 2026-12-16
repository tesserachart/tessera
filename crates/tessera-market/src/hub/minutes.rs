use std::collections::HashMap;
use std::sync::{Arc, Weak};

use parking_lot::Mutex;
use tessera_core::market::Trade;
use tessera_core::profile_minute::{ProfileMinute, minute_after, minute_of};
use tessera_core::time::NANOS_PER_HOUR;
use tessera_core::{InstrumentId, Timestamp};
use tessera_store::ticks::{Span, holes};

use super::disk::Disk;
use super::gaps::session_parts;
use super::{Flow, MarketHub, Pulls, Read, disk_of, once_served};
use crate::line::{self, Priority};
use crate::provider::{MarketError, TradesRequest};
use crate::router::MarketRouter;
use crate::saved::{Contract, by_trade_date};

pub const FIRST_MINUTE_ASK: i64 = 3 * NANOS_PER_HOUR;
pub const MINUTE_ASK: i64 = 24 * NANOS_PER_HOUR;

#[derive(Clone, Copy, Debug)]
pub enum FlowPiece<'a> {
    Print(&'a Trade),
    Minute(&'a ProfileMinute),
}

#[derive(Debug, Default)]
pub(crate) struct MinuteFills(Mutex<HashMap<Contract, Arc<Mutex<Fill>>>>);

impl MinuteFills {
    fn of(&self, contract: &Contract) -> Arc<Mutex<Fill>> {
        Arc::clone(self.0.lock().entry(contract.clone()).or_default())
    }
}

#[derive(Debug, Default)]
struct Fill {
    wanted: Vec<Span>,
    behind: Vec<Span>,
    asking: Option<Span>,
    by_ticks: Vec<Span>,
    through: Option<i64>,
    running: bool,
    asks: u32,
}

fn sorted_union(spans: impl IntoIterator<Item = Span>) -> Vec<Span> {
    let mut all: Vec<Span> = spans.into_iter().filter(|s| !s.is_empty()).collect();
    all.sort_by_key(|s| s.start);
    let mut out: Vec<Span> = Vec::with_capacity(all.len());
    for s in all {
        match out.last_mut() {
            Some(last) if last.end >= s.start => last.end = last.end.max(s.end),
            _ => out.push(s),
        }
    }
    out
}

fn minus(spans: &[Span], cut: &[Span]) -> Vec<Span> {
    spans.iter().flat_map(|s| holes(cut, *s)).collect()
}

fn within(spans: &[Span], part: Span) -> Vec<Span> {
    spans
        .iter()
        .map(|s| Span::new(s.start.max(part.start), s.end.min(part.end)))
        .filter(|s| !s.is_empty())
        .collect()
}

impl Fill {
    fn ticks_only(&self) -> Vec<Span> {
        let after = self.through.map(|t| Span::new(t, i64::MAX));
        sorted_union(self.by_ticks.iter().copied().chain(after))
    }

    fn want(&mut self, spans: &[Span], rank: Priority) -> bool {
        let skip = sorted_union(self.ticks_only().into_iter().chain(self.asking));
        let fresh = minus(spans, &skip);
        if rank == Priority::Background {
            let fresh = minus(&fresh, &self.wanted);
            if fresh.is_empty() {
                return false;
            }
            self.behind = sorted_union(self.behind.drain(..).chain(fresh));
        } else {
            if fresh.is_empty() {
                return false;
            }
            self.behind = minus(&self.behind, &fresh);
            self.wanted = sorted_union(self.wanted.drain(..).chain(fresh));
        }
        let start = !self.running;
        self.running = true;
        start
    }

    fn busy(&self) -> bool {
        self.running
            && (self.asking.is_some() || !self.wanted.is_empty() || !self.behind.is_empty())
    }

    fn next(
        &mut self,
        calendar: tessera_core::session::SessionCalendar,
    ) -> Option<(Span, Priority)> {
        let newest = |spans: &[Span]| spans.iter().copied().max_by_key(|s| s.end);
        let Some((newest, rank)) = newest(&self.wanted)
            .map(|s| (s, Priority::Foreground))
            .or_else(|| newest(&self.behind).map(|s| (s, Priority::Background)))
        else {
            self.running = false;
            return None;
        };
        let size = if self.asks == 0 {
            FIRST_MINUTE_ASK
        } else {
            MINUTE_ASK
        };
        let day = by_trade_date(calendar, newest)
            .last()
            .map_or(newest, |(_, part)| *part);
        let chunk = Span::new(day.start.max(newest.end - size), newest.end);
        self.wanted = minus(&self.wanted, &[chunk]);
        self.behind = minus(&self.behind, &[chunk]);
        self.asking = Some(chunk);
        self.asks += 1;
        Some((chunk, rank))
    }

    fn answered(&mut self, part: Span, covered_to: i64) {
        let uncovered = Span::new(covered_to.max(part.start), part.end);
        self.by_ticks = sorted_union(self.by_ticks.drain(..).chain([uncovered]));
    }

    fn done_asking(&mut self) {
        self.asking = None;
    }

    fn published(&mut self, chunk: Span, minutes: &[ProfileMinute]) -> i64 {
        let newest = minutes.iter().map(|m| m.end().0).max();
        if let Some(n) = newest {
            self.through = Some(self.through.map_or(n, |t| t.max(n)));
        }
        if self.through.is_some_and(|t| chunk.end <= t) {
            chunk.end
        } else {
            newest.unwrap_or(chunk.start).clamp(chunk.start, chunk.end)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Detail {
    Minutes,
    HeldTicks,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Minutes,
    Prints,
    Held,
}

fn whole_minutes_of(spans: &[Span]) -> Vec<Span> {
    spans
        .iter()
        .map(|s| {
            Span::new(
                minute_after(Timestamp(s.start)).0,
                minute_of(Timestamp(s.end)).0,
            )
        })
        .filter(|s| !s.is_empty())
        .collect()
}

fn plan(
    from: Timestamp,
    to: Timestamp,
    now: Timestamp,
    covered: &[Span],
    calendar: tessera_core::session::SessionCalendar,
    ticks_only: &[Span],
    ticks_held: &[Span],
) -> Vec<(Span, Source)> {
    let lo = minute_after(from).min(to);
    let hi = minute_of(to.min(now)).max(lo);
    let mut out = vec![
        (Span::new(from.0, lo.0), Source::Prints),
        (Span::new(hi.0, to.0), Source::Prints),
    ];
    let middle = Span::new(lo.0, hi.0);
    let held = whole_minutes_of(&within(ticks_held, middle));
    out.extend(held.iter().map(|s| (*s, Source::Prints)));
    for rest in holes(&held, middle) {
        out.extend(
            within(covered, rest)
                .into_iter()
                .map(|s| (s, Source::Minutes)),
        );
        for hole in holes(covered, rest) {
            for part in session_parts(calendar, hole) {
                let ticks = within(ticks_only, part);
                out.extend(ticks.iter().map(|s| (*s, Source::Prints)));
                out.extend(holes(&ticks, part).into_iter().map(|s| (s, Source::Held)));
            }
        }
    }
    out.retain(|(s, _)| !s.is_empty());
    out.sort_by_key(|(s, _)| s.start);
    out
}

impl MarketHub {
    pub(crate) async fn read_flow(
        &self,
        id: &InstrumentId,
        (from, to): (Timestamp, Timestamp),
        now: Timestamp,
        pulls: Pulls,
        detail: Detail,
        mut f: impl FnMut(FlowPiece<'_>),
    ) -> Result<Read, MarketError> {
        let Some(disk) = self.minute_disk(id).await else {
            return self
                .read_prints(id, from, to, pulls, |t| f(FlowPiece::Print(t)))
                .await;
        };
        let fill = self.minute_fill_of(&disk);
        let (covered, ticks_held) = {
            let (d, span) = (disk.clone(), Span::new(from.0, to.0));
            tokio::task::spawn_blocking(move || {
                let store = d.saved.store();
                let key = d.contract.key();
                let minutes = store.minutes_covered(key, span.start, span.end)?;
                let ticks = match detail {
                    Detail::Minutes => Vec::new(),
                    Detail::HeldTicks => store.covered(key, span.start, span.end)?,
                };
                Ok::<_, tessera_store::StoreError>((minutes, ticks))
            })
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
        };
        let owed = self.recorded(id).and_then(|f| f.owed_hole());
        let ticks_only = sorted_union(fill.lock().ticks_only().into_iter().chain(owed));
        let pieces = plan(
            from,
            to,
            now,
            &covered,
            disk.calendar,
            &ticks_only,
            &ticks_held,
        );
        let mut read = Read::default();
        let mut pending = Vec::new();
        for (span, source) in pieces {
            let (lo, hi) = (Timestamp(span.start), Timestamp(span.end));
            match source {
                Source::Minutes => {
                    let d = disk.clone();
                    let minutes = tokio::task::spawn_blocking(move || {
                        d.saved
                            .store()
                            .read_minutes(d.contract.key(), span.start, span.end)
                    })
                    .await
                    .map_err(|e| {
                        MarketError::Unavailable(format!("saved minutes were not read: {e}"))
                    })?
                    .map_err(|e| {
                        MarketError::Unavailable(format!("saved minutes were not read: {e}"))
                    })?;
                    for m in &minutes {
                        read.prints += m.rows.len() as u64;
                        read.aggressor_source = read.aggressor_source.or(Some(m.aggressor_source));
                        f(FlowPiece::Minute(m));
                    }
                }
                Source::Prints | Source::Held => {
                    let asked = if source == Source::Held {
                        Pulls::Never
                    } else {
                        pulls
                    };
                    let r = self
                        .read_prints(id, lo, hi, asked, |t| f(FlowPiece::Print(t)))
                        .await?;
                    read.prints += r.prints;
                    read.seq = read.seq.max(r.seq);
                    read.aggressor_source = read.aggressor_source.or(r.aggressor_source);
                    read.filling |= r.filling;
                    if source == Source::Held {
                        pending.extend(r.gaps.spans().iter().copied());
                    }
                    read.gaps = std::mem::take(&mut read.gaps).merged(r.gaps);
                }
            }
        }
        let wanted: Vec<Span> = sorted_union(pending)
            .into_iter()
            .filter_map(|s| pulls.within(s))
            .collect();
        if !wanted.is_empty() {
            let start = fill.lock().want(&wanted, line::priority());
            if start {
                self.spawn_minute_fill(disk, id.clone(), fill.clone());
            }
        }
        read.filling |= !read.gaps.is_empty() && fill.lock().busy();
        Ok(read)
    }

    pub async fn each_flow(
        &self,
        id: &InstrumentId,
        from: Timestamp,
        to: Timestamp,
        now: Timestamp,
        f: impl FnMut(FlowPiece<'_>),
    ) -> Result<Read, MarketError> {
        self.read_flow(id, (from, to), now, Pulls::ALWAYS, Detail::Minutes, f)
            .await
    }

    async fn minute_disk(&self, id: &InstrumentId) -> Option<Disk> {
        let saved = self.saved_trades()?;
        let p = self.router().route(id).ok()?;
        if !p.serves_profile_minutes() {
            return None;
        }
        disk_of(self.router(), &saved, id)
            .await
            .filter(|d| !d.contract.is_replay())
    }

    fn minute_fill_of(&self, disk: &Disk) -> Arc<Mutex<Fill>> {
        self.minute_fills.of(&disk.contract)
    }

    fn spawn_minute_fill(&self, disk: Disk, id: InstrumentId, fill: Arc<Mutex<Fill>>) {
        let router = Arc::clone(self.router());
        let flow = self.recorded(&id).map(|f| Arc::downgrade(&f));
        tokio::spawn(async move {
            run_fill(&router, &disk, &id, &fill, flow.as_ref()).await;
        });
    }
}

async fn run_fill(
    router: &Arc<MarketRouter>,
    disk: &Disk,
    id: &InstrumentId,
    fill: &Mutex<Fill>,
    flow: Option<&Weak<Flow>>,
) {
    let mut gates = None;
    loop {
        let next = fill.lock().next(disk.calendar);
        let Some((chunk, rank)) = next else {
            return;
        };
        if rank == Priority::Background {
            gates = None;
        } else {
            gates.get_or_insert_with(|| {
                (router.foreground().enter(), router.minute_fills().enter())
            });
        }
        for part in unsaved_minutes(disk, chunk).await {
            let covered_to = ask_minutes(router, disk, id, fill, part, rank).await;
            fill.lock().answered(part, covered_to);
        }
        fill.lock().done_asking();
        if let Some(f) = flow.and_then(Weak::upgrade) {
            f.filled.send_modify(|n| *n += 1);
        }
    }
}

async fn unsaved_minutes(disk: &Disk, chunk: Span) -> Vec<Span> {
    let d = disk.clone();
    let covered = tokio::task::spawn_blocking(move || {
        d.saved
            .store()
            .minutes_covered(d.contract.key(), chunk.start, chunk.end)
    })
    .await;
    match covered {
        Ok(Ok(covered)) => holes(&covered, chunk),
        _ => vec![chunk],
    }
}

async fn ask_minutes(
    router: &Arc<MarketRouter>,
    disk: &Disk,
    id: &InstrumentId,
    fill: &Mutex<Fill>,
    part: Span,
    rank: Priority,
) -> i64 {
    let req = TradesRequest {
        instrument: id.clone(),
        from: Some(Timestamp(part.start)),
        to: Some(Timestamp(part.end)),
        limit: None,
    };
    let ask = once_served(router, id, || async {
        let p = router.route_async(id).await?;
        p.replay_profile_minutes(req.clone()).await
    });
    let answer = line::ranked(Arc::new(move || rank), ask).await;
    match answer {
        Ok(minutes) => {
            let covered_to = fill.lock().published(part, &minutes);
            let covered = Span::new(part.start, covered_to);
            let d = disk.clone();
            let saved = tokio::task::spawn_blocking(move || {
                for (date, piece) in by_trade_date(d.calendar, covered) {
                    d.saved
                        .store()
                        .write_minutes(d.contract.key(), date, &minutes, piece)?;
                }
                Ok::<(), tessera_store::StoreError>(())
            })
            .await;
            match saved {
                Ok(Ok(())) => covered_to,
                other => {
                    tracing::warn!(%id, ?other, "volume-profile minutes were not saved");
                    part.start
                }
            }
        }
        Err(e) => {
            tracing::info!(%id, error = %e, "the connection gave no volume-profile minutes; prints stand in");
            part.start
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tessera_core::session::SessionCalendar;
    use tessera_core::time::NANOS_PER_MINUTE;

    const CAL: SessionCalendar = SessionCalendar::CmeEquityIndex;
    const M: i64 = NANOS_PER_MINUTE;

    fn at(s: &str) -> Timestamp {
        Timestamp::parse(s).unwrap()
    }

    #[test]
    fn a_read_takes_whole_minutes_from_minutes_and_its_edges_from_prints() {
        let from = at("2026-10-07T10:00:30-04:00");
        let to = at("2026-10-07T10:30:00-04:00");
        let now = at("2026-10-07T10:20:40-04:00");
        let covered = [Span::new(from.0 - 10 * M, from.0 + 10 * M)];
        let p = plan(from, to, now, &covered, CAL, &[], &[]);
        let lo = from.0 + 30 * 1_000_000_000;
        let hi = at("2026-10-07T10:20:00-04:00").0;
        assert_eq!(
            p,
            vec![
                (Span::new(from.0, lo), Source::Prints),
                (Span::new(lo, from.0 + 10 * M), Source::Minutes),
                (Span::new(from.0 + 10 * M, hi), Source::Held),
                (Span::new(hi, to.0), Source::Prints),
            ],
            "the forming minute and everything after it are prints"
        );
        let after = [Span::new(hi - 5 * M, i64::MAX)];
        let p = plan(from, to, now, &covered, CAL, &after, &[]);
        assert_eq!(p[2], (Span::new(from.0 + 10 * M, hi - 5 * M), Source::Held));
        assert_eq!(p[3], (Span::new(hi - 5 * M, hi), Source::Prints));
    }

    #[test]
    fn whole_minutes_of_held_ticks_are_read_from_the_ticks_over_saved_minutes() {
        let from = at("2026-10-07T10:00:30-04:00");
        let to = at("2026-10-07T10:30:00-04:00");
        let now = at("2026-10-07T10:20:40-04:00");
        let covered = [Span::new(from.0 - 10 * M, from.0 + 10 * M)];
        let held = [Span::new(
            at("2026-10-07T10:03:30-04:00").0,
            at("2026-10-07T10:08:00-04:00").0,
        )];
        let p = plan(from, to, now, &covered, CAL, &[], &held);
        let minute = |m: u32| at(&format!("2026-10-07T10:{m:02}:00-04:00")).0;
        assert_eq!(
            p,
            vec![
                (Span::new(from.0, minute(1)), Source::Prints),
                (Span::new(minute(1), minute(4)), Source::Minutes),
                (Span::new(minute(4), minute(8)), Source::Prints),
                (Span::new(minute(8), from.0 + 10 * M), Source::Minutes),
                (Span::new(from.0 + 10 * M, minute(20)), Source::Held),
                (Span::new(minute(20), to.0), Source::Prints),
            ],
            "a minute the ticks hold only in part stays with the saved minute"
        );
    }

    #[test]
    fn closed_hours_are_never_asked() {
        let from = at("2026-10-07T16:00:00-04:00");
        let to = at("2026-10-07T19:00:00-04:00");
        let p = plan(from, to, to, &[], CAL, &[], &[]);
        assert_eq!(
            p,
            vec![
                (
                    Span::new(from.0, at("2026-10-07T17:00:00-04:00").0),
                    Source::Held
                ),
                (
                    Span::new(at("2026-10-07T18:00:00-04:00").0, to.0),
                    Source::Held
                ),
            ]
        );
    }

    #[test]
    fn a_span_wanted_from_behind_waits_for_every_span_a_study_wants() {
        let mut fill = Fill::default();
        let month = Span::new(
            at("2026-09-08T18:00:00-04:00").0,
            at("2026-10-02T17:00:00-04:00").0,
        );
        let today = Span::new(
            at("2026-10-06T18:00:00-04:00").0,
            at("2026-10-07T11:00:00-04:00").0,
        );
        assert!(fill.want(&[month], Priority::Background));
        assert!(!fill.want(&[today], Priority::Foreground));
        let mut ranks = Vec::new();
        while let Some((chunk, rank)) = fill.next(CAL) {
            fill.answered(chunk, chunk.end);
            ranks.push((today.contains(chunk.start), rank));
        }
        let first_behind = ranks
            .iter()
            .position(|(_, r)| *r == Priority::Background)
            .unwrap();
        assert!(
            ranks[..first_behind]
                .iter()
                .all(|(t, r)| *t && *r == Priority::Foreground),
            "{ranks:?}"
        );
        assert!(
            ranks[first_behind..]
                .iter()
                .all(|(t, r)| !*t && *r == Priority::Background),
            "{ranks:?}"
        );
    }

    #[test]
    fn a_span_a_study_wants_is_no_longer_behind() {
        let mut fill = Fill::default();
        let day = Span::new(
            at("2026-10-05T18:00:00-04:00").0,
            at("2026-10-06T17:00:00-04:00").0,
        );
        fill.want(&[day], Priority::Background);
        fill.want(&[day], Priority::Foreground);
        assert!(matches!(fill.next(CAL), Some((_, Priority::Foreground))));
        assert!(
            !fill.want(&[day], Priority::Background),
            "already wanted in front"
        );
    }

    #[test]
    fn the_fill_asks_newest_first_small_then_a_day_and_never_twice() {
        let mut fill = Fill::default();
        let open = at("2026-10-05T18:00:00-04:00").0;
        let now = at("2026-10-07T11:00:00-04:00").0;
        assert!(fill.want(&[Span::new(open, now)], Priority::Foreground));
        assert!(
            !fill.want(&[Span::new(open, now)], Priority::Foreground),
            "one fill at a time"
        );
        let first = fill.next(CAL).unwrap().0;
        assert_eq!(first, Span::new(now - FIRST_MINUTE_ASK, now));
        assert!(
            !fill.want(&[first], Priority::Foreground),
            "a span being asked is not wanted again"
        );
        let minutes = [ProfileMinute {
            t: Timestamp(now - 2 * M),
            rows: Vec::new(),
            aggressor_source: tessera_core::market::AggressorSource::ReplayMapped,
        }];
        let covered_to = fill.published(first, &minutes);
        assert_eq!(
            covered_to,
            now - M,
            "the minutes not yet published stay for prints"
        );
        fill.answered(first, covered_to);
        let second = fill.next(CAL).unwrap().0;
        assert_eq!(
            second,
            Span::new(at("2026-10-06T18:00:00-04:00").0, first.start),
            "then the rest of that trade date"
        );
        assert_eq!(
            fill.published(second, &[]),
            second.end,
            "older than what was published"
        );
        fill.answered(second, second.end);
        let third = fill.next(CAL).unwrap().0;
        assert_eq!(
            third,
            Span::new(open, second.start),
            "then the trade date before"
        );
        fill.answered(third, third.end);
        assert_eq!(fill.next(CAL), None);
        assert!(!fill.busy());
        assert!(
            !fill.want(&[Span::new(now - M, now)], Priority::Foreground),
            "published-after is prints"
        );
        assert_eq!(fill.ticks_only(), vec![Span::new(now - M, i64::MAX)]);
    }
}
