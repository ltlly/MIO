use std::{borrow::Borrow, collections::HashMap, hash::Hash};

struct LruNode<K, V> {
    key: K,
    value: V,
    prev: Option<usize>,
    next: Option<usize>,
}

/// Bounded O(1) single-item-evicting LRU cache backed by an arena doubly-linked list.
pub(crate) struct BoundedLruCache<K, V> {
    capacity: usize,
    index: HashMap<K, usize>,
    nodes: Vec<Option<LruNode<K, V>>>,
    free: Vec<usize>,
    /// Most-recently-used node index.
    head: Option<usize>,
    /// Least-recently-used node index.
    tail: Option<usize>,
}

impl<K, V> BoundedLruCache<K, V> {
    pub(crate) fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "LRU cache capacity must be non-zero");
        let initial = capacity.min(256);
        Self {
            capacity,
            index: HashMap::with_capacity(initial),
            nodes: Vec::with_capacity(initial),
            free: Vec::new(),
            head: None,
            tail: None,
        }
    }

    fn detach(&mut self, idx: usize) {
        let (prev, next) = {
            let node = self.nodes[idx].as_ref().expect("live LRU node");
            (node.prev, node.next)
        };
        if let Some(p) = prev {
            self.nodes[p].as_mut().expect("live prev node").next = next;
        } else {
            self.head = next;
        }
        if let Some(n) = next {
            self.nodes[n].as_mut().expect("live next node").prev = prev;
        } else {
            self.tail = prev;
        }
        let node = self.nodes[idx].as_mut().expect("live LRU node");
        node.prev = None;
        node.next = None;
    }

    fn push_front(&mut self, idx: usize) {
        let old_head = self.head;
        {
            let node = self.nodes[idx].as_mut().expect("live LRU node");
            node.prev = None;
            node.next = old_head;
        }
        if let Some(h) = old_head {
            self.nodes[h].as_mut().expect("live head node").prev = Some(idx);
        } else {
            self.tail = Some(idx);
        }
        self.head = Some(idx);
    }

    fn move_to_front(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return;
        }
        self.detach(idx);
        self.push_front(idx);
    }

    pub(crate) fn get<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q> + Eq + Hash,
        Q: Hash + Eq + ?Sized,
        V: Clone,
    {
        let &idx = self.index.get(key)?;
        self.move_to_front(idx);
        Some(self.nodes[idx].as_ref().expect("live LRU node").value.clone())
    }

    pub(crate) fn insert(&mut self, key: K, value: V)
    where
        K: Clone + Eq + Hash,
    {
        if let Some(&idx) = self.index.get(&key) {
            self.nodes[idx].as_mut().expect("live LRU node").value = value;
            self.move_to_front(idx);
            return;
        }
        if self.index.len() >= self.capacity
            && let Some(evict_idx) = self.tail
        {
            self.detach(evict_idx);
            if let Some(evicted) = self.nodes[evict_idx].take() {
                self.index.remove(&evicted.key);
            }
            self.free.push(evict_idx);
        }
        let node = LruNode {
            key: key.clone(),
            value,
            prev: None,
            next: None,
        };
        let idx = if let Some(slot) = self.free.pop() {
            self.nodes[slot] = Some(node);
            slot
        } else {
            let slot = self.nodes.len();
            self.nodes.push(Some(node));
            slot
        };
        self.index.insert(key, idx);
        self.push_front(idx);
    }

    #[cfg(test)]
    pub(crate) fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q> + Eq + Hash,
        Q: Hash + Eq + ?Sized,
    {
        self.index.contains_key(key)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.index.len()
    }
}
