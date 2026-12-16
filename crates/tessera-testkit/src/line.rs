use std::future::Future;
use std::num::NonZeroU32;
use std::time::Duration;

use tessera_market::line::{self, Priority};

#[derive(Clone, Debug)]
pub struct Line {
    prints_per_second: NonZeroU32,
    first_answer: Duration,
    reply_stop: Option<NonZeroU32>,
    turns: line::Line,
}

impl Line {
    pub fn new(
        prints_per_second: NonZeroU32,
        first_answer: Duration,
        reply_stop: Option<NonZeroU32>,
    ) -> Self {
        Self {
            prints_per_second,
            first_answer,
            reply_stop,
            turns: line::Line::default(),
        }
    }

    pub fn reply_cap(&self, priority: Priority) -> usize {
        let fits = f64::from(self.prints_per_second.get()) * priority.turn().as_secs_f64();
        let stop = self.reply_stop.map_or(usize::MAX, |s| s.get() as usize);
        (fits as usize).min(stop).max(1)
    }

    pub async fn silent(&self, deadline: Duration) {
        let _turn = self.turns.turn().await;
        tokio::time::sleep(deadline).await;
    }

    pub fn claim(&self) -> line::Claim {
        self.turns.claim()
    }

    pub async fn send(&self, rows: usize) {
        let _turn = self.turns.turn().await;
        self.answer(rows).await;
    }

    pub async fn send_replies(&self, prints: usize) {
        let _pages = self.claim();
        let mut left = prints;
        while left > 0 {
            let _turn = self.turns.turn().await;
            let reply = left.min(self.reply_cap(line::priority()));
            self.answer(reply).await;
            left -= reply;
        }
    }

    async fn answer(&self, rows: usize) {
        tokio::time::sleep(self.first_answer + self.streams(rows)).await;
    }

    pub async fn serve<T>(
        &self,
        work: impl Future<Output = T>,
        rows: impl FnOnce(&T) -> usize,
    ) -> T {
        let turn = self.turns.turn().await;
        let began = tokio::time::Instant::now();
        let out = work.await;
        tokio::time::sleep_until(began + self.first_answer + self.streams(rows(&out))).await;
        drop(turn);
        out
    }

    pub async fn serve_replies<T>(
        &self,
        work: impl Future<Output = T>,
        prints: impl FnOnce(&T) -> usize,
    ) -> T {
        let _pages = self.claim();
        let mut left = 0;
        let out = self
            .serve(work, |out| {
                let all = prints(out);
                let first = all.min(self.reply_cap(line::priority()));
                left = all - first;
                first
            })
            .await;
        while left > 0 {
            let _turn = self.turns.turn().await;
            let reply = left.min(self.reply_cap(line::priority()));
            self.answer(reply).await;
            left -= reply;
        }
        out
    }

    fn streams(&self, rows: usize) -> Duration {
        Duration::from_secs_f64(rows as f64 / f64::from(self.prints_per_second.get()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::time::Instant;

    fn line() -> Line {
        Line::new(
            NonZeroU32::new(10_000).expect("10,000 is not zero"),
            Duration::from_secs(1),
            None,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn a_send_takes_its_first_answer_then_its_rows_at_the_line_rate() {
        let began = Instant::now();
        line().send(100_000).await;
        assert_eq!(began.elapsed(), Duration::from_secs(11));
    }

    #[tokio::test(start_paused = true)]
    async fn the_line_serves_one_request_at_a_time() {
        let line = line();
        let began = Instant::now();
        let big = line.send(100_000);
        let small = async {
            tokio::task::yield_now().await;
            line.send(10_000).await;
            began.elapsed()
        };
        let ((), small_done) = tokio::join!(big, small);
        assert_eq!(small_done, Duration::from_secs(13));
    }

    #[tokio::test(start_paused = true)]
    async fn a_background_replay_streams_in_turns_a_chart_ask_can_cut_into() {
        let line = line();
        let began = Instant::now();
        let download = line::behind(line.send_replies(50_000));
        let chart = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            line.send(1_000).await;
            began.elapsed()
        };
        let ((), chart_done) = tokio::join!(download, chart);
        assert_eq!(chart_done, Duration::from_millis(3_100));
        assert_eq!(began.elapsed(), Duration::from_millis(11_100));
    }

    #[tokio::test(start_paused = true)]
    async fn a_download_waits_for_the_whole_prints_replay_not_just_its_page() {
        let line = line();
        let began = Instant::now();
        let prints = line::ranked(Arc::new(|| Priority::Prints), line.send_replies(60_000));
        let download = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            line::behind(line.send(1_000)).await;
            began.elapsed()
        };
        let ((), download_done) = tokio::join!(prints, download);
        assert_eq!(download_done, Duration::from_millis(9_100));
    }

    #[tokio::test(start_paused = true)]
    async fn a_replay_promoted_while_it_waits_pages_at_its_new_rank() {
        let line = line();
        let promoted = Arc::new(AtomicBool::new(false));
        let rank: line::Rank = {
            let promoted = Arc::clone(&promoted);
            Arc::new(move || {
                if promoted.load(Ordering::SeqCst) {
                    Priority::Foreground
                } else {
                    Priority::Background
                }
            })
        };
        let began = Instant::now();
        let chart = line.send(10_000);
        let replay = async {
            tokio::task::yield_now().await;
            line::ranked(rank, line.send_replies(30_000)).await;
            began.elapsed()
        };
        let promote = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            promoted.store(true, Ordering::SeqCst);
        };
        let ((), replay_done, ()) = tokio::join!(chart, replay, promote);
        assert_eq!(replay_done, Duration::from_secs(6));
    }
}
