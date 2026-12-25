use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;
use std::time::Duration;

use chrono::NaiveDate;
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use parking_lot::Mutex;
use rithmic_rs::rti::messages::RithmicMessage;
use rithmic_rs::rti::{FrontMonthContractUpdate, ResponseReferenceData};
use tessera_core::health::ConnectionPhase;
use tessera_core::instrument::InstrumentId;
use tessera_core::session::SessionCalendar;
use tessera_core::time::Timestamp;
use tessera_market::MarketError;

use crate::feeds::FeedKey;
use crate::map::Grid;
use crate::session::{Session, silent};
use crate::symbols;
use crate::templates::Template;

const PUSH_FRONT_MONTH_ROLLS: bool = true;

pub const PAST_CONTRACT_ANSWER: Duration = Duration::from_secs(5);

pub type Reference = Arc<ResponseReferenceData>;

type Reply<V> = Result<V, MarketError>;

type Asked<V> = Result<Reply<V>, MarketError>;

type Asking<V> = Shared<BoxFuture<'static, Asked<V>>>;

enum Slot<V> {
    Kept(Reply<V>),
    Asking(Asking<V>),
}

struct Kept<K, V> {
    slots: Mutex<HashMap<K, Slot<V>>>,
}

impl<K, V> Default for Kept<K, V> {
    fn default() -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
        }
    }
}

impl<K, V> Kept<K, V>
where
    K: Eq + Hash + Clone,
    V: Clone + Send + Sync + 'static,
{
    async fn get_or_ask(
        &self,
        key: &K,
        ask: impl FnOnce() -> BoxFuture<'static, Asked<V>>,
    ) -> Reply<V> {
        let asking = {
            let mut slots = self.slots.lock();
            match slots.get(key) {
                Some(Slot::Kept(reply)) => return reply.clone(),
                Some(Slot::Asking(a)) => a.clone(),
                None => {
                    let a = ask().shared();
                    slots.insert(key.clone(), Slot::Asking(a.clone()));
                    a
                }
            }
        };
        let asked = asking.clone().await;
        let mut slots = self.slots.lock();
        if matches!(slots.get(key), Some(Slot::Asking(a)) if a.ptr_eq(&asking)) {
            match &asked {
                Ok(reply) => {
                    slots.insert(key.clone(), Slot::Kept(reply.clone()));
                }
                Err(_) => {
                    slots.remove(key);
                }
            }
        }
        asked?
    }

    fn kept(&self, key: &K) -> Option<Reply<V>> {
        match self.slots.lock().get(key)? {
            Slot::Kept(reply) => Some(reply.clone()),
            Slot::Asking(_) => None,
        }
    }

    fn keep(&self, key: K, reply: Reply<V>) {
        self.slots.lock().insert(key, Slot::Kept(reply));
    }

    fn forget(&self, key: &K) {
        self.slots.lock().remove(key);
    }

    fn forget_all(&self) {
        self.slots.lock().clear();
    }

    fn forget_refusals(&self) {
        self.slots
            .lock()
            .retain(|_, slot| !matches!(slot, Slot::Kept(Err(_))));
    }
}

#[derive(Default)]
pub(crate) struct Lookups {
    fronts: Kept<FeedKey, InstrumentId>,
    references: Kept<FeedKey, Reference>,
    retired: Kept<FeedKey, bool>,
    last_fronts: Mutex<HashMap<FeedKey, InstrumentId>>,
}

impl Lookups {
    pub(crate) fn is_front(&self, id: &InstrumentId) -> bool {
        self.last_fronts.lock().values().any(|f| f == id)
    }

    pub(crate) fn rolled(&self, update: &FrontMonthContractUpdate) {
        let (Some(root), Some(exchange)) = (&update.symbol, &update.exchange) else {
            return;
        };
        let key = (root.clone(), exchange.clone());
        let Some(symbol) = &update.trading_symbol else {
            self.fronts.forget(&key);
            return;
        };
        let trading_exchange = update.trading_exchange.as_deref().unwrap_or(exchange);
        let id = symbols::instrument_id(symbol, trading_exchange);
        self.last_fronts.lock().insert(key.clone(), id.clone());
        self.fronts.keep(key, Ok(id));
    }

    pub(crate) fn logged_in_again(&self) {
        self.fronts.forget_all();
        self.references.forget_refusals();
    }

    pub(crate) fn before_front(&self, contract: &FeedKey) -> bool {
        let year = symbols::reference_year();
        let Some(asked) = symbols::parse_contract(&contract.0, year) else {
            return false;
        };
        let root = (asked.root.clone(), contract.1.clone());
        let Some(front) = self.last_fronts.lock().get(&root).cloned() else {
            return false;
        };
        let Some(front) = symbols::parse_instrument_id(&front)
            .and_then(|(symbol, _)| symbols::parse_contract(&symbol, year))
        else {
            return false;
        };
        (asked.year, asked.month.number()) < (front.year, front.month.number())
    }

