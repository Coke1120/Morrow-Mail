use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderPlan<'a> {
    pub jobs: Vec<&'a str>,
    pub next_cursor: usize,
    pub cursor_for: usize,
}

pub fn folders<'a>(
    paths: &[&'a str],
    active: &str,
    cursor: i64,
    visited: &[&str],
    find: &str,
) -> FolderPlan<'a> {
    let listed: Vec<_> = paths
        .iter()
        .copied()
        .filter(|path| !path.is_empty())
        .collect();
    if listed.is_empty() {
        return FolderPlan {
            jobs: Vec::new(),
            next_cursor: 0,
            cursor_for: 0,
        };
    }
    let count = listed.len();
    let start = cursor.rem_euclid(count as i64) as usize;
    let mut ring = (start..count).chain(0..start);
    let active = listed.iter().position(|path| *path == active);
    let mut jobs = vec![listed[ring.next().unwrap()]];
    if let Some(index) = active.filter(|&index| index != start) {
        jobs.push(listed[index]);
    }
    jobs.extend(
        ring.filter(|index| Some(*index) != active)
            .map(|index| listed[index]),
    );
    let seen: HashSet<_> = visited.iter().copied().collect();
    FolderPlan {
        jobs,
        next_cursor: (start..count)
            .chain(0..start)
            .find(|&index| !seen.contains(listed[index]))
            .unwrap_or((start + 1) % count),
        cursor_for: listed
            .iter()
            .position(|path| *path == find)
            .unwrap_or(start),
    }
}

type Read = (u64, u64, String);

struct Job {
    id: u64,
    epoch: u64,
    read: Option<Read>,
    cancelled: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Admission {
    Queued(u64),
    Shared(u64),
    Cancelled,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Start {
    Run,
    Cancelled,
    StaleAccount,
}

struct Active {
    job: Job,
    started: bool,
}

/// One lane per account. The caller owns callbacks and abort signals, and
/// reserves the next job before dispatching it to the runtime.
#[derive(Default)]
pub struct Lane {
    user: VecDeque<Job>,
    background: VecDeque<Job>,
    reads: HashMap<Read, u64>,
    active: Option<Active>,
    revision: u64,
    last_id: u64,
}

impl Lane {
    pub fn enqueue(
        &mut self,
        epoch: u64,
        background: bool,
        read_key: Option<String>,
        aborted: bool,
    ) -> Admission {
        let read = read_key.map(|key| (epoch, self.revision, key));
        if let Some(key) = &read {
            if let Some(&id) = self.reads.get(key) {
                if !background {
                    if let Some(index) = self.background.iter().position(|job| job.id == id) {
                        self.user.push_back(self.background.remove(index).unwrap());
                    }
                }
                return Admission::Shared(id);
            }
        }
        if aborted {
            return Admission::Cancelled;
        }
        if read.is_none() {
            self.revision += 1;
        }
        self.last_id += 1;
        let id = self.last_id;
        if let Some(key) = &read {
            self.reads.insert(key.clone(), id);
        }
        let queue = if background {
            &mut self.background
        } else {
            &mut self.user
        };
        queue.push_back(Job {
            id,
            epoch,
            read,
            cancelled: false,
        });
        Admission::Queued(id)
    }

    pub fn cancel(&mut self, id: u64) -> bool {
        if let Some(active) = self.active.as_mut().filter(|active| active.job.id == id) {
            if active.started || active.job.read.is_some() || active.job.cancelled {
                return false;
            }
            active.job.cancelled = true;
            return true;
        }
        for queue in [&mut self.user, &mut self.background] {
            if let Some(index) = queue
                .iter()
                .position(|job| job.id == id && job.read.is_none())
            {
                queue.remove(index);
                return true;
            }
        }
        false
    }

    pub fn reserve(&mut self) -> Option<u64> {
        if self.active.is_some() {
            return None;
        }
        let job = self
            .user
            .pop_front()
            .or_else(|| self.background.pop_front())?;
        let id = job.id;
        self.active = Some(Active {
            job,
            started: false,
        });
        Some(id)
    }

    pub fn start(&mut self, id: u64, epoch: u64) -> Option<Start> {
        let active = self
            .active
            .as_mut()
            .filter(|active| active.job.id == id && !active.started)?;
        active.started = true;
        Some(if active.job.cancelled {
            Start::Cancelled
        } else if active.job.epoch != epoch {
            Start::StaleAccount
        } else {
            Start::Run
        })
    }

    pub fn finish(&mut self, id: u64) -> bool {
        if !self
            .active
            .as_ref()
            .is_some_and(|active| active.started && active.job.id == id)
        {
            return false;
        }
        let active = self.active.take().unwrap();
        if let Some(key) = &active.job.read {
            self.reads.remove(key);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enqueue_rejects_aborted_uncached_read_without_poisoning_reads() {
        let mut lane = Lane::default();
        assert_eq!(
            lane.enqueue(1, false, Some("INBOX".to_owned()), true),
            Admission::Cancelled
        );
        assert_eq!(lane.reserve(), None);

        assert_eq!(
            lane.enqueue(1, false, Some("INBOX".to_owned()), false),
            Admission::Queued(1)
        );
        assert_eq!(lane.reserve(), Some(1));
        assert_eq!(lane.start(1, 1), Some(Start::Run));
        assert!(lane.finish(1));
    }

    #[test]
    fn enqueue_shares_existing_read_even_when_caller_aborted_and_aborted_write_keeps_revision() {
        let mut lane = Lane::default();
        assert_eq!(
            lane.enqueue(1, true, Some("Sent".to_owned()), false),
            Admission::Queued(1)
        );
        assert_eq!(lane.enqueue(1, false, None, true), Admission::Cancelled);
        assert_eq!(
            lane.enqueue(1, false, Some("Sent".to_owned()), true),
            Admission::Shared(1)
        );
        assert_eq!(lane.reserve(), Some(1));
        assert_eq!(lane.start(1, 1), Some(Start::Run));
    }
}
