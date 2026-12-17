use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::oneshot;
use tokio::time::Instant;

pub const FOREGROUND_TURN: Duration = Duration::from_secs(10);
pub const PRINTS_TURN: Duration = Duration::from_secs(3);
pub const BACKGROUND_TURN: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    Bars,
    Foreground,
    Scrollback,
    Prints,
    Background,
}

impl Priority {
    pub fn turn(self) -> Duration {
        match self {
            Priority::Bars | Priority::Foreground | Priority::Scrollback => FOREGROUND_TURN,
            Priority::Prints => PRINTS_TURN,
            Priority::Background => BACKGROUND_TURN,
        }
    }

    fn pages_in_order(self) -> bool {
        matches!(self, Priority::Bars | Priority::Foreground)
    }

    fn served_before(self, other: Priority) -> bool {
        self.rank() < other.rank()
    }

    pub(crate) fn rank(self) -> u8 {
        match self {
            Priority::Bars => 0,
            Priority::Foreground => 1,
            Priority::Scrollback => 2,
            Priority::Prints => 3,
            Priority::Background => 4,
        }
    }
}

pub fn lifted(mine: Rank, waiting: impl Fn() -> Option<Priority> + Send + Sync + 'static) -> Rank {
    Arc::new(move || {
        let own = mine();
        match waiting() {
            Some(w) if w.served_before(own) => w,
            _ => own,
        }
    })
}

pub type Rank = Arc<dyn Fn() -> Priority + Send + Sync>;

tokio::task_local! {
    static RANK: Rank;
}

pub fn priority() -> Priority {
    RANK.try_with(|rank| rank()).unwrap_or(Priority::Foreground)
}

pub fn rank() -> Rank {
    RANK.try_with(Arc::clone).unwrap_or_else(|_| foreground())
}

pub async fn behind<F: Future>(work: F) -> F::Output {
    ranked(Arc::new(|| Priority::Background), work).await
}

pub async fn ranked<F: Future>(rank: Rank, work: F) -> F::Output {
    RANK.scope(rank, work).await
}

pub const KEPT_BETWEEN_ASKS: Duration = Duration::from_millis(500);

tokio::task_local! {
    static KEEP: Keep;
}

pub async fn kept<F: Future>(work: F) -> F::Output {
    KEEP.scope(Keep::default(), work).await
}

pub fn spawn_in_place<F>(work: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let rank = RANK.try_with(Arc::clone).unwrap_or_else(|_| foreground());
    let keep = KEEP.try_with(Keep::clone).ok();
    tokio::spawn(async move {
        match keep {
            Some(keep) => KEEP.scope(keep, ranked(rank, work)).await,
            None => ranked(rank, work).await,
        }
    })
}

#[derive(Clone, Default)]
struct Keep(Arc<Mutex<Vec<Claim>>>);

impl Keep {
    fn on(&self, line: &Line, rank: Rank) -> u64 {
        let mut claims = self.0.lock();
        if let Some(c) = claims.iter().find(|c| Arc::ptr_eq(&c.queue, &line.queue)) {
            return c.id;
        }
        let claim = line.claim_with(rank, true);
        let id = claim.id;
        claims.push(claim);
        id
    }
}

tokio::task_local! {
    static PAGES: Pages;
}

#[derive(Clone)]
struct Pages {
    queue: Arc<Mutex<Queue>>,
    place: u64,
}

fn foreground() -> Rank {
    Arc::new(|| Priority::Foreground)
}

struct Waiter {
    rank: Option<Rank>,
    place: u64,
    kept: Option<u64>,
    tx: oneshot::Sender<Turn>,
}

impl Waiter {
    fn priority(&self) -> Priority {
        self.rank
            .as_ref()
            .map_or(Priority::Foreground, |rank| rank())
    }
}

struct Held {
    id: u64,
    rank: Rank,
    place: Option<u64>,
    lapses: bool,
    turns: usize,
    idle_since: Instant,
}

impl Held {
    fn holds(&self, p: Priority, place: u64) -> bool {
        let own = (self.rank)();
        own.served_before(p)
            || (own == p && p.pages_in_order() && self.place.is_some_and(|at| at < place))
    }

    fn lapses_at(&self) -> Option<Instant> {
        (self.lapses && self.turns == 0).then(|| self.idle_since + KEPT_BETWEEN_ASKS)
    }
}

enum Hold {
    Free,
    Held,
    Until(Instant),
}

