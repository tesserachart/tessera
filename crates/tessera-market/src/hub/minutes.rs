use std::collections::HashMap;
use std::sync::{Arc, Weak};

use chrono::NaiveDate;
use parking_lot::Mutex;
use tessera_core::market::Trade;
use tessera_core::profile_minute::{ProfileMinute, minute_after, minute_of};
use tessera_core::session::SessionCalendar;
use tessera_core::{InstrumentId, Timestamp};
use tessera_store::ticks::{Span, holes};

use super::disk::Disk;
use super::gaps::session_parts;
use super::{Flow, Flows, MarketHub, Pulls, Read, disk_of, once_logged_in};
use crate::line::{self, Priority};
use crate::provider::{MarketError, TradesRequest};
use crate::router::MarketRouter;
use crate::saved::{Contract, by_trade_date};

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

pub const SESSIONS_PER_MINUTE_ASK: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
    Studies,
    Behind,
}

impl Lane {
    fn sessions_per_ask(self) -> usize {
        match self {
            Lane::Studies => SESSIONS_PER_MINUTE_ASK,
            Lane::Behind => 1,
        }
    }
}

fn holds_its_whole_session(calendar: SessionCalendar, date: NaiveDate, part: Span) -> bool {
    calendar
        .session(date)
        .is_some_and(|s| part.start <= s.open.0 && s.close.0 <= part.end)
}

fn next_ask(
    pool: &[Span],
    together: &[Span],
    calendar: SessionCalendar,
    sessions: usize,
) -> Option<Span> {
    let mut parts: Vec<(NaiveDate, Span)> = pool
        .iter()
        .flat_map(|s| by_trade_date(calendar, *s))
        .collect();
    parts.sort_by_key(|(_, p)| std::cmp::Reverse(p.end));
    let mut parts = parts.into_iter();
    let (mut date, mut ask) = parts.next()?;
    let in_together = |p: Span| {
        together
            .iter()
            .any(|t| t.start <= p.start && p.end <= t.end)
    };
    let trading = !holds_its_whole_session(calendar, date, ask);
    if trading && !in_together(ask) {
        return Some(ask);
    }
    for (older, part) in parts.take(sessions.saturating_sub(1)) {
        if older != calendar.prev_trade_date(date)
            || !holds_its_whole_session(calendar, older, part)
            || (trading && !in_together(part))
        {
            break;
        }
        (date, ask.start) = (older, part.start);
    }
    Some(ask)
}

#[derive(Debug, Default)]
struct Asking {
    chunk: Option<Span>,
    running: bool,
}

impl Asking {
    fn start(&mut self) -> bool {
        !std::mem::replace(&mut self.running, true)
    }
}

#[derive(Debug, Default)]
struct Fill {
    wanted: Vec<Span>,
    together: Vec<Span>,
    behind: Vec<Span>,
    studies: Asking,
    back: Asking,
    awaited: bool,
    by_ticks: Vec<Span>,
    through: Option<i64>,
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
    fn unanswered(&mut self, part: Span, calendar: tessera_core::session::SessionCalendar) {
        for (date, piece) in by_trade_date(calendar, part) {
            let day = calendar
                .session(date)
                .map_or(piece, |s| Span::new(s.open.0, s.close.0));
            self.by_ticks = sorted_union(self.by_ticks.drain(..).chain([day]));
            self.unwant(day);
        }
    }

    fn unwant(&mut self, span: Span) {
        self.wanted = minus(&self.wanted, &[span]);
        self.together = minus(&self.together, &[span]);
        self.behind = minus(&self.behind, &[span]);
    }

    fn ticks_only(&self) -> Vec<Span> {
        let after = self.through.map(|t| Span::new(t, i64::MAX));
        sorted_union(self.by_ticks.iter().copied().chain(after))
    }

    fn asking(&mut self, lane: Lane) -> &mut Asking {
        match lane {
            Lane::Studies => &mut self.studies,
            Lane::Behind => &mut self.back,
        }
    }

