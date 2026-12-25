use std::collections::{HashMap, VecDeque};

use morrow_ipc_bridge::{EventChannel, Surface};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Rejection, Window};

pub const MAX_EVENT_QUEUE: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DocumentId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SubscriptionId(pub u64);

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedEvent {
    pub subscription_id: SubscriptionId,
    pub channel: &'static str,
    pub data: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishOutcome {
    pub queued: usize,
    pub dropped: usize,
}

struct DocumentState {
    window: Window,
    surface: Surface,
    generation: u64,
    subscriptions: Vec<(SubscriptionId, EventChannel)>,
    queue: VecDeque<QueuedEvent>,
}

pub struct EventBus {
    next_doc: u64,
    next_sub: u64,
    documents: HashMap<DocumentId, DocumentState>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self {
            next_doc: 1,
            next_sub: 1,
            documents: HashMap::new(),
        }
    }
}

impl EventBus {
    pub fn bind_document(&mut self, window: Window) -> DocumentId {
        let id = DocumentId(self.next_doc);
        self.next_doc = self.next_doc.saturating_add(1);
        let surface = match window {
            Window::AiSetup => Surface::AiSetup,
            Window::ReceiptPdf => Surface::ReceiptPdf,
            _ => Surface::Renderer,
        };
        self.documents.insert(
            id,
            DocumentState {
                window,
                surface,
                generation: 0,
                subscriptions: Vec::new(),
                queue: VecDeque::new(),
            },
        );
        id
    }

    pub fn is_active(&self, doc: DocumentId) -> bool {
        self.documents.contains_key(&doc)
    }

    pub fn navigation_generation(&self, doc: DocumentId) -> Option<u64> {
        self.documents.get(&doc).map(|state| state.generation)
    }

    pub fn subscription_count(&self, doc: DocumentId) -> usize {
        self.documents
            .get(&doc)
            .map_or(0, |state| state.subscriptions.len())
    }

    /// Navigation clears all active subscriptions and undelivered events for the old document.
    pub fn navigate_document(&mut self, doc: DocumentId) -> bool {
        let Some(state) = self.documents.get_mut(&doc) else {
            return false;
        };
        state.generation = state.generation.saturating_add(1);
        state.subscriptions.clear();
        state.queue.clear();
        true
    }

    pub fn dispose_document(&mut self, doc: DocumentId) -> bool {
        self.documents.remove(&doc).is_some()
    }

    pub fn subscribe(
        &mut self,
        doc: DocumentId,
        channel: &str,
    ) -> Result<SubscriptionId, Rejection> {
        let Some(state) = self.documents.get_mut(&doc) else {
            return Err(Rejection::UnsupportedChannel);
        };
        let event = state
            .surface
            .subscribe(channel)
            .map_err(|_| Rejection::UnsupportedChannel)?;
        if !crate::subscribe_allowed(state.window, event) {
            return Err(Rejection::UnsupportedChannel);
        }
        let sub_id = SubscriptionId(self.next_sub);
        self.next_sub = self.next_sub.saturating_add(1);
        state.subscriptions.push((sub_id, event));
        Ok(sub_id)
    }

    pub fn unsubscribe(&mut self, doc: DocumentId, sub: SubscriptionId) -> bool {
        let Some(state) = self.documents.get_mut(&doc) else {
            return false;
        };
        let before = state.subscriptions.len();
        state.subscriptions.retain(|(id, _)| *id != sub);
        state.queue.retain(|queued| queued.subscription_id != sub);
        state.subscriptions.len() != before
    }

    pub fn publish_to_document(
        &mut self,
        doc: DocumentId,
        channel: &str,
        data: Value,
    ) -> Result<PublishOutcome, Rejection> {
        let event = EventChannel::try_from(channel).map_err(|_| Rejection::UnsupportedChannel)?;
        let Some(state) = self.documents.get_mut(&doc) else {
            return Ok(PublishOutcome::default());
        };
        Ok(enqueue_for_state(state, event, &data))
    }

