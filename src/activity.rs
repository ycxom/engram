use serde::Serialize;
use std::{
    collections::{HashSet, VecDeque},
    sync::Mutex,
};

const CAPACITY: usize = 256;

// One queue per MemoryTools instance. Only already-authorized API results from
// its fixed Store namespace and derived bot scopes enter it. Polls never take
// the database lock, and independent viewers can read the same event.
#[derive(Default)]
pub(crate) struct Activity(Mutex<Buffer>);

#[derive(Default)]
struct Buffer {
    cursor: u64,
    events: VecDeque<Event>,
}

#[derive(Clone, Serialize)]
struct Event {
    ids: Vec<i64>,
}

#[derive(Serialize)]
pub(crate) struct ActivityPage {
    cursor: String,
    events: Vec<Event>,
}

impl Activity {
    pub fn record(&self, ids: impl IntoIterator<Item = i64>) {
        let mut seen = HashSet::new();
        let ids: Vec<_> = ids
            .into_iter()
            .filter(|&id| id > 0 && seen.insert(id))
            .collect();
        if ids.is_empty() {
            return;
        }
        let mut buffer = self.0.lock().unwrap();
        if buffer.events.len() == CAPACITY {
            buffer.events.pop_front();
        }
        buffer.cursor += 1;
        buffer.events.push_back(Event { ids });
    }

    pub fn page(&self, after: Option<u64>) -> ActivityPage {
        let buffer = self.0.lock().unwrap();
        let count = buffer
            .cursor
            .saturating_sub(after.unwrap_or(buffer.cursor))
            .min(CAPACITY as u64) as usize;
        ActivityPage {
            cursor: buffer.cursor.to_string(),
            events: buffer
                .events
                .range(buffer.events.len().saturating_sub(count)..)
                .cloned()
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, to_value};

    #[test]
    fn activity_is_bounded_ordered_and_non_consuming() {
        let activity = Activity::default();
        activity.record([0, -1]);
        activity.record([4, 1, 4]);
        assert_eq!(
            to_value(activity.page(None)).unwrap(),
            json!({"cursor":"1","events":[]})
        );
        for _ in 0..2 {
            assert_eq!(
                to_value(activity.page(Some(0))).unwrap(),
                json!({"cursor":"1","events":[{"ids":[4,1]}]})
            );
        }
        for id in 1..=CAPACITY as i64 {
            activity.record([id]);
        }
        let page = activity.page(Some(0));
        assert_eq!(page.events.len(), CAPACITY);
        assert_eq!(page.events[0].ids, [1]);
        assert_eq!(
            activity.page(Some(CAPACITY as u64)).events[0].ids,
            [CAPACITY as i64]
        );
        assert!(activity.page(Some(u64::MAX)).events.is_empty());
    }
}