    fn want(&mut self, spans: &[Span], rank: Priority) -> Option<Lane> {
        let asked = self.studies.chunk.into_iter().chain(self.back.chunk);
        let skip = sorted_union(self.ticks_only().into_iter().chain(asked));
        let fresh = minus(spans, &skip);
        if rank == Priority::Background {
            let fresh = minus(&fresh, &self.wanted);
            if fresh.is_empty() {
                return None;
            }
            self.behind = sorted_union(self.behind.drain(..).chain(fresh));
            return self.back.start().then_some(Lane::Behind);
        }
        if let Some(chunk) = self.back.chunk
            && spans
                .iter()
                .any(|s| s.start < chunk.end && chunk.start < s.end)
        {
            self.awaited = true;
        }
        if fresh.is_empty() {
            return None;
        }
        self.behind = minus(&self.behind, &fresh);
        self.wanted = sorted_union(self.wanted.drain(..).chain(fresh));
        self.studies.start().then_some(Lane::Studies)
    }

    fn ask_again(&mut self, span: Span) {
        self.wanted = sorted_union(self.wanted.drain(..).chain([span]));
    }

    fn want_together(&mut self, spans: &[Span], rank: Priority) -> Option<Lane> {
        if rank != Priority::Background {
            self.together = sorted_union(self.together.drain(..).chain(spans.iter().copied()));
        }
        self.want(spans, rank)
    }

    fn rank(&self, lane: Lane) -> Priority {
        if lane == Lane::Studies || self.awaited {
            Priority::Foreground
        } else {
            Priority::Background
        }
    }

    fn busy(&self) -> bool {
        let lane = |a: &Asking, left: &[Span]| a.running && (a.chunk.is_some() || !left.is_empty());
        lane(&self.studies, &self.wanted) || lane(&self.back, &self.behind)
    }

    fn next(&mut self, lane: Lane, calendar: SessionCalendar) -> Option<Span> {
        let pool = match lane {
            Lane::Studies => &self.wanted,
            Lane::Behind => &self.behind,
        };
        let together = match lane {
            Lane::Studies => self.together.as_slice(),
            Lane::Behind => &[],
        };
        let Some(chunk) = next_ask(pool, together, calendar, lane.sessions_per_ask()) else {
            self.asking(lane).running = false;
            return None;
        };
        self.wanted = minus(&self.wanted, &[chunk]);
        self.together = minus(&self.together, &[chunk]);
        self.behind = minus(&self.behind, &[chunk]);
        self.asking(lane).chunk = Some(chunk);
        if lane == Lane::Behind {
            self.awaited = false;
        }
        Some(chunk)
    }

    fn answered(&mut self, part: Span, covered_to: i64) {
        let uncovered = Span::new(covered_to.max(part.start), part.end);
        self.by_ticks = sorted_union(self.by_ticks.drain(..).chain([uncovered]));
    }

    fn done_asking(&mut self, lane: Lane) {
        self.asking(lane).chunk = None;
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

fn replaying_minutes(flow: &Flow) -> Option<Span> {
    flow.replaying_first().and_then(from_its_first_whole_minute)
}

fn from_its_first_whole_minute(s: Span) -> Option<Span> {
    Some(Span::new(
        minute_after(Timestamp(s.start)).0.min(s.end),
        s.end,
    ))
    .filter(|s| !s.is_empty())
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
    async fn flow_plan(
        &self,
        id: &InstrumentId,
        disk: &Disk,
        fill: &Mutex<Fill>,
        (from, to): (Timestamp, Timestamp),
        now: Timestamp,
        detail: Detail,
    ) -> Vec<(Span, Source)> {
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
        let recorded = self.recorded(id);
        let replaying = recorded.as_deref().and_then(replaying_minutes);
        let owed = recorded.and_then(|f| f.owed_hole());
        let ticks_only = sorted_union(
            fill.lock()
                .ticks_only()
                .into_iter()
                .chain(owed)
                .chain(replaying),
        );
        plan(
            from,
            to,
            now,
            &covered,
            disk.calendar,
            &ticks_only,
            &ticks_held,
        )
    }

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
        let pieces = self
            .flow_plan(id, &disk, &fill, (from, to), now, detail)
            .await;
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
            let lane = fill.lock().want(&wanted, line::priority());
            if let Some(lane) = lane {
                self.spawn_minute_fill(disk, id.clone(), fill.clone(), lane);
            }
        }
        read.filling |= !read.gaps.is_empty() && fill.lock().busy();
        Ok(read)
    }

