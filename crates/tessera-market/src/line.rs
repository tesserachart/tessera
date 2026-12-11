use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::oneshot;

pub const FOREGROUND_TURN: Duration = Duration::from_secs(10);
pub const BACKGROUND_TURN: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    Foreground,
    Background,
}

impl Priority {
    pub fn turn(self) -> Duration {
        match self {
            Priority::Foreground => FOREGROUND_TURN,
            Priority::Background => BACKGROUND_TURN,
        }
    }
}

pub type Rank = Arc<dyn Fn() -> Priority + Send + Sync>;

tokio::task_local! {
    static RANK: Rank;
}

pub fn priority() -> Priority {
    RANK.try_with(|rank| rank()).unwrap_or(Priority::Foreground)
}

pub async fn behind<F: Future>(work: F) -> F::Output {
    ranked(Arc::new(|| Priority::Background), work).await
}

pub async fn ranked<F: Future>(rank: Rank, work: F) -> F::Output {
    RANK.scope(rank, work).await
}

struct Waiter {
    rank: Option<Rank>,
    tx: oneshot::Sender<Turn>,
}

impl Waiter {
    fn priority(&self) -> Priority {
        self.rank
            .as_ref()
            .map_or(Priority::Foreground, |rank| rank())
    }
}

#[derive(Default)]
struct Queue {
    busy: bool,
    waiting: VecDeque<Waiter>,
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
    fn next(&mut self) -> Option<oneshot::Sender<Turn>> {
        let at = self
            .waiting
            .iter()
            .position(|w| w.priority() == Priority::Foreground)
            .unwrap_or(0);
        self.waiting.remove(at).map(|w| w.tx)
    }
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

    async fn wait(&self, rank: Option<Rank>) -> Turn {
        let wait = {
            let mut q = self.queue.lock();
            if !q.busy {
                q.busy = true;
                return Turn::on(&self.queue);
            }
            let (tx, rx) = oneshot::channel();
            q.waiting.push_back(Waiter { rank, tx });
            rx
        };
        wait.await
            .expect("a waiting ask's sender is only dropped by handing it the turn")
    }

    pub fn waiting(&self) -> (usize, usize) {
        let q = self.queue.lock();
        let foreground = q
            .waiting
            .iter()
            .filter(|w| w.priority() == Priority::Foreground)
            .count();
        (foreground, q.waiting.len() - foreground)
    }
}

#[derive(Debug)]
pub struct Turn {
    queue: Option<Arc<Mutex<Queue>>>,
}

impl Turn {
    fn on(queue: &Arc<Mutex<Queue>>) -> Self {
        Self {
            queue: Some(Arc::clone(queue)),
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let Some(queue) = self.queue.take() else {
            return;
        };
        loop {
            let next = {
                let mut q = queue.lock();
                let next = q.next();
                q.busy = next.is_some();
                next
            };
            let Some(next) = next else {
                return;
            };
            match next.send(Turn::on(&queue)) {
                Ok(()) => return,
                Err(mut unwanted) => {
                    unwanted.queue = None;
                }
            }
        }
    }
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
