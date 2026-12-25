use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::{
    event_bus::{DocumentId, EventBus, PublishOutcome, QueuedEvent, SubscriptionId},
    EventChannel, Rejection, Window,
};

/// Unique native WebView instance identifier for session & event-bus tracking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WindowKey {
    Main,
    Reader(u64),
    Compose(u64),
    Translate(u64),
    AiSetup,
    ReceiptPdf(u64),
}

impl WindowKey {
    pub const fn window(self) -> Window {
        match self {
            Self::Main => Window::Main,
            Self::Reader(_) => Window::Reader,
            Self::Compose(_) => Window::Compose,
            Self::Translate(_) => Window::Translate,
            Self::AiSetup => Window::AiSetup,
            Self::ReceiptPdf(_) => Window::ReceiptPdf,
        }
    }
}

/// Shared WebView document session state binding every window to `EventBus` lifecycle & queues.
#[derive(Default)]
pub struct IpcSession {
    bus: EventBus,
    docs: BTreeMap<WindowKey, DocumentId>,
}

impl IpcSession {
    pub fn open_window(&mut self, key: WindowKey) -> DocumentId {
        if let Some(previous) = self.docs.remove(&key) {
            self.bus.dispose_document(previous);
        }
        let doc = self.bus.bind_document(key.window());
        self.docs.insert(key, doc);
        doc
    }

    pub fn ensure_window(&mut self, key: WindowKey) -> DocumentId {
        if let Some(&doc) = self.docs.get(&key) {
            if self.bus.is_active(doc) {
                return doc;
            }
        }
        self.open_window(key)
    }

    pub fn document_for(&self, key: WindowKey) -> Option<DocumentId> {
        self.docs.get(&key).copied()
    }

    pub fn navigate_window(&mut self, key: WindowKey) -> DocumentId {
        let doc = self.ensure_window(key);
        self.bus.navigate_document(doc);
        doc
    }

    pub fn close_window(&mut self, key: WindowKey) -> bool {
        if let Some(doc) = self.docs.remove(&key) {
            self.bus.dispose_document(doc)
        } else {
            false
        }
    }

    pub fn subscription_count(&self, key: WindowKey) -> usize {
        self.docs
            .get(&key)
            .map_or(0, |&doc| self.bus.subscription_count(doc))
    }

    pub fn navigation_generation(&self, key: WindowKey) -> Option<u64> {
        self.docs
            .get(&key)
            .and_then(|&doc| self.bus.navigation_generation(doc))
    }

    pub fn subscribe(
        &mut self,
        key: WindowKey,
        channel: &str,
    ) -> Result<SubscriptionId, Rejection> {
        let doc = self.ensure_window(key);
        self.bus.subscribe(doc, channel)
    }

    pub fn unsubscribe(&mut self, key: WindowKey, sub_id: u64) -> Result<bool, Rejection> {
        let Some(&doc) = self.docs.get(&key) else {
            return Ok(false);
        };
        Ok(self.bus.unsubscribe(doc, SubscriptionId(sub_id)))
    }

    pub fn publish_to_window(
        &mut self,
        key: WindowKey,
        channel: &str,
        data: Value,
    ) -> Result<PublishOutcome, Rejection> {
        let Some(&doc) = self.docs.get(&key) else {
            EventChannel::try_from(channel).map_err(|_| Rejection::UnsupportedChannel)?;
            return Ok(PublishOutcome::default());
        };
        self.bus.publish_to_document(doc, channel, data)
    }

    pub fn broadcast(&mut self, channel: &str, data: Value) -> Result<PublishOutcome, Rejection> {
        self.bus.broadcast(channel, data)
    }

    pub fn drain_window(&mut self, key: WindowKey) -> Vec<Value> {
        let Some(&doc) = self.docs.get(&key) else {
            return Vec::new();
        };
        serialize_events(self.bus.drain(doc))
    }

    pub fn drain_all(&mut self) -> Vec<(WindowKey, Vec<Value>)> {
        let keys: Vec<WindowKey> = self.docs.keys().copied().collect();
        let mut drained = Vec::new();
        for key in keys {
            let batch = self.drain_window(key);
            if !batch.is_empty() {
                drained.push((key, batch));
            }
        }
        drained
    }