    pub fn broadcast(&mut self, channel: &str, data: Value) -> Result<PublishOutcome, Rejection> {
        let event = EventChannel::try_from(channel).map_err(|_| Rejection::UnsupportedChannel)?;
        let mut total = PublishOutcome::default();
        for state in self.documents.values_mut() {
            let outcome = enqueue_for_state(state, event, &data);
            total.queued += outcome.queued;
            total.dropped += outcome.dropped;
        }
        Ok(total)
    }

    pub fn drain(&mut self, doc: DocumentId) -> Vec<QueuedEvent> {
        let Some(state) = self.documents.get_mut(&doc) else {
            return Vec::new();
        };
        state.queue.drain(..).collect()
    }
}

fn enqueue_for_state(
    state: &mut DocumentState,
    event: EventChannel,
    data: &Value,
) -> PublishOutcome {
    if state.surface != Surface::Renderer {
        return PublishOutcome::default();
    }
    let targets: Vec<SubscriptionId> = state
        .subscriptions
        .iter()
        .filter_map(|(id, ch)| (*ch == event).then_some(*id))
        .collect();
    let mut outcome = PublishOutcome::default();
    for subscription_id in targets {
        if state.queue.len() >= MAX_EVENT_QUEUE {
            state.queue.pop_front();
            outcome.dropped += 1;
        }
        state.queue.push_back(QueuedEvent {
            subscription_id,
            channel: event.as_str(),
            data: data.clone(),
        });
        outcome.queued += 1;
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn event_bus_enforces_disposer_navigation_cleanup_and_queue_bounds() {
        let mut bus = EventBus::default();
        let main = bus.bind_document(Window::Main);
        let setup = bus.bind_document(Window::AiSetup);

        assert_eq!(
            bus.subscribe(setup, "mail:bodyUpdated"),
            Err(Rejection::UnsupportedChannel)
        );
        assert_eq!(
            bus.subscribe(main, "mail:unknown"),
            Err(Rejection::UnsupportedChannel)
        );

        let sub1 = bus.subscribe(main, "mail:bodyUpdated").unwrap();
        let sub2 = bus.subscribe(main, "mail:bodyUpdated").unwrap();
        assert_eq!(bus.subscription_count(main), 2);
        assert!(bus.unsubscribe(main, sub1));
        assert!(!bus.unsubscribe(main, sub1));
        assert_eq!(
            bus.publish_to_document(main, "mail:bodyUpdated", json!({ "id": "m1" }))
                .unwrap()
                .queued,
            1
        );
        let drained = bus.drain(main);
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].subscription_id, sub2);

        assert!(bus.navigate_document(main));
        assert_eq!(bus.navigation_generation(main), Some(1));
        assert_eq!(bus.subscription_count(main), 0);
        assert_eq!(
            bus.publish_to_document(main, "mail:bodyUpdated", json!({ "id": "m2" }))
                .unwrap()
                .queued,
            0
        );

        let _sub3 = bus.subscribe(main, "host:updateState").unwrap();
        for i in 0..=MAX_EVENT_QUEUE {
            bus.publish_to_document(main, "host:updateState", json!(i))
                .unwrap();
        }
        let bounded = bus.drain(main);
        assert_eq!(bounded.len(), MAX_EVENT_QUEUE);
        assert_eq!(bounded[0].data, json!(1));
    }

    #[test]
    fn dispose_document_removes_entry_without_leaking_tombstones() {
        let mut bus = EventBus::default();
        let mut docs = Vec::new();
        for _ in 0..32 {
            let doc = bus.bind_document(Window::Reader);
            bus.subscribe(doc, "mail:bodyUpdated").unwrap();
            docs.push(doc);
        }
        assert_eq!(bus.documents.len(), 32);
        for doc in docs {
            assert!(bus.dispose_document(doc));
            assert!(!bus.dispose_document(doc));
            assert!(!bus.is_active(doc));
            assert_eq!(bus.navigation_generation(doc), None);
            assert_eq!(bus.subscription_count(doc), 0);
            assert_eq!(
                bus.subscribe(doc, "mail:bodyUpdated"),
                Err(Rejection::UnsupportedChannel)
            );
        }
        assert_eq!(
            bus.documents.len(),
            0,
            "disposed documents must be removed from EventBus map"
        );
    }

    #[test]
    fn event_bus_enforces_translate_subscribe_whitelist_and_preserves_other_windows() {
        let mut bus = EventBus::default();
        let translate = bus.bind_document(Window::Translate);
        let main = bus.bind_document(Window::Main);
        let reader = bus.bind_document(Window::Reader);
        let compose = bus.bind_document(Window::Compose);

        let sub_update = bus
            .subscribe(translate, "translate:update")
            .expect("Translate must allow translate:update");
        let sub_stream = bus
            .subscribe(translate, "mail:translate:event")
            .expect("Translate must allow mail:translate:event");
        assert_eq!(bus.subscription_count(translate), 2);

        for blocked in [
            "mail:bodyUpdated",
            "mail:emailsUpdated",
            "aiDraftWrite:event",
            "emailBrain:updated",
            "host:updateState",
        ] {
            assert_eq!(
                bus.subscribe(translate, blocked),
                Err(Rejection::UnsupportedChannel),
                "Translate must reject EventBus subscribe for {blocked}"
            );
        }
        assert_eq!(bus.subscription_count(translate), 2);

        for ch in [
            "translate:update",
            "mail:translate:event",
            "mail:bodyUpdated",
            "mail:emailsUpdated",
            "aiDraftWrite:event",
            "emailBrain:updated",
        ] {
            assert!(
                bus.subscribe(main, ch).is_ok(),
                "Main must preserve EventBus subscribe permission for {ch}"
            );
        }
        for allowed in [
            "mail:translate:event",
            "mail:bodyUpdated",
            "mail:emailsUpdated",
            "mail:actionsSettled",
            "mail:accountsUpdated",
            "mail:localFoldersUpdated",
            "mail:attachmentProgress",
            "timeline:progress",
        ] {
            assert!(
                bus.subscribe(reader, allowed).is_ok(),
                "Reader must allow EventBus subscribe for {allowed}"
            );
        }
        for blocked in [
            "translate:update",
            "aiDraftWrite:event",
            "emailBrain:updated",
            "host:updateState",
            "compose:requestClose",
        ] {
            assert_eq!(
                bus.subscribe(reader, blocked),
                Err(Rejection::UnsupportedChannel),
                "Reader must reject EventBus subscribe for {blocked}"
            );
        }
        for allowed in [
            "compose:requestClose",
            "aiDraftWrite:event",
            "mail:accountsUpdated",
            "mail:attachmentProgress",
        ] {
            assert!(
                bus.subscribe(compose, allowed).is_ok(),
                "Compose must allow EventBus subscribe for {allowed}"
            );
        }
        for blocked in [
            "translate:update",
            "mail:translate:event",
            "mail:bodyUpdated",
            "mail:emailsUpdated",
            "emailBrain:updated",
            "host:updateState",
        ] {
            assert_eq!(
                bus.subscribe(compose, blocked),
                Err(Rejection::UnsupportedChannel),
                "Compose must reject EventBus subscribe for {blocked}"
            );
        }

        bus.broadcast("translate:update", json!({ "text": "ok" }))
            .unwrap();
        bus.broadcast("mail:translate:event", json!({ "chunk": "hi" }))
            .unwrap();
        bus.broadcast("mail:emailsUpdated", json!({ "count": 3 }))
            .unwrap();

        let drained = bus.drain(translate);
        assert_eq!(drained.len(), 2);
        assert_eq!(drained[0].subscription_id, sub_update);
        assert_eq!(drained[0].channel, "translate:update");
        assert_eq!(drained[1].subscription_id, sub_stream);
        assert_eq!(drained[1].channel, "mail:translate:event");
    }
}