#[derive(Default)]
struct Queue {
    busy: bool,
    waiting: VecDeque<Waiter>,
    claims: Vec<Held>,
    claimed: u64,
    arrived: u64,
    wake_at: Option<Instant>,
}

impl std::fmt::Debug for Queue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Queue")
            .field("busy", &self.busy)
            .field("waiting", &self.waiting.len())
            .finish()
    }
}

impl Queue {
    fn next(&mut self) -> Next {
        let mut at: Option<(usize, Priority, u64)> = None;
        for (i, w) in self.waiting.iter().enumerate() {
            let p = w.priority();
            let ahead = at.is_none_or(|(_, best, place)| {
                p.served_before(best) || (p == best && w.place < place)
            });
            if ahead {
                at = Some((i, p, w.place));
            }
        }
        let Some((i, p, place)) = at else {
            return Next::Idle;
        };
        match self.hold_for(p, place) {
            Hold::Free => {}
            Hold::Held => return Next::Idle,
            Hold::Until(at) => return Next::WakeAt(at),
        }
        let Some(w) = self.waiting.remove(i) else {
            return Next::Idle;
        };
        self.took(w.kept);
        Next::Hand(w.tx, w.kept)
    }

    fn hold_for(&self, p: Priority, place: u64) -> Hold {
        let now = Instant::now();
        let mut until: Option<Instant> = None;
        for c in self.claims.iter().filter(|c| c.holds(p, place)) {
            match c.lapses_at() {
                None => return Hold::Held,
                Some(at) if at > now => until = Some(until.map_or(at, |u| u.max(at))),
                Some(_) => {}
            }
        }
        until.map_or(Hold::Free, Hold::Until)
    }

    fn arrive(&mut self) -> u64 {
        self.arrived += 1;
        self.arrived
    }

    fn took(&mut self, kept: Option<u64>) {
        if let Some(c) = self.claims.iter_mut().find(|c| Some(c.id) == kept) {
            c.turns += 1;
        }
    }

    fn gave_back(&mut self, kept: Option<u64>) {
        if let Some(c) = self.claims.iter_mut().find(|c| Some(c.id) == kept) {
            c.turns = c.turns.saturating_sub(1);
            c.idle_since = Instant::now();
        }
    }

    fn wake(&mut self, at: Instant) -> Option<Instant> {
        if self.wake_at.is_some_and(|w| w <= at) {
            return None;
        }
        self.wake_at = Some(at);
        Some(at)
    }
}

enum Next {
    Idle,
    WakeAt(Instant),
    Hand(oneshot::Sender<Turn>, Option<u64>),
}

#[derive(Clone, Debug, Default)]
pub struct Line {
    queue: Arc<Mutex<Queue>>,
}

impl Line {
    pub async fn turn(&self) -> Turn {
        self.wait(RANK.try_with(Arc::clone).ok()).await
    }

    pub async fn turn_as(&self, priority: Priority) -> Turn {
        self.wait(Some(Arc::new(move || priority))).await
    }

    pub fn claim(&self) -> Claim {
        self.claim_with(rank(), false)
    }

    pub async fn in_pages<F: Future>(&self, work: F) -> F::Output {
        let claim = self.claim();
        let place = {
            let mut q = self.queue.lock();
            let place = q.arrive();
            if let Some(c) = q.claims.iter_mut().find(|c| c.id == claim.id) {
                c.place = Some(place);
            }
            place
        };
        let _claim = claim;
        let pages = Pages {
            queue: Arc::clone(&self.queue),
            place,
        };
        PAGES.scope(pages, work).await
    }

    fn claim_with(&self, rank: Rank, lapses: bool) -> Claim {
        let mut q = self.queue.lock();
        q.claimed += 1;
        let id = q.claimed;
        q.claims.push(Held {
            id,
            rank,
            place: None,
            lapses,
            turns: 0,
            idle_since: Instant::now(),
        });
        Claim {
            id,
            queue: Arc::clone(&self.queue),
        }
    }

