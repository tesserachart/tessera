use std::collections::HashMap;

use parking_lot::Mutex;
use tessera_core::health::{ConnectionPhase, HealthStatus, ProviderHealth, ProviderKind};

#[derive(Clone, Debug, PartialEq)]
struct Standing {
    status: HealthStatus,
    connection: Option<ConnectionPhase>,
    accounts: Option<ConnectionPhase>,
}

impl Standing {
    fn of(p: &ProviderHealth) -> Self {
        Self {
            status: p.status,
            connection: p.connection.clone(),
            accounts: p.accounts.clone(),
        }
    }
}

#[derive(Default)]
pub struct HealthLog {
    seen: Mutex<HashMap<(String, ProviderKind), Standing>>,
}

impl HealthLog {
    pub fn note(&self, providers: &[ProviderHealth]) {
        for line in self.changes(providers) {
            tracing::info!("{line}");
        }
    }

    fn changes(&self, providers: &[ProviderHealth]) -> Vec<String> {
        let mut seen = self.seen.lock();
        seen.retain(|(id, kind), _| {
            providers
                .iter()
                .any(|p| p.provider_id == *id && p.kind == *kind)
        });
        let mut lines = Vec::new();
        for p in providers {
            let now = Standing::of(p);
            let before = seen.insert((p.provider_id.clone(), p.kind), now.clone());
            if before.as_ref() != Some(&now) {
                lines.push(described(p, before.map(|b| b.status)));
            }
        }
        lines
    }
}

fn described(p: &ProviderHealth, before: Option<HealthStatus>) -> String {
    let mut line = format!("health {} {:?}: ", p.provider_id, p.kind);
    if let Some(before) = before {
        line.push_str(&format!("{before:?} -> "));
    }
    line.push_str(&format!("{:?}", p.status));
    if let Some(phase) = &p.connection {
        line.push_str(&format!("; connection {phase:?}"));
    }
    if let Some(phase) = &p.accounts {
        line.push_str(&format!("; accounts {phase:?}"));
    }
    if let Some(reason) = p.message.as_deref().filter(|m| !m.trim().is_empty()) {
        line.push_str(&format!("; {reason}"));
    }
    line
}

#[cfg(test)]
mod tests {
    use tessera_core::time::Timestamp;

    use super::*;

    fn rithmic(
        status: HealthStatus,
        connection: ConnectionPhase,
        message: Option<&str>,
    ) -> ProviderHealth {
        ProviderHealth {
            provider_id: "rithmic-apex".into(),
            kind: ProviderKind::MarketData,
            display_name: "Apex · Rithmic".into(),
            status,
            latency_ms: None,
            last_message_at: None,
            message: message.map(str::to_owned),
            connection: Some(connection),
            accounts: None,
            checked_at: Timestamp(0),
        }
    }

    #[test]
    fn each_change_is_logged_once_with_what_caused_it() {
        let log = HealthLog::default();
        let live = rithmic(HealthStatus::Ok, ConnectionPhase::Live, None);
        assert_eq!(
            log.changes(std::slice::from_ref(&live)),
            ["health rithmic-apex MarketData: Ok; connection Live"]
        );
        assert!(log.changes(std::slice::from_ref(&live)).is_empty());

        let quiet = |secs: u32| {
            rithmic(
                HealthStatus::Degraded,
                ConnectionPhase::Live,
                Some(&format!("No prices from MNQH7.CME for {secs} seconds.")),
            )
        };
        assert_eq!(
            log.changes(&[quiet(30)]),
            [
                "health rithmic-apex MarketData: Ok -> Degraded; connection Live; No prices from MNQH7.CME for 30 seconds."
            ]
        );
        assert!(
            log.changes(&[quiet(35)]).is_empty(),
            "the seconds counting up are not a change"
        );

        let dropped = rithmic(
            HealthStatus::Degraded,
            ConnectionPhase::Reconnecting {
                attempt: 1,
                reason: "connection closed".into(),
            },
            None,
        );
        assert_eq!(
            log.changes(&[dropped]),
            [
                "health rithmic-apex MarketData: Degraded -> Degraded; connection Reconnecting { attempt: 1, reason: \"connection closed\" }"
            ]
        );

        assert!(log.changes(&[]).is_empty());
        assert_eq!(log.changes(&[live]).len(), 1, "one that comes back is new");
    }
}