    fn front_expired(&self, root: &FeedKey, today: NaiveDate) -> bool {
        let Some(Ok(front)) = self.fronts.kept(root) else {
            return false;
        };
        let Some(contract) = symbols::parse_instrument_id(&front) else {
            return false;
        };
        let Some(Ok(reference)) = self.references.kept(&contract) else {
            return false;
        };
        reference
            .expiration_date
            .as_deref()
            .and_then(symbols::parse_yyyymmdd)
            .is_some_and(|expiry| expiry < today)
    }
}

pub(crate) async fn front_month(
    session: &Arc<Session>,
    root: &str,
    exchange: &str,
) -> Result<InstrumentId, MarketError> {
    let key = (root.to_owned(), exchange.to_owned());
    let lookups = &session.lookups;
    if lookups.front_expired(
        &key,
        SessionCalendar::CmeGlobex.trade_date(Timestamp::now()),
    ) {
        lookups.fronts.forget(&key);
    }
    let (s, k) = (Arc::clone(session), key.clone());
    lookups
        .fronts
        .get_or_ask(&key, move || ask_front_month(s, k).boxed())
        .await
}

async fn ask_front_month(session: Arc<Session>, root: FeedKey) -> Asked<InstrumentId> {
    let h = session.ticker()?;
    let r = session
        .request(
            Template::FrontMonthContract,
            h.get_front_month_contract(&root.0, &root.1, PUSH_FRONT_MONTH_ROLLS),
        )
        .await?;
    if let Some(e) = &r.error {
        return Ok(Err(MarketError::UnknownInstrument(format!(
            "{}: {}",
            root.0,
            session.redact(e)
        ))));
    }
    let RithmicMessage::ResponseFrontMonthContract(f) = r.message else {
        return Err(MarketError::Unavailable(
            "unexpected reply to a front-month request".into(),
        ));
    };
    let Some(symbol) = f.trading_symbol else {
        return Ok(Err(MarketError::UnknownInstrument(root.0)));
    };
    let exchange = f.trading_exchange.unwrap_or_else(|| root.1.clone());
    let id = symbols::instrument_id(&symbol, &exchange);
    session.lookups.last_fronts.lock().insert(root, id.clone());
    Ok(Ok(id))
}

pub(crate) async fn reference(
    session: &Arc<Session>,
    contract: &FeedKey,
) -> Result<Reference, MarketError> {
    let (s, k) = (Arc::clone(session), contract.clone());
    session
        .lookups
        .references
        .get_or_ask(contract, move || ask_reference(s, k).boxed())
        .await
}

pub(crate) async fn retired(
    session: &Arc<Session>,
    contract: &FeedKey,
    replay: impl Future<Output = Result<(), MarketError>> + Send + 'static,
) -> bool {
    let verdict = async move {
        match replay.await {
            Ok(()) => Ok(Ok(false)),
            Err(MarketError::Expired(_)) => Ok(Ok(true)),
            Err(e) => Err(e),
        }
    };
    session
        .lookups
        .retired
        .get_or_ask(contract, move || verdict.boxed())
        .await
        .unwrap_or(false)
}

