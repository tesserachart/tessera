use std::sync::Arc;

use serde_json::{Value, json};
use tessera_core::Timestamp;
use tessera_core::clock::ManualClock;
use tessera_core::origin::Origin;
use tessera_host::{EventBus, RuntimeModule};
use tessera_market::history::BarCache;
use tessera_market::{MarketModule, MarketRouter, MockConfig, MockMarket};
use tessera_store::bars::BarStore;
use tessera_tools::{ToolCtx, ToolRegistry};

fn now() -> Timestamp {
    Timestamp::parse(tessera_market::mock::FROZEN_AT).unwrap()
}

fn desk() -> (Arc<MarketRouter>, ToolRegistry) {
    let clock = Arc::new(ManualClock::new(now()));
    let router = MarketRouter::new();
    router
        .add(Arc::new(MockMarket::new(MockConfig::new(clock.clone()))))
        .unwrap();
    let store = Arc::new(BarStore::open_in_memory().unwrap());
    router.set_bar_cache(BarCache::new(store as _, clock as _));
    let module = MarketModule::new(Arc::clone(&router), Arc::new(EventBus::new()));
    let mut tools = ToolRegistry::new();
    module.register_tools(&mut tools).unwrap();
    (router, tools)
}

async fn warm(tools: &ToolRegistry) -> Value {
    tools
        .get("market.get_candles")
        .unwrap()
        .call_json(
            &ToolCtx::new(Origin::User, now()),
            json!({"instrument": "NQ", "tf": "5m", "limit": 50, "warm": true}),
        )
        .await
        .unwrap()
        .value
}

#[tokio::test(start_paused = true)]
async fn a_warm_read_answers_from_kept_bars_and_says_so_while_the_charts_on_screen_keep_loading() {
    let (router, tools) = desk();
    let chart_loading = router.foreground().enter();
    let kept = warm(&tools).await;
    assert_eq!(kept["keptOnly"], json!(true));
    assert_eq!(kept["bars"], json!([]));
    drop(chart_loading);
    let read = warm(&tools).await;
    assert_eq!(read.get("keptOnly"), None);
    assert_eq!(read["bars"].as_array().unwrap().len(), 50);
}
