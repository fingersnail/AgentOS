//! Transient edits and manifest tails usually contain a few sorted keys.
//! Keep the empty and single-edit cases inline. Switch to a tree for large
//! merges and for decoding historical deltas, so insertion stays logarithmic.
use alloc::collections::BTreeMap;
use smallvec::SmallVec;

#[derive(Clone, Debug)]
pub(super) enum Changes<K, V> {
    Compact(SmallVec<[(K, V); 2]>),
    Tree(BTreeMap<K, V>),
}

impl<K, V> Default for Changes<K, V> {
    fn default() -> Self {
        Self::Compact(SmallVec::new())
    }
}

impl<K: Copy + Ord, V: Copy> Changes<K, V> {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Compact(rows) => rows.len(),
            Self::Tree(rows) => rows.len(),
        }
    }

    pub(super) fn reset_from(&mut self, source: &Self) {
        match (self, source) {
            (Self::Compact(dst), Self::Compact(src)) => {
                dst.clear();
                dst.extend_from_slice(src);
            }
            (dst, src) => *dst = src.clone(),
        }
    }

    pub(super) fn get(&self, key: &K) -> Option<&V> {
        match self {
            Self::Compact(rows) => rows.binary_search_by_key(key, |r| r.0).ok().map(|i| &rows[i].1),
            Self::Tree(rows) => rows.get(key),
        }
    }

    pub(super) fn insert(&mut self, key: K, value: V) -> Option<V> {
        let rows = match self {
            Self::Compact(rows) => rows,
            Self::Tree(rows) => return rows.insert(key, value),
        };
        match rows.binary_search_by_key(&key, |r| r.0) {
            Ok(i) => Some(core::mem::replace(&mut rows[i].1, value)),
            Err(i) if rows.len() < crate::flow::INLINE_KEYS => {
                rows.insert(i, (key, value));
                None
            }
            Err(_) => {
                let mut tree = BTreeMap::new();
                tree.extend(rows.drain(..));
                tree.insert(key, value);
                *self = Self::Tree(tree);
                None
            }
        }
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&K, &V)> + Clone {
        let (flat, tree) = match self {
            Self::Compact(rows) => (rows.as_slice(), None),
            Self::Tree(rows) => ([].as_slice(), Some(rows)),
        };
        flat.iter().map(|(k, v)| (k, v)).chain(tree.into_iter().flatten())
    }

    pub(super) fn keys(&self) -> impl Iterator<Item = &K> + Clone {
        self.iter().map(|(k, _)| k)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_preserves_canonical_order_across_promotion() {
        let mut edits = Changes::default();
        let limit = crate::flow::INLINE_KEYS;
        for key in (0..limit).rev() {
            assert_eq!(edits.insert(key, key), None);
        }
        let previous = edits.clone();
        assert_eq!(edits.insert(1, 90), Some(1));
        assert_eq!(edits.insert(limit, limit), None);
        assert_eq!(edits.insert(1, 91), Some(90));
        assert_eq!(previous.get(&1), Some(&1));
        assert_eq!(edits.get(&1), Some(&91));
        assert!(edits.keys().copied().eq(0..=limit));
    }
}