async fn ask_reference(session: Arc<Session>, contract: FeedKey) -> Asked<Reference> {
    let h = session.ticker()?;
    let unknown = || {
        Ok(Err(MarketError::UnknownInstrument(
            symbols::instrument_id(&contract.0, &contract.1).to_string(),
        )))
    };
    let asking = h.get_reference_data(&contract.0, &contract.1);
    let r = if session.lookups.before_front(&contract) {
        let wait = PAST_CONTRACT_ANSWER.min(session.opts.request_timeout);
        match session
            .answer_within(Template::ReferenceData, wait, asking)
            .await?
        {
            Some(r) => r,
            // Rithmic sends no reply at all to reference data for some expired contracts.
            None if session.phase() == ConnectionPhase::Live => return unknown(),
            None => return Err(silent(Template::ReferenceData, wait)),
        }
    } else {
        session.request(Template::ReferenceData, asking).await?
    };
    if r.error.is_some() {
        return unknown();
    }
    let RithmicMessage::ResponseReferenceData(data) = r.message else {
        return unknown();
    };
    // Rithmic answers an unlisted contract with an empty reference-data reply (`no data`).
    if data.symbol.is_none() && data.product_code.is_none() && data.exchange.is_none() {
        return unknown();
    }
    if let Some(tick) = symbols::reference_tick(&data) {
        session.feeds.set_grid(&contract, Grid::of(tick));
    }
    Ok(Ok(Arc::new(data)))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn counting(
        asked: &Arc<AtomicUsize>,
        answer: Asked<u32>,
    ) -> impl FnOnce() -> BoxFuture<'static, Asked<u32>> + use<> {
        let asked = Arc::clone(asked);
        move || {
            async move {
                asked.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
                answer
            }
            .boxed()
        }
    }

    #[tokio::test]
    async fn callers_asking_at_once_share_one_request_and_later_ones_read_the_answer() {
        let kept: Kept<&str, u32> = Kept::default();
        let asked = Arc::new(AtomicUsize::new(0));
        let all = futures::future::join_all(
            (0..8).map(|_| kept.get_or_ask(&"NQ", counting(&asked, Ok(Ok(7))))),
        )
        .await;
        assert!(all.iter().all(|r| r == &Ok(7)));
        assert_eq!(
            kept.get_or_ask(&"NQ", counting(&asked, Ok(Ok(9)))).await,
            Ok(7)
        );
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_refusal_is_kept_and_a_lost_request_is_asked_again() {
        let kept: Kept<&str, u32> = Kept::default();
        let asked = Arc::new(AtomicUsize::new(0));
        let unknown = MarketError::UnknownInstrument("XYZ".into());
        let lost = MarketError::Unavailable("no answer".into());
        assert_eq!(
            kept.get_or_ask(&"XYZ", counting(&asked, Ok(Err(unknown.clone()))))
                .await,
            Err(unknown.clone())
        );
        assert_eq!(
            kept.get_or_ask(&"XYZ", counting(&asked, Ok(Ok(1)))).await,
            Err(unknown)
        );
        assert_eq!(
            kept.get_or_ask(&"ES", counting(&asked, Err(lost.clone())))
                .await,
            Err(lost)
        );
        assert_eq!(
            kept.get_or_ask(&"ES", counting(&asked, Ok(Ok(2)))).await,
            Ok(2)
        );
        assert_eq!(asked.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn an_answer_kept_while_a_request_was_out_wins_over_that_request() {
        let kept: Kept<&str, u32> = Kept::default();
        let asked = Arc::new(AtomicUsize::new(0));
        let out = kept.get_or_ask(&"NQ", counting(&asked, Ok(Ok(1))));
        let (answer, ()) = futures::join!(out, async { kept.keep("NQ", Ok(2)) });
        assert_eq!(answer, Ok(1));
        assert_eq!(kept.kept(&"NQ"), Some(Ok(2)));
    }

    #[test]
    fn a_logout_forgets_front_months_and_refusals_but_keeps_reference_data() {
        let lookups = Lookups::default();
        let nq = ("NQ".to_owned(), "CME".to_owned());
        let nqz6 = ("NQZ6".to_owned(), "CME".to_owned());
        let gone = ("NQH4".to_owned(), "CME".to_owned());
        lookups
            .fronts
            .keep(nq.clone(), Ok(symbols::instrument_id("NQZ6", "CME")));
        lookups
            .references
            .keep(nqz6.clone(), Ok(Arc::new(ResponseReferenceData::default())));
        lookups.references.keep(
            gone.clone(),
            Err(MarketError::UnknownInstrument("NQH4".into())),
        );
        lookups.logged_in_again();
        assert!(lookups.fronts.kept(&nq).is_none());
        assert!(lookups.references.kept(&nqz6).is_some());
        assert!(lookups.references.kept(&gone).is_none());
    }

    #[test]
    fn a_pushed_roll_replaces_the_front_month() {
        let lookups = Lookups::default();
        let nq = ("NQ".to_owned(), "CME".to_owned());
        let (z6, h7) = (
            symbols::instrument_id("NQZ6", "CME"),
            symbols::instrument_id("NQH7", "CME"),
        );
        lookups.fronts.keep(nq.clone(), Ok(z6.clone()));
        lookups.last_fronts.lock().insert(nq.clone(), z6.clone());
        let mut update = FrontMonthContractUpdate::default();
        update.symbol = Some("NQ".into());
        update.exchange = Some("CME".into());
        update.trading_symbol = Some("NQH7".into());
        lookups.rolled(&update);
        assert_eq!(lookups.fronts.kept(&nq), Some(Ok(h7.clone())));
        assert!(lookups.is_front(&h7));
        assert!(!lookups.is_front(&z6));
    }

    #[test]
    fn a_front_month_past_its_expiry_is_asked_again() {
        let lookups = Lookups::default();
        let nq = ("NQ".to_owned(), "CME".to_owned());
        let nqz6 = ("NQZ6".to_owned(), "CME".to_owned());
        lookups
            .fronts
            .keep(nq.clone(), Ok(symbols::instrument_id("NQZ6", "CME")));
        let mut reference = ResponseReferenceData::default();
        reference.expiration_date = Some("20261218".into());
        lookups.references.keep(nqz6, Ok(Arc::new(reference)));
        let day = |d| NaiveDate::from_ymd_opt(2026, 12, d).unwrap();
        assert!(!lookups.front_expired(&nq, day(18)));
        assert!(lookups.front_expired(&nq, day(19)));
    }
}