    /// Handles renderer event-bus lifecycle bridge requests (`subscribe`, `unsubscribe`, `navigate`).
    /// Returns `None` for normal `invoke`/`send` requests so they go through `route(...)`.
    pub fn handle_subscription_control(&mut self, key: WindowKey, body: &Value) -> Option<Value> {
        let operation = body.get("operation").and_then(Value::as_str)?;
        match operation {
            "subscribe" => {
                let channel = body.get("channel").and_then(Value::as_str).unwrap_or("");
                Some(match self.subscribe(key, channel) {
                    Ok(sub) => json!({ "value": { "subscriptionId": sub.0 } }),
                    Err(Rejection::UnsupportedChannel) => {
                        json!({ "error": "Unsupported channel" })
                    }
                    Err(Rejection::InvalidPayload) => json!({ "error": "Invalid payload" }),
                })
            }
            "unsubscribe" => {
                let Some(sub_id) = body.get("subscriptionId").and_then(Value::as_u64) else {
                    return Some(json!({ "error": "Invalid payload" }));
                };
                Some(match self.unsubscribe(key, sub_id) {
                    Ok(removed) => json!({ "value": removed }),
                    Err(_) => json!({ "error": "Invalid bridge request" }),
                })
            }
            "navigate" => {
                self.navigate_window(key);
                Some(json!({ "value": true }))
            }
            _ => None,
        }
    }
}

fn serialize_events(events: Vec<QueuedEvent>) -> Vec<Value> {
    events
        .into_iter()
        .map(|ev| {
            json!({
                "subscriptionId": ev.subscription_id.0,
                "channel": ev.channel,
                "payload": ev.data,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_navigation_and_close_prune_subscriptions_and_preserve_order() {
        let mut session = IpcSession::default();
        session.open_window(WindowKey::Main);
        session.open_window(WindowKey::Reader(1));

        let sub_main = session
            .subscribe(WindowKey::Main, "mail:emailsUpdated")
            .expect("valid event channel");
        let sub_reader = session
            .subscribe(WindowKey::Reader(1), "mail:bodyUpdated")
            .expect("valid event channel");
        assert_eq!(
            session.subscribe(WindowKey::Reader(1), "host:updateState"),
            Err(Rejection::UnsupportedChannel)
        );
        assert_eq!(session.subscription_count(WindowKey::Main), 1);
        assert_eq!(session.subscription_count(WindowKey::Reader(1)), 1);

        session
            .broadcast("mail:emailsUpdated", json!({ "count": 2 }))
            .expect("broadcast");
        session
            .publish_to_window(
                WindowKey::Reader(1),
                "mail:bodyUpdated",
                json!({ "ok": true }),
            )
            .expect("publish");

        let main_batch = session.drain_window(WindowKey::Main);
        assert_eq!(main_batch.len(), 1);
        assert_eq!(main_batch[0]["subscriptionId"], sub_main.0);
        assert_eq!(main_batch[0]["channel"], "mail:emailsUpdated");
        assert_eq!(main_batch[0]["payload"]["count"], 2);

        let reader_batch = session.drain_window(WindowKey::Reader(1));
        assert_eq!(reader_batch.len(), 1);
        assert_eq!(reader_batch[0]["subscriptionId"], sub_reader.0);

        session.navigate_window(WindowKey::Main);
        assert_eq!(session.subscription_count(WindowKey::Main), 0);
        assert_eq!(session.navigation_generation(WindowKey::Main), Some(1));
        assert!(session.drain_window(WindowKey::Main).is_empty());

        assert!(session.close_window(WindowKey::Reader(1)));
        assert_eq!(session.subscription_count(WindowKey::Reader(1)), 0);
    }

    #[test]
    fn subscription_control_rejects_unknown_event_channel() {
        let mut session = IpcSession::default();
        let bad = session
            .handle_subscription_control(
                WindowKey::Main,
                &json!({ "operation": "subscribe", "channel": "unknown:event" }),
            )
            .expect("handled control");
        assert_eq!(bad["error"], "Unsupported channel");
    }

    #[test]
    fn publish_and_unsubscribe_after_close_do_not_resurrect_zombie_session() {
        let mut session = IpcSession::default();
        let key = WindowKey::Compose(7);
        session.open_window(key);
        let sub = session
            .subscribe(key, "aiDraftWrite:event")
            .expect("valid event channel");
        assert!(session.document_for(key).is_some());
        assert!(session.close_window(key));
        assert!(session.document_for(key).is_none());

        let outcome = session
            .publish_to_window(key, "aiDraftWrite:event", json!({ "status": "done" }))
            .expect("publish to closed window is a no-op");
        assert_eq!(outcome, PublishOutcome::default());
        assert!(
            session.document_for(key).is_none(),
            "publish_to_window must not resurrect closed window"
        );

        let removed = session
            .unsubscribe(key, sub.0)
            .expect("unsubscribe on closed window is a no-op");
        assert!(!removed);
        assert!(
            session.document_for(key).is_none(),
            "unsubscribe must not resurrect closed window"
        );

        assert_eq!(
            session.publish_to_window(key, "unknown:event", json!({})),
            Err(Rejection::UnsupportedChannel)
        );
        assert!(session.document_for(key).is_none());
    }
}
