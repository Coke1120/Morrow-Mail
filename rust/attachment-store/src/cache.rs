use std::collections::VecDeque;

use serde_json::Value;

use crate::{js, FILE_BYTES, MIB};

fn key(fields: &[&Value]) -> String {
    let items: Vec<_> = fields
        .iter()
        .map(|value| match value {
            Value::Number(_) => js::string(value),
            _ => value.to_string(),
        })
        .collect();
    format!("[{}]", items.join(","))
}

/// The engine supplies scalar database fields. Missing array slots serialize as null.
pub fn connection_key(account: &Value) -> String {
    key(&[
        &account["created_at"],
        &account["auth_kind"],
        &account["mail_transport"],
        &account["gmail_generation"],
        &account["username"],
        &account["imap_host"],
        &account["imap_port"],
        &account["imap_tls"],
    ])
}

pub fn snapshot_key(account_id: &Value, epoch: &Value, connection: &str, row: &Value) -> String {
    key(&[
        account_id,
        epoch,
        &Value::from(connection),
        &row["id"],
        &row["folder_path"],
        &row["uid"],
        &row["uid_validity"],
        &row["gmail_id"],
        &row["rfc_message_id"],
        &row["attachments_json"],
    ])
}

pub fn part_key(snapshot: &str, id: Option<&Value>) -> String {
    let id = id.map(js::string).unwrap_or_else(|| "undefined".into());
    key(&[&Value::from(snapshot), &Value::from(id)])
}

pub fn transfer_key(part: String, file_limit: usize) -> String {
    if file_limit == FILE_BYTES {
        part
    } else {
        key(&[&Value::from(part), &Value::from(file_limit)])
    }
}

#[derive(Clone, Copy, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Limits {
    pub bytes: usize,
    pub entry_bytes: usize,
    pub entries: usize,
    pub ttl_ms: i64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            bytes: 64 * MIB,
            entry_bytes: 32 * MIB,
            entries: 64,
            ttl_ms: 300_000,
        }
    }
}

pub struct Description<'a> {
    pub generation: &'a str,
    pub size: usize,
}

struct Completed {
    key: String,
    account_id: String,
    generation: String,
    data: Vec<u8>,
    expires: i64,
}

/// Complete bytes in eviction order. The caller supplies completed reads and expiry events.
pub struct CompletedCache {
    limits: Limits,
    entries: VecDeque<Completed>,
    bytes: usize,
}

impl CompletedCache {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            entries: VecDeque::new(),
            bytes: 0,
        }
    }

    pub fn store(
        &mut self,
        key: String,
        account_id: String,
        generation: String,
        data: Vec<u8>,
        now: i64,
    ) {
        let size = data.len();
        if size > self.limits.entry_bytes || size > self.limits.bytes {
            return;
        }
        if let Some(index) = self.index(&key) {
            self.remove(index);
        }
        while !self.entries.is_empty()
            && (self.bytes > self.limits.bytes - size || self.entries.len() >= self.limits.entries)
        {
            self.remove(0);
        }
        self.entries.push_back(Completed {
            key,
            account_id,
            generation,
            data,
            expires: now.saturating_add(self.limits.ttl_ms),
        });
        self.bytes += size;
    }

    /// A download hit touches recency, while a completed-only read leaves it alone.
    pub fn hit(&mut self, key: &str, now: i64) -> Option<&[u8]> {
        let index = self.index(key)?;
        let entry = self.entries.remove(index).expect("located cache entry");
        if entry.expires <= now {
            self.bytes -= entry.data.len();
            return None;
        }
        self.entries.push_back(entry);
        self.entries.back().map(|entry| entry.data.as_slice())
    }

    fn current(&self, account_id: &str, key: &str, now: i64) -> Option<&Completed> {
        self.entries
            .get(self.index(key)?)
            .filter(|e| e.account_id == account_id && e.expires > now)
    }

    pub fn describe(&self, account_id: &str, key: &str, now: i64) -> Option<Description<'_>> {
        let entry = self.current(account_id, key, now)?;
        Some(Description {
            generation: &entry.generation,
            size: entry.data.len(),
        })
    }

    pub fn read_completed(
        &self,
        account_id: &str,
        key: &str,
        generation: &str,
        max_bytes: i64,
        now: i64,
    ) -> Option<&[u8]> {
        let entry = self.current(account_id, key, now)?;
        (entry.generation == generation
            && (1..=9_007_199_254_740_991).contains(&max_bytes)
            && entry.data.len() as u64 <= max_bytes as u64)
            .then_some(entry.data.as_slice())
    }

    pub fn expire(&mut self, key: &str, generation: &str) {
        if let Some(index) = self
            .index(key)
            .filter(|&i| self.entries[i].generation == generation)
        {
            self.remove(index);
        }
    }

    pub fn invalidate_account(&mut self, account_id: &str) {
        self.entries.retain(|entry| {
            if entry.account_id != account_id {
                return true;
            }
            self.bytes -= entry.data.len();
            false
        });
    }

    pub fn stats(&self) -> (usize, usize) {
        (self.bytes, self.entries.len())
    }

    fn index(&self, key: &str) -> Option<usize> {
        self.entries.iter().position(|entry| entry.key == key)
    }

    fn remove(&mut self, index: usize) {
        self.bytes -= self
            .entries
            .remove(index)
            .expect("located cache entry")
            .data
            .len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timer_for_replaced_entry_cannot_remove_new_bytes() {
        let mut cache = CompletedCache::new(Limits::default());
        cache.store("part".into(), "account".into(), "old".into(), vec![1], 0);
        cache.store("part".into(), "account".into(), "new".into(), vec![2, 3], 1);
        cache.expire("part", "old");
        assert_eq!(
            cache.read_completed("account", "part", "new", 2, 2),
            Some(&[2, 3][..])
        );
        cache.expire("part", "new");
        assert_eq!(cache.stats(), (0, 0));
    }
}
