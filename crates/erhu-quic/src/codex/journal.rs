use std::collections::VecDeque;
use std::sync::Arc;

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::thread_id;

const MAX_BYTES: usize = 1024 * 1024;
const MAX_EVENTS: usize = 256;

#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct Cursor {
    epoch: String,
    pub seq: u64,
}

pub(super) struct Journal {
    cursor: Cursor,
    discarded_through: u64,
    bytes: usize,
    events: VecDeque<(Arc<Value>, usize)>,
}

impl Journal {
    pub fn new() -> Result<Self> {
        let mut seed = [0_u8; 8];
        getrandom::fill(&mut seed)
            .map_err(|error| anyhow!("generate Codex event epoch: {error}"))?;
        Ok(Self {
            cursor: Cursor {
                epoch: format!("{:016x}", u64::from_ne_bytes(seed)),
                seq: 0,
            },
            discarded_through: 0,
            bytes: 0,
            events: VecDeque::new(),
        })
    }

    pub fn record(&mut self, mut event: Value, incoming_bytes: usize) -> Arc<Value> {
        self.cursor.seq += 1;
        event["seq"] = self.cursor.seq.into();
        event["epoch"] = json!(self.cursor.epoch);
        let event = Arc::new(event);
        let size = incoming_bytes + 64;
        while self.events.len() >= MAX_EVENTS || self.bytes + size > MAX_BYTES {
            let Some((removed, size)) = self.events.pop_front() else {
                break;
            };
            self.bytes -= size;
            self.discarded_through = removed["seq"].as_u64().unwrap_or_default();
        }
        if size > MAX_BYTES {
            self.discarded_through = self.cursor.seq;
        } else {
            self.bytes += size;
            self.events.push_back((event.clone(), size));
        }
        event
    }

    pub fn replay(&self, thread: &str, after: Option<&Cursor>) -> (Cursor, Vec<Value>, bool) {
        let usable = after.filter(|cursor| {
            cursor.epoch == self.cursor.epoch
                && cursor.seq >= self.discarded_through
                && cursor.seq <= self.cursor.seq
        });
        let after_seq = usable.map_or(self.discarded_through, |cursor| cursor.seq);
        let mut history_required = usable.is_none();
        let events = self
            .events
            .iter()
            .filter(|(event, _)| {
                event["seq"].as_u64().is_some_and(|seq| seq > after_seq)
                    && thread_id(event) == Some(thread)
            })
            .filter_map(|(event, _)| {
                if event["method"] == "erhu/resyncRequired" {
                    history_required = true;
                    None
                } else {
                    Some(event.as_ref().clone())
                }
            })
            .collect();
        (self.cursor.clone(), events, history_required)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_is_scoped_and_reports_expired_cursors() {
        let mut log = Journal::new().unwrap();
        let before = log.cursor.clone();
        log.record(json!({"params":{"threadId":"a"}}), 100);
        log.record(json!({"params":{"threadId":"b"}}), 100);
        let (cursor, events, history) = log.replay("a", Some(&before));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["seq"], 1);
        assert_eq!(cursor.seq, 2);
        assert!(!history);
        log.record(json!({"params":{"threadId":"a"}}), MAX_BYTES);
        let (_, events, history) = log.replay("a", Some(&cursor));
        assert!(events.is_empty());
        assert!(history);
    }
}
