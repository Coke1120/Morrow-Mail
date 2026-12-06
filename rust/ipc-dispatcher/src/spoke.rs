use std::path::Path;

use serde_json::Value;

use crate::Window;

/// Host services exposed by the shared desktop runtime to domain Spoke crates during IPC dispatch.
pub trait SpokeHost {
    fn profile_dir(&self) -> Option<&Path>;
    fn window(&self) -> Window;
    fn reader_seed(&self) -> Option<&Value>;
    fn emit_event(&mut self, channel: &str, payload: Value);
    fn read_secret(&self, account: &str) -> Result<Option<String>, String>;
    fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String>;
    fn delete_secret(&mut self, account: &str) -> Result<bool, String>;
    fn diagnostics_note(&mut self, stage: &str, message: &str);
}