    pub(crate) async fn want_flow_together(
        &self,
        id: &InstrumentId,
        spans: &[(Timestamp, Timestamp)],
        now: Timestamp,
        pulls: Pulls,
    ) -> Result<(), MarketError> {
        let Some(disk) = self.minute_disk(id).await else {
            return Ok(());
        };
        let fill = self.minute_fill_of(&disk);
        let mut pending = Vec::new();
        for &span in spans {
            let pieces = self
                .flow_plan(id, &disk, &fill, span, now, Detail::Minutes)
                .await;
            for (s, _) in pieces.into_iter().filter(|(_, s)| *s == Source::Held) {
                let r = self
                    .read_prints(
                        id,
                        Timestamp(s.start),
                        Timestamp(s.end),
                        Pulls::Never,
                        |_| {},
                    )
                    .await?;
                pending.extend(r.gaps.spans().iter().copied());
            }
        }
        let wanted: Vec<Span> = sorted_union(pending)
            .into_iter()
            .filter_map(|s| pulls.within(s))
            .collect();
        let lane = fill.lock().want_together(&wanted, line::priority());
        if let Some(lane) = lane {
            self.spawn_minute_fill(disk, id.clone(), fill, lane);
        }
        Ok(())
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

    fn spawn_minute_fill(&self, disk: Disk, id: InstrumentId, fill: Arc<Mutex<Fill>>, lane: Lane) {
        let router = Arc::clone(self.router());
        let flows = Arc::clone(&self.flows);
        tokio::spawn(line::kept(async move {
            run_fill(&router, &disk, &id, (fill, lane), &flows).await;
        }));
    }
}

async fn run_fill(
    router: &Arc<MarketRouter>,
    disk: &Disk,
    id: &InstrumentId,
    (fill, lane): (Arc<Mutex<Fill>>, Lane),
    flows: &Flows,
) {
    let _gates = (lane == Lane::Studies)
        .then(|| (router.foreground().enter(), router.minute_fills().enter()));
    loop {
        if lane == Lane::Behind {
            router.foreground().idle().await;
        }
        let replaying = flows.lock().get(id).and_then(|f| replaying_minutes(f));
        if let Some(first) = replaying {
            fill.lock().unwant(first);
        }
        let next = fill.lock().next(lane, disk.calendar);
        let Some(chunk) = next else {
            return;
        };
        let flow = flows.lock().get(id).map(Arc::downgrade).unwrap_or_default();
        for part in unsaved_minutes(disk, chunk).await {
            let answer = ask_minutes(router, disk, (id, &flow), (&fill, lane), part).await;
            if answer.is_err()
                && let Some((trading, finished)) = beside_the_trading_session(disk.calendar, part)
            {
                tracing::info!(%id, "the connection gave no volume-profile minutes for the session still trading and the finished ones before it; the finished ones are asked again");
                took(&fill, disk.calendar, (id, &flow), trading, answer);
                fill.lock().ask_again(finished);
                continue;
            }
            let alone = match &answer {
                Err(_) => each_trade_date_newest_first(disk.calendar, part),
                Ok(_) => Vec::new(),
            };
            if alone.is_empty() {
                took(&fill, disk.calendar, (id, &flow), part, answer);
                continue;
            }
            tracing::info!(%id, dates = alone.len(), "the connection gave no volume-profile minutes for several sessions in one ask; asking each on its own");
            for date in alone {
                let answer = ask_minutes(router, disk, (id, &flow), (&fill, lane), date).await;
                took(&fill, disk.calendar, (id, &flow), date, answer);
            }
        }
        fill.lock().done_asking(lane);
        if let Some(f) = flows.lock().get(id) {
            f.fill_landed();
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

fn each_trade_date_newest_first(calendar: SessionCalendar, part: Span) -> Vec<Span> {
    let dates = by_trade_date(calendar, part);
    if dates.len() < 2 {
        return Vec::new();
    }
    dates.into_iter().rev().map(|(_, piece)| piece).collect()
}

fn beside_the_trading_session(calendar: SessionCalendar, part: Span) -> Option<(Span, Span)> {
    let dates = by_trade_date(calendar, part);
    let [.., (before, finished), (date, newest)] = dates[..] else {
        return None;
    };
    if holds_its_whole_session(calendar, date, newest) {
        return None;
    }
    let closed = calendar
        .session(before)
        .map_or(finished.end, |s| s.close.0.min(finished.end));
    Some((newest, Span::new(part.start, closed)))
}

fn took(
    fill: &Mutex<Fill>,
    calendar: SessionCalendar,
    (id, flow): (&InstrumentId, &Weak<Flow>),
    part: Span,
    answer: Result<i64, MarketError>,
) {
    let mut fill = fill.lock();
    let covered_to = answer.unwrap_or_else(|e| {
        tracing::info!(%id, error = %e, "the connection gave no volume-profile minutes; that trade date reads from prints");
        fill.unanswered(part, calendar);
        if let Some(f) = flow.upgrade() {
            f.minutes_unanswered_to
                .fetch_max(part.end, std::sync::atomic::Ordering::Relaxed);
        }
        part.start
    });
    fill.answered(part, covered_to);
}

async fn ask_minutes(
    router: &Arc<MarketRouter>,
    disk: &Disk,
    (id, flow): (&InstrumentId, &Weak<Flow>),
    (fill, lane): (&Arc<Mutex<Fill>>, Lane),
    part: Span,
) -> Result<i64, MarketError> {
    let req = TradesRequest {
        instrument: id.clone(),
        from: Some(Timestamp(part.start)),
        to: Some(Timestamp(part.end)),
        limit: None,
    };
    let ask = once_logged_in(router, id, || async {
        let p = router.route_async(id).await?;
        p.replay_profile_minutes(req.clone()).await
    });
    let waiting = Arc::clone(fill);
    let flow = Weak::clone(flow);
    let rank = Arc::new(move || {
        let own = waiting.lock().rank(lane);
        let prints_first = flow
            .upgrade()
            .is_some_and(|f| f.prints_wait_on_the_newest_half_hour());
        if prints_first && own.rank() < Priority::Scrollback.rank() {
            Priority::Scrollback
        } else {
            own
        }
    });
    let minutes = line::ranked(rank, ask).await?;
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
        Ok(Ok(())) => Ok(covered_to),
        other => {
            tracing::warn!(%id, ?other, "volume-profile minutes were not saved");
            Ok(part.start)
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

    fn month() -> Span {
        Span::new(
            at("2026-09-08T18:00:00-04:00").0,
            at("2026-10-02T17:00:00-04:00").0,
        )
    }

    fn today() -> Span {
        Span::new(
            at("2026-10-06T18:00:00-04:00").0,
            at("2026-10-07T11:00:00-04:00").0,
        )
    }

    #[test]
    fn a_study_never_waits_behind_a_span_asked_from_behind() {
        let mut fill = Fill::default();
        assert_eq!(
            fill.want(&[month()], Priority::Background),
            Some(Lane::Behind)
        );
        let behind = fill.next(Lane::Behind, CAL).unwrap();
        assert_eq!(
            fill.want(&[today()], Priority::Foreground),
            Some(Lane::Studies),
            "the studies' lane starts while the behind lane's ask still waits"
        );
        assert_eq!(fill.next(Lane::Studies, CAL), Some(today()));
        assert_eq!(fill.rank(Lane::Studies), Priority::Foreground);
        assert_eq!(fill.rank(Lane::Behind), Priority::Background);
        assert!(month().contains(behind.start));
        let mut asked = Vec::new();
        while let Some(chunk) = fill.next(Lane::Behind, CAL) {
            fill.answered(chunk, chunk.end);
            fill.done_asking(Lane::Behind);
            asked.push(chunk);
        }
        assert!(
            asked.iter().all(|c| !today().contains(c.start)),
            "the behind lane leaves what the studies want: {asked:?}"
        );
    }

    #[test]
    fn a_span_asked_from_behind_goes_as_a_studys_once_a_study_wants_it() {
        let mut fill = Fill::default();
        fill.want(&[month()], Priority::Background);
        let behind = fill.next(Lane::Behind, CAL).unwrap();
        fill.want(&[today()], Priority::Foreground);
        assert_eq!(
            fill.rank(Lane::Behind),
            Priority::Background,
            "a study wanting another span leaves it behind"
        );
        assert_eq!(
            fill.want(&[behind], Priority::Foreground),
            None,
            "the span is already being asked"
        );
        assert_eq!(fill.rank(Lane::Behind), Priority::Foreground);
        fill.answered(behind, behind.end);
        fill.done_asking(Lane::Behind);
        fill.next(Lane::Behind, CAL);
        assert_eq!(fill.rank(Lane::Behind), Priority::Background);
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
        assert_eq!(fill.next(Lane::Behind, CAL), None);
        assert!(fill.next(Lane::Studies, CAL).is_some());
        assert_eq!(
            fill.want(&[day], Priority::Background),
            None,
            "already wanted in front"
        );
    }

    fn session_of(date: &str) -> Span {
        let s = CAL
            .session(NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap())
            .unwrap();
        Span::new(s.open.0, s.close.0)
    }

    fn asks(fill: &mut Fill, lane: Lane) -> Vec<Span> {
        let mut out = Vec::new();
        while let Some(chunk) = fill.next(lane, CAL) {
            fill.answered(chunk, chunk.end);
            fill.done_asking(lane);
            out.push(chunk);
        }
        out
    }

    #[test]
    fn a_study_asks_its_finished_sessions_together_after_the_one_still_trading() {
        let mut fill = Fill::default();
        let now = at("2026-10-07T11:00:00-04:00").0;
        let trading = Span::new(session_of("2026-10-07").start, now);
        let finished = ["2026-10-01", "2026-10-02", "2026-10-05", "2026-10-06"].map(session_of);
        fill.want(&finished, Priority::Foreground);
        fill.want(&[trading], Priority::Foreground);
        assert_eq!(
            asks(&mut fill, Lane::Studies),
            vec![trading, Span::new(finished[0].start, finished[3].end)],
            "the session on screen alone, then the four before it in one ask across the weekend"
        );
    }

    #[test]
    fn one_ask_holds_at_most_its_share_of_finished_sessions() {
        let mut fill = Fill::default();
        let finished = [
            "2026-09-28",
            "2026-09-29",
            "2026-09-30",
            "2026-10-01",
            "2026-10-02",
            "2026-10-05",
            "2026-10-06",
        ]
        .map(session_of);
        fill.want(&finished, Priority::Foreground);
        assert_eq!(
            asks(&mut fill, Lane::Studies),
            vec![
                Span::new(finished[2].start, finished[6].end),
                Span::new(finished[0].start, finished[1].end),
            ]
        );
        assert_eq!(SESSIONS_PER_MINUTE_ASK, 5);
    }

    #[test]
    fn sessions_asked_together_and_left_unanswered_are_asked_alone_and_only_a_silent_one_reads_from_prints()
     {
        let fill = Mutex::new(Fill::default());
        let id = InstrumentId::new("NQZ6.CME").unwrap();
        let finished = ["2026-10-01", "2026-10-02", "2026-10-05"].map(session_of);
        fill.lock().want(&finished, Priority::Foreground);
        let together = fill.lock().next(Lane::Studies, CAL).unwrap();
        assert_eq!(together, Span::new(finished[0].start, finished[2].end));
        assert_eq!(beside_the_trading_session(CAL, together), None);
        let alone = each_trade_date_newest_first(CAL, together);
        assert_eq!(alone.len(), 3);
        for (date, session) in alone.iter().zip(finished.iter().rev()) {
            assert!(date.start <= session.start && session.end <= date.end);
        }
        took(&fill, CAL, (&id, &Weak::new()), alone[0], Ok(alone[0].end));
        let silent = Err(MarketError::Unavailable("no answer".into()));
        took(&fill, CAL, (&id, &Weak::new()), alone[1], silent);
        took(&fill, CAL, (&id, &Weak::new()), alone[2], Ok(alone[2].end));
        let mut fill = fill.into_inner();
        fill.done_asking(Lane::Studies);
        let prints = fill.ticks_only();
        let overlaps = |s: Span| prints.iter().any(|p| p.start < s.end && s.start < p.end);
        assert!(
            prints
                .iter()
                .any(|p| p.start <= finished[1].start && finished[1].end <= p.end)
        );
        assert!(
            !overlaps(finished[0]) && !overlaps(finished[2]),
            "only the session left unanswered on its own reads from prints: {prints:?}"
        );
        assert_eq!(fill.next(Lane::Studies, CAL), None);
        assert!(
            each_trade_date_newest_first(CAL, finished[1]).is_empty(),
            "a single session left unanswered goes straight to prints"
        );
    }

    #[test]
    fn sessions_a_study_wants_together_go_in_one_ask_with_the_one_still_trading() {
        let mut fill = Fill::default();
        let now = at("2026-10-07T11:00:00-04:00").0;
        let trading = Span::new(session_of("2026-10-07").start, now);
        let finished = ["2026-10-01", "2026-10-02", "2026-10-05", "2026-10-06"].map(session_of);
        let all: Vec<Span> = finished.iter().copied().chain([trading]).collect();
        assert_eq!(
            fill.want_together(&all, Priority::Foreground),
            Some(Lane::Studies)
        );
        assert_eq!(
            asks(&mut fill, Lane::Studies),
            vec![Span::new(finished[0].start, now)],
            "a composite needs all five before it draws, so they go in one ask"
        );
    }

    #[test]
    fn the_session_still_trading_goes_alone_when_only_wanted_beside_the_others() {
        let mut fill = Fill::default();
        let now = at("2026-10-07T11:00:00-04:00").0;
        let trading = Span::new(session_of("2026-10-07").start, now);
        let finished = ["2026-10-05", "2026-10-06"].map(session_of);
        fill.want_together(&finished, Priority::Foreground);
        fill.want(&[trading], Priority::Foreground);
        assert_eq!(
            asks(&mut fill, Lane::Studies),
            vec![trading, Span::new(finished[0].start, finished[1].end)],
            "today's profile draws without waiting for days it was not wanted with"
        );
    }

    #[test]
    fn an_unanswered_ask_with_the_session_still_trading_sends_it_to_prints_and_asks_the_finished_ones_again_together()
     {
        let fill = Mutex::new(Fill::default());
        let id = InstrumentId::new("NQZ6.CME").unwrap();
        let now = at("2026-10-07T11:00:00-04:00").0;
        let trading = Span::new(session_of("2026-10-07").start, now);
        let finished = ["2026-10-05", "2026-10-06"].map(session_of);
        let all = [finished[0], finished[1], trading];
        fill.lock().want_together(&all, Priority::Foreground);
        let asked = fill.lock().next(Lane::Studies, CAL).unwrap();
        assert_eq!(asked, Span::new(finished[0].start, now));
        let (silent, rest) = beside_the_trading_session(CAL, asked).unwrap();
        assert!(silent.start <= trading.start && trading.end <= silent.end);
        took(
            &fill,
            CAL,
            (&id, &Weak::new()),
            silent,
            Err(MarketError::Unavailable("no answer".into())),
        );
        fill.lock().ask_again(rest);
        let mut fill = fill.into_inner();
        fill.done_asking(Lane::Studies);
        assert_eq!(
            asks(&mut fill, Lane::Studies),
            vec![Span::new(finished[0].start, finished[1].end)],
            "the finished sessions go again in one ask"
        );
        assert!(
            fill.ticks_only()
                .iter()
                .any(|p| p.start <= trading.start && trading.end <= p.end),
            "the session still trading reads from prints"
        );
    }

    #[test]
    fn sessions_with_one_between_them_not_wanted_are_asked_apart() {
        let mut fill = Fill::default();
        let wanted = ["2026-10-01", "2026-10-05", "2026-10-06"].map(session_of);
        fill.want(&wanted, Priority::Foreground);
        assert_eq!(
            asks(&mut fill, Lane::Studies),
            vec![Span::new(wanted[1].start, wanted[2].end), wanted[0]],
            "2 October is not wanted, so no ask reaches across it"
        );
    }

    #[test]
    fn minutes_nobody_waits_on_are_asked_one_trade_date_at_a_time() {
        let mut fill = Fill::default();
        let finished = ["2026-10-05", "2026-10-06"].map(session_of);
        fill.want(&finished, Priority::Background);
        assert_eq!(
            asks(&mut fill, Lane::Behind),
            vec![finished[1], finished[0]]
        );
    }

    #[test]
    fn an_unanswered_trade_date_reads_from_prints_and_is_not_asked_again() {
        let mut fill = Fill::default();
        let open = at("2026-10-06T18:00:00-04:00").0;
        let close = at("2026-10-07T17:00:00-04:00").0;
        let now = today().end;
        fill.want(&[Span::new(open, now - 30 * M)], Priority::Foreground);
        let first = fill.next(Lane::Studies, CAL).unwrap();
        fill.unanswered(first, CAL);
        fill.answered(first, first.start);
        fill.done_asking(Lane::Studies);
        assert_eq!(fill.ticks_only(), vec![Span::new(open, close)]);
        assert_eq!(fill.next(Lane::Studies, CAL), None);
        assert_eq!(
            fill.want(&[Span::new(now - 5 * M, now)], Priority::Foreground),
            None,
            "the rest of the trade date stays with prints"
        );
    }

    #[test]
    fn a_span_the_session_fill_is_replaying_is_not_asked_as_minutes() {
        let mut fill = Fill::default();
        let open = at("2026-10-06T18:00:00-04:00").0;
        let replayed = Span::new(open, open + 4 * M);
        assert_eq!(
            fill.want(&[replayed], Priority::Foreground),
            Some(Lane::Studies)
        );
        fill.unwant(replayed);
        assert_eq!(fill.next(Lane::Studies, CAL), None);
        assert_eq!(
            fill.want(&[replayed], Priority::Foreground),
            Some(Lane::Studies),
            "a replay that gave nothing leaves the span to minutes"
        );
    }

    #[test]
    fn minutes_reach_into_a_replay_that_starts_inside_a_minute() {
        let minute = at("2026-10-07T10:30:00-04:00").0;
        let replay = Span::new(minute + 1_000, minute + 30 * M);
        assert_eq!(
            from_its_first_whole_minute(replay),
            Some(Span::new(minute + M, minute + 30 * M))
        );
        assert_eq!(
            from_its_first_whole_minute(Span::new(minute + 1_000, minute + 2_000)),
            None
        );
    }

    #[test]
    fn the_fill_asks_each_trade_date_whole_newest_first_and_never_twice() {
        let mut fill = Fill::default();
        let open = at("2026-10-05T18:00:00-04:00").0;
        let today = at("2026-10-06T18:00:00-04:00").0;
        let now = at("2026-10-07T11:00:00-04:00").0;
        assert_eq!(
            fill.want(&[Span::new(open, now)], Priority::Foreground),
            Some(Lane::Studies)
        );
        assert_eq!(
            fill.want(&[Span::new(open, now)], Priority::Foreground),
            None,
            "one fill a lane at a time"
        );
        let first = fill.next(Lane::Studies, CAL).unwrap();
        assert_eq!(
            first,
            Span::new(today, now),
            "today's session in one ask, so its profile needs one answer"
        );
        assert_eq!(
            fill.want(&[first], Priority::Foreground),
            None,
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
        fill.done_asking(Lane::Studies);
        let second = fill.next(Lane::Studies, CAL).unwrap();
        assert_eq!(
            second,
            Span::new(open, today),
            "then the trade date before, whole"
        );
        assert_eq!(
            fill.published(second, &[]),
            second.end,
            "older than what was published"
        );
        fill.answered(second, second.end);
        fill.done_asking(Lane::Studies);
        assert_eq!(fill.next(Lane::Studies, CAL), None);
        assert!(!fill.busy());
        assert_eq!(
            fill.want(&[Span::new(now - M, now)], Priority::Foreground),
            None,
            "published-after is prints"
        );
        assert_eq!(fill.ticks_only(), vec![Span::new(now - M, i64::MAX)]);
    }
}