    async fn wait(&self, rank: Option<Rank>) -> Turn {
        let kept = KEEP
            .try_with(|k| k.on(self, rank.clone().unwrap_or_else(foreground)))
            .ok();
        let (wait, wake) = {
            let mut q = self.queue.lock();
            if let Some(c) = q.claims.iter_mut().find(|c| Some(c.id) == kept) {
                c.rank = rank.clone().unwrap_or_else(foreground);
            }
            let priority = rank.as_ref().map_or(Priority::Foreground, |rank| rank());
            let place = PAGES
                .try_with(|p| Arc::ptr_eq(&p.queue, &self.queue).then_some(p.place))
                .ok()
                .flatten()
                .unwrap_or_else(|| q.arrive());
            let wake = match q.hold_for(priority, place) {
                Hold::Free if !q.busy => {
                    q.busy = true;
                    q.took(kept);
                    return Turn::on(&self.queue, kept);
                }
                Hold::Until(at) if !q.busy => q.wake(at),
                _ => None,
            };
            let (tx, rx) = oneshot::channel();
            q.waiting.push_back(Waiter {
                rank,
                place,
                kept,
                tx,
            });
            (rx, wake)
        };
        if let Some(at) = wake {
            wake_at(&self.queue, at);
        }
        wait.await
            .expect("a waiting ask's sender is only dropped by handing it the turn")
    }

    pub fn waiting(&self) -> (usize, usize) {
        let q = self.queue.lock();
        let foreground = q
            .waiting
            .iter()
            .filter(|w| w.priority() != Priority::Background)
            .count();
        (foreground, q.waiting.len() - foreground)
    }
}

#[derive(Debug)]
pub struct Turn {
    queue: Option<Arc<Mutex<Queue>>>,
    kept: Option<u64>,
}

impl Turn {
    fn on(queue: &Arc<Mutex<Queue>>, kept: Option<u64>) -> Self {
        Self {
            queue: Some(Arc::clone(queue)),
            kept,
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if let Some(queue) = self.queue.take() {
            queue.lock().gave_back(self.kept);
            hand_on(&queue, true);
        }
    }
}

#[derive(Debug)]
pub struct Claim {
    id: u64,
    queue: Arc<Mutex<Queue>>,
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.queue.lock().claims.retain(|c| c.id != self.id);
        hand_on(&self.queue, false);
    }
}

fn hand_on(queue: &Arc<Mutex<Queue>>, mut holding: bool) {
    loop {
        let next = {
            let mut q = queue.lock();
            if !holding && q.busy {
                return;
            }
            let next = q.next();
            q.busy = matches!(next, Next::Hand(..));
            match next {
                Next::Idle => return,
                Next::WakeAt(at) => match q.wake(at) {
                    Some(at) => {
                        drop(q);
                        wake_at(queue, at);
                        return;
                    }
                    None => return,
                },
                Next::Hand(tx, kept) => (tx, kept),
            }
        };
        let (tx, kept) = next;
        match tx.send(Turn::on(queue, kept)) {
            Ok(()) => return,
            Err(mut unwanted) => {
                unwanted.queue = None;
                queue.lock().gave_back(kept);
                holding = true;
            }
        }
    }
}

