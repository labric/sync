use std::collections::{BTreeMap, HashMap};

/// What a [`KeyedQueue`] entry is filed under: one entry per key.
pub trait Keyed {
    fn key(&self) -> &str;
}

/// An ordered queue holding at most one entry per key, where finding,
/// replacing or removing an entry by its key does not walk the queue. The
/// upload queue and the activity logs are filed by path, and a folder can hold
/// hundreds of thousands of them.
#[derive(Clone, Debug)]
pub struct KeyedQueue<T> {
    /// Entries by position; a lower position is nearer the front.
    entries: BTreeMap<u64, T>,
    positions: HashMap<String, u64>,
    next_position: u64,
}

impl<T> Default for KeyedQueue<T> {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            positions: HashMap::new(),
            next_position: 0,
        }
    }
}

impl<T: Keyed> KeyedQueue<T> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn contains(&self, key: &str) -> bool {
        self.positions.contains_key(key)
    }

    pub fn get(&self, key: &str) -> Option<&T> {
        self.entries.get(self.positions.get(key)?)
    }

    /// Front to back.
    pub fn iter(&self) -> std::collections::btree_map::Values<'_, u64, T> {
        self.entries.values()
    }

    /// Puts the entry at the back, taking the place of any entry with the same
    /// key. Returns the entry it replaced.
    pub fn push_back(&mut self, entry: T) -> Option<T> {
        let replaced = self.remove(entry.key());
        let position = self.next_position;
        self.next_position += 1;
        self.positions.insert(entry.key().to_string(), position);
        self.entries.insert(position, entry);
        replaced
    }

    /// Puts the entry at the back unless its key is already queued. Returns
    /// whether it was added.
    pub fn push_back_if_absent(&mut self, entry: T) -> bool {
        if self.contains(entry.key()) {
            return false;
        }
        self.push_back(entry);
        true
    }

    /// Replaces the entry with the same key where it stands, or puts the
    /// entry at the back if its key is new.
    pub fn set(&mut self, entry: T) {
        match self.positions.get(entry.key()) {
            Some(position) => {
                self.entries.insert(*position, entry);
            }
            None => {
                self.push_back(entry);
            }
        }
    }

    pub fn remove(&mut self, key: &str) -> Option<T> {
        let position = self.positions.remove(key)?;
        self.entries.remove(&position)
    }

    pub fn pop_front(&mut self) -> Option<T> {
        let (_, entry) = self.entries.pop_first()?;
        self.positions.remove(entry.key());
        Some(entry)
    }

    /// Drops entries from the front until no more than `limit` are left.
    pub fn keep_newest(&mut self, limit: usize) {
        while self.len() > limit {
            self.pop_front();
        }
    }

    /// Removes and returns up to `limit` entries that `wanted` accepts, front
    /// to back, leaving the rest in order.
    pub fn take_where(&mut self, limit: usize, wanted: impl Fn(&T) -> bool) -> Vec<T> {
        let positions: Vec<u64> = self
            .entries
            .iter()
            .filter(|(_, entry)| wanted(entry))
            .take(limit)
            .map(|(position, _)| *position)
            .collect();
        positions
            .into_iter()
            .filter_map(|position| {
                let entry = self.entries.remove(&position)?;
                self.positions.remove(entry.key());
                Some(entry)
            })
            .collect()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.positions.clear();
    }
}

impl<T: Keyed> Extend<T> for KeyedQueue<T> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, entries: I) {
        for entry in entries {
            self.push_back(entry);
        }
    }
}

