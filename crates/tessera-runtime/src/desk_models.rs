use std::sync::{Arc, Weak};
use std::time::Duration;

use tessera_host::{BusEvent, EventBus};
use tessera_market::MarketRouter;
use tessera_market::hub::MarketHub;
use tessera_protocol::topics::names;
use tokio::sync::broadcast::{Receiver, error::RecvError};
use tokio::task::JoinHandle;

use crate::layout::LayoutService;

const RESOLVE_EVERY: Duration = Duration::from_secs(60);

pub fn spawn(
    hub: Arc<MarketHub>,
    market: &MarketRouter,
    layouts: &Arc<LayoutService>,
    bus: &EventBus,
) -> JoinHandle<()> {
    let layouts: Weak<LayoutService> = Arc::downgrade(layouts);
    let mut connections = market.changes();
    let mut changed = bus.subscribe(names::LAYOUT).map(|(rx, _)| rx);
    tokio::spawn(async move {
        let mut every = tokio::time::interval(RESOLVE_EVERY);
        loop {
            tokio::select! {
                _ = every.tick() => {}
                r = connections.changed() => if r.is_err() { return },
                () = layout_changed(&mut changed) => {}
            }
            let Some(desk) = layouts.upgrade() else {
                return;
            };
            hub.keep_models(&desk.big_trade_markets());
        }
    })
}

async fn layout_changed(changed: &mut Option<Receiver<Arc<BusEvent>>>) {
    match changed {
        Some(rx) => {
            if let Err(RecvError::Closed) = rx.recv().await {
                *changed = None;
            }
        }
        None => std::future::pending().await,
    }
}