fn wake_at(queue: &Arc<Mutex<Queue>>, at: Instant) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let queue = Arc::clone(queue);
    runtime.spawn(async move {
        tokio::time::sleep_until(at).await;
        {
            let mut q = queue.lock();
            if q.wake_at == Some(at) {
                q.wake_at = None;
            }
        }
        hand_on(&queue, false);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::time::{Instant, sleep};

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    #[tokio::test]
    async fn unmarked_work_is_foreground_and_marked_work_is_background() {
        assert_eq!(priority(), Priority::Foreground);
        assert_eq!(behind(async { priority() }).await, Priority::Background);
    }

    #[tokio::test(start_paused = true)]
    async fn one_turn_at_a_time() {
        let line = Line::default();
        let began = Instant::now();
        let ask = |l: Line| async move {
            let _t = l.turn().await;
            sleep(secs(2)).await;
        };
        tokio::join!(ask(line.clone()), ask(line.clone()), ask(line.clone()));
        assert_eq!(began.elapsed(), secs(6));
    }

    #[tokio::test(start_paused = true)]
    async fn a_foreground_ask_goes_before_every_waiting_background_ask() {
        let line = Line::default();
        let order = Arc::new(Mutex::new(Vec::new()));
        let first = line.turn_as(Priority::Background).await;
        let mut waiting = Vec::new();
        for n in 0..3 {
            let (l, o) = (line.clone(), Arc::clone(&order));
            waiting.push(tokio::spawn(behind(async move {
                let _t = l.turn().await;
                o.lock().push(format!("background {n}"));
                sleep(secs(1)).await;
            })));
            tokio::task::yield_now().await;
        }
        let (l, o) = (line.clone(), Arc::clone(&order));
        let chart = tokio::spawn(async move {
            let asked = Instant::now();
            let _t = l.turn().await;
            o.lock().push("chart".to_owned());
            asked.elapsed()
        });
        tokio::task::yield_now().await;
        assert_eq!(line.waiting(), (1, 3));
        sleep(secs(1)).await;
        drop(first);
        let waited = chart.await.unwrap();
        for w in waiting {
            w.await.unwrap();
        }
        assert_eq!(waited, secs(1));
        assert_eq!(
            *order.lock(),
            ["chart", "background 0", "background 1", "background 2"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn bars_go_first_then_studies_then_scrollback_then_big_trades_prints_then_background() {
        let line = Line::default();
        let held = line.turn_as(Priority::Foreground).await;
        let order = Arc::new(Mutex::new(Vec::new()));
        let ask = |name: &'static str, priority: Priority| {
            let (l, o) = (line.clone(), Arc::clone(&order));
            tokio::spawn(async move {
                let _t = l.turn_as(priority).await;
                o.lock().push(name);
            })
        };
        let asks = [
            ask("download", Priority::Background),
            ask("model", Priority::Prints),
            ask("older bars", Priority::Scrollback),
            ask("ticks", Priority::Foreground),
            ask("minutes", Priority::Foreground),
            ask("bars", Priority::Bars),
        ];
        for _ in 0..6 {
            tokio::task::yield_now().await;
        }
        assert_eq!(line.waiting(), (5, 1));
        drop(held);
        for a in asks {
            a.await.unwrap();
        }
        assert_eq!(
            *order.lock(),
            [
                "bars",
                "ticks",
                "minutes",
                "older bars",
                "model",
                "download"
            ]
        );
    }

    async fn two_pages_then_an_ask_of_the_same_rank(priority: Priority) -> Vec<&'static str> {
        let line = Line::default();
        let order = Arc::new(Mutex::new(Vec::new()));
        let (l, o) = (line.clone(), Arc::clone(&order));
        let rank = || -> Rank { Arc::new(move || priority) };
        let replay = tokio::spawn(ranked(rank(), async move {
            l.in_pages(async {
                for page in ["page 1", "page 2"] {
                    let _t = l.turn().await;
                    o.lock().push(page);
                    sleep(secs(1)).await;
                }
            })
            .await;
        }));
        tokio::task::yield_now().await;
        let (l, o) = (line.clone(), Arc::clone(&order));
        let ask = tokio::spawn(ranked(rank(), async move {
            let _t = l.turn().await;
            o.lock().push("ask");
        }));
        replay.await.unwrap();
        ask.await.unwrap();
        order.lock().clone()
    }

    #[tokio::test(start_paused = true)]
    async fn a_study_s_paged_answer_keeps_its_place_ahead_of_asks_that_came_after_it() {
        assert_eq!(
            two_pages_then_an_ask_of_the_same_rank(Priority::Foreground).await,
            ["page 1", "page 2", "ask"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn prints_and_downloads_share_the_line_page_by_page() {
        for rank in [Priority::Prints, Priority::Background] {
            assert_eq!(
                two_pages_then_an_ask_of_the_same_rank(rank).await,
                ["page 1", "ask", "page 2"],
                "{rank:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_ask_whose_work_comes_into_view_goes_first() {
        let line = Line::default();
        let held = line.turn_as(Priority::Background).await;
        let order = Arc::new(Mutex::new(Vec::new()));
        let shown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ask = |name: &'static str, rank: Rank| {
            let (l, o) = (line.clone(), Arc::clone(&order));
            tokio::spawn(ranked(rank, async move {
                let _t = l.turn().await;
                o.lock().push(name);
            }))
        };
        let download = ask("download", Arc::new(|| Priority::Background));
        tokio::task::yield_now().await;
        let s = Arc::clone(&shown);
        let recording = ask(
            "recording",
            Arc::new(move || {
                if s.load(std::sync::atomic::Ordering::Relaxed) {
                    Priority::Foreground
                } else {
                    Priority::Background
                }
            }),
        );
        tokio::task::yield_now().await;
        assert_eq!(line.waiting(), (0, 2));
        shown.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(line.waiting(), (1, 1));
        drop(held);
        recording.await.unwrap();
        download.await.unwrap();
        assert_eq!(*order.lock(), ["recording", "download"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_paged_reply_keeps_the_line_from_lower_ranks_between_its_pages() {
        let line = Line::default();
        let order = Arc::new(Mutex::new(Vec::new()));
        let (l, o) = (line.clone(), Arc::clone(&order));
        let pages = tokio::spawn(ranked(Arc::new(|| Priority::Prints), async move {
            let _claim = l.claim();
            for n in 0..3 {
                let _t = l.turn().await;
                o.lock().push(format!("page {n}"));
                sleep(secs(3)).await;
            }
        }));
        tokio::task::yield_now().await;
        let ask = |name: &'static str, priority: Priority| {
            let (l, o) = (line.clone(), Arc::clone(&order));
            tokio::spawn(async move {
                let _t = l.turn_as(priority).await;
                o.lock().push(name.to_owned());
                sleep(secs(1)).await;
            })
        };
        let download = ask("download", Priority::Background);
        sleep(secs(1)).await;
        let study = ask("study", Priority::Foreground);
        pages.await.unwrap();
        study.await.unwrap();
        download.await.unwrap();
        assert_eq!(
            *order.lock(),
            ["page 0", "study", "page 1", "page 2", "download"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_lower_ask_at_an_idle_line_waits_for_an_open_claim_to_end() {
        let line = Line::default();
        let claim = ranked(Arc::new(|| Priority::Prints), async { line.claim() }).await;
        let l = line.clone();
        let download = tokio::spawn(async move { drop(l.turn_as(Priority::Background).await) });
        tokio::task::yield_now().await;
        assert_eq!(line.waiting(), (0, 1));
        let study = tokio::time::timeout(secs(1), line.turn_as(Priority::Foreground))
            .await
            .expect("a higher ask goes at once");
        drop(study);
        assert!(!download.is_finished());
        drop(claim);
        tokio::time::timeout(secs(1), download)
            .await
            .expect("the claim's end hands the line on")
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_kept_run_of_asks_holds_the_line_from_lower_ranks_between_its_asks() {
        let line = Line::default();
        let order = Arc::new(Mutex::new(Vec::new()));
        let (l, o) = (line.clone(), Arc::clone(&order));
        let run = tokio::spawn(ranked(
            Arc::new(|| Priority::Prints),
            kept(async move {
                for n in 0..3 {
                    {
                        let _t = l.turn().await;
                        o.lock().push(format!("piece {n}"));
                        sleep(secs(2)).await;
                    }
                    sleep(Duration::from_millis(100)).await;
                }
                sleep(secs(5)).await;
            }),
        ));
        tokio::task::yield_now().await;
        let (l, o) = (line.clone(), Arc::clone(&order));
        let asked = Instant::now();
        let download = tokio::spawn(async move {
            let _t = l.turn_as(Priority::Background).await;
            o.lock().push("download".to_owned());
            asked.elapsed()
        });
        let waited = download.await.unwrap();
        assert_eq!(*order.lock(), ["piece 0", "piece 1", "piece 2", "download"]);
        assert_eq!(waited, Duration::from_millis(6_200) + KEPT_BETWEEN_ASKS);
        run.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_kept_run_lets_a_study_in_between_its_asks() {
        let line = Line::default();
        let order = Arc::new(Mutex::new(Vec::new()));
        let (l, o) = (line.clone(), Arc::clone(&order));
        let run = tokio::spawn(ranked(
            Arc::new(|| Priority::Prints),
            kept(async move {
                for n in 0..2 {
                    let _t = l.turn().await;
                    o.lock().push(format!("piece {n}"));
                    sleep(secs(2)).await;
                }
            }),
        ));
        tokio::task::yield_now().await;
        let (l, o) = (line.clone(), Arc::clone(&order));
        let study = tokio::spawn(async move {
            let _t = l.turn_as(Priority::Foreground).await;
            o.lock().push("study".to_owned());
        });
        study.await.unwrap();
        run.await.unwrap();
        assert_eq!(*order.lock(), ["piece 0", "study", "piece 1"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiter_that_gave_up_passes_its_turn_on() {
        let line = Line::default();
        let held = line.turn().await;
        let gave_up = tokio::time::timeout(secs(1), line.turn()).await;
        assert!(gave_up.is_err());
        let l = line.clone();
        let next = tokio::spawn(async move { drop(l.turn().await) });
        tokio::task::yield_now().await;
        drop(held);
        tokio::time::timeout(secs(1), next)
            .await
            .expect("the turn reached the waiter behind the one that gave up")
            .unwrap();
        let _again = tokio::time::timeout(secs(1), line.turn())
            .await
            .expect("the line is free once every turn ended");
    }

    #[tokio::test(start_paused = true)]
    async fn a_spawned_task_keeps_no_mark_of_the_work_that_spawned_it() {
        let inner = behind(async { tokio::spawn(async { priority() }).await.unwrap() }).await;
        assert_eq!(inner, Priority::Foreground);
    }
}