impl<T: Keyed> FromIterator<T> for KeyedQueue<T> {
    fn from_iter<I: IntoIterator<Item = T>>(entries: I) -> Self {
        let mut queue = Self::new();
        queue.extend(entries);
        queue
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Debug, PartialEq)]
    struct Entry(&'static str, u32);

    impl Keyed for Entry {
        fn key(&self) -> &str {
            self.0
        }
    }

    fn keys(queue: &KeyedQueue<Entry>) -> Vec<&'static str> {
        queue.iter().map(|entry| entry.0).collect()
    }

    /// The queue's two indexes must always describe the same entries.
    fn assert_consistent(queue: &KeyedQueue<Entry>) {
        assert_eq!(queue.entries.len(), queue.positions.len());
        for (position, entry) in &queue.entries {
            assert_eq!(queue.positions.get(entry.key()), Some(position));
        }
    }

    #[test]
    fn an_entry_pushed_again_moves_to_the_back_and_is_held_once() {
        let mut queue: KeyedQueue<Entry> = [Entry("a", 1), Entry("b", 1), Entry("c", 1)].into_iter().collect();

        let replaced = queue.push_back(Entry("a", 2));

        assert_eq!(replaced, Some(Entry("a", 1)));
        assert_eq!(keys(&queue), ["b", "c", "a"]);
        assert_eq!(queue.get("a"), Some(&Entry("a", 2)));
        assert_eq!(queue.len(), 3);
        assert_consistent(&queue);
    }

    #[test]
    fn an_entry_already_queued_is_not_added_again_when_asked_not_to() {
        let mut queue: KeyedQueue<Entry> = [Entry("a", 1), Entry("b", 1)].into_iter().collect();

        assert!(!queue.push_back_if_absent(Entry("a", 2)));
        assert!(queue.push_back_if_absent(Entry("c", 2)));

        assert_eq!(keys(&queue), ["a", "b", "c"]);
        assert_eq!(queue.get("a"), Some(&Entry("a", 1)));
        assert_consistent(&queue);
    }

    #[test]
    fn an_entry_set_again_keeps_its_place() {
        let mut queue: KeyedQueue<Entry> = [Entry("a", 1), Entry("b", 1)].into_iter().collect();

        queue.set(Entry("a", 2));
        queue.set(Entry("c", 1));

        assert_eq!(keys(&queue), ["a", "b", "c"]);
        assert_eq!(queue.get("a"), Some(&Entry("a", 2)));
        assert_consistent(&queue);
    }

    #[test]
    fn entries_leave_from_the_front() {
        let mut queue: KeyedQueue<Entry> = [Entry("a", 1), Entry("b", 1), Entry("c", 1)].into_iter().collect();

        assert_eq!(queue.pop_front(), Some(Entry("a", 1)));
        assert!(!queue.contains("a"));
        queue.keep_newest(1);

        assert_eq!(keys(&queue), ["c"]);
        assert_consistent(&queue);
        assert_eq!(queue.pop_front(), Some(Entry("c", 1)));
        assert_eq!(queue.pop_front(), None);
        assert!(queue.is_empty());
    }

    #[test]
    fn taking_some_entries_leaves_the_others_in_order() {
        let mut queue: KeyedQueue<Entry> =
            (0..6).map(|n| Entry(["a", "b", "c", "d", "e", "f"][n], n as u32)).collect();

        let taken = queue.take_where(2, |entry| entry.1 % 2 == 1);

        assert_eq!(taken, [Entry("b", 1), Entry("d", 3)]);
        assert_eq!(keys(&queue), ["a", "c", "e", "f"]);
        assert_consistent(&queue);
        // A taken key can be queued again
        queue.push_back(Entry("b", 9));
        assert_eq!(keys(&queue), ["a", "c", "e", "f", "b"]);
        assert_consistent(&queue);
    }

    #[test]
    fn a_removed_or_cleared_entry_is_gone() {
        let mut queue: KeyedQueue<Entry> = [Entry("a", 1), Entry("b", 1)].into_iter().collect();

        assert_eq!(queue.remove("a"), Some(Entry("a", 1)));
        assert_eq!(queue.remove("a"), None);
        assert_eq!(keys(&queue), ["b"]);
        assert_consistent(&queue);

        queue.clear();
        assert!(queue.is_empty());
        assert!(!queue.contains("b"));
        assert_consistent(&queue);
    }

    /// Checks every operation against a plain list that does the same thing
    /// the slow way, over a long random run.
    #[test]
    fn it_behaves_like_a_plain_list_with_one_entry_per_key() {
        const KEYS: [&str; 12] = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l"];
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut queue = KeyedQueue::new();
        let mut list: Vec<Entry> = Vec::new();

        for step in 0..20_000u32 {
            let key = KEYS[(next() % KEYS.len() as u64) as usize];
            let entry = Entry(key, step);
            match next() % 7 {
                0 | 1 => {
                    list.retain(|e| e.0 != key);
                    list.push(entry.clone());
                    queue.push_back(entry);
                }
                2 => {
                    let absent = !list.iter().any(|e| e.0 == key);
                    if absent {
                        list.push(entry.clone());
                    }
                    assert_eq!(queue.push_back_if_absent(entry), absent);
                }
                3 => {
                    match list.iter_mut().find(|e| e.0 == key) {
                        Some(existing) => *existing = entry.clone(),
                        None => list.push(entry.clone()),
                    }
                    queue.set(entry);
                }
                4 => {
                    let expected = list.iter().position(|e| e.0 == key).map(|at| list.remove(at));
                    assert_eq!(queue.remove(key), expected);
                }
                5 => {
                    let expected = (!list.is_empty()).then(|| list.remove(0));
                    assert_eq!(queue.pop_front(), expected);
                }
                _ => {
                    let limit = (next() % 4) as usize;
                    let mut expected = Vec::new();
                    list.retain(|e| {
                        let take = expected.len() < limit && e.1 % 2 == 0;
                        if take {
                            expected.push(e.clone());
                        }
                        !take
                    });
                    assert_eq!(queue.take_where(limit, |e| e.1 % 2 == 0), expected);
                }
            }
            assert_eq!(queue.iter().cloned().collect::<Vec<_>>(), list, "step {step}");
            assert_eq!(queue.len(), list.len());
        }
        assert_consistent(&queue);
    }
}
