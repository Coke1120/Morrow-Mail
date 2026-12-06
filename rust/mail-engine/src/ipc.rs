use morrow_ipc_dispatcher::spoke::SpokeHost;
use serde_json::Value;

/// Handles IPC channels owned by this domain spoke.
/// Returns `None` when the channel belongs elsewhere or is not yet migrated.
pub fn dispatch(_host: &mut dyn SpokeHost, _channel: &str, _payload: &Value) -> Option<Value> {
    None
}
