//! SHAMap trie — insert, lookup, delete, and root hash computation.
//!
//! Inner nodes store actual child node references (not just hashes),
//! enabling full traversal for lookup and deletion.

use xrpl_core::types::Hash256;

use super::node::{nibble_at, InnerNode, LeafNode, SHAMapNode, ZERO_HASH};
use crate::LedgerError;

/// The type of SHAMap tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeType {
    /// Account state tree (ledger objects).
    State,
    /// Transaction tree.
    Transaction,
}

/// A SHAMap — Merkle-Patricia trie with branching factor 16.
///
/// Keys are 256-bit hashes. Navigation uses nibbles (4-bit segments) of the key.
/// Maximum depth: 64 (one nibble per level, 32 bytes = 64 nibbles).
///
/// Inner nodes store actual child references, enabling full traversal.
/// The root hash is computed lazily from the tree structure.
#[derive(Debug, Clone)]
pub struct SHAMap {
    /// Root node — always starts as an empty InnerNode.
    pub root: SHAMapNode,
    tree_type: TreeType,
    size: usize,
}

impl SHAMap {
    /// Create a new empty SHAMap.
    pub fn new(tree_type: TreeType) -> Self {
        Self {
            root: SHAMapNode::Inner(Box::<InnerNode>::default()),
            tree_type,
            size: 0,
        }
    }

    /// Create a SHAMap from a pre-built root node (bulk construction).
    pub fn from_root(root: SHAMapNode, tree_type: TreeType, size: usize) -> Self {
        Self { root, tree_type, size }
    }

    pub fn tree_type(&self) -> TreeType {
        self.tree_type
    }

    pub fn len(&self) -> usize {
        self.size
    }

    pub fn is_empty(&self) -> bool {
        self.size == 0
    }

    /// Clear all cached inner node hashes. The next root_hash() recomputes from scratch.
    /// This is a workaround for stale cache bugs in the incremental update path.
    pub fn invalidate_caches(&mut self) {
        self.root.invalidate_all_caches();
    }

    /// Compute the root hash of the tree.
    pub fn root_hash(&self) -> Hash256 {
        if self.is_empty() {
            return ZERO_HASH;
        }
        self.root.hash()
    }

    /// Access the root node (for traversal, e.g., diff).
    pub fn root_node(&self) -> &SHAMapNode {
        &self.root
    }

    /// Look up a value by key.
    /// Collect the keys of all leaves whose key begins with `prefix` (byte
    /// granularity), sorted ascending. Used by the offer-crossing walk to
    /// enumerate a book's quality directories from loaded state.
    pub fn keys_with_prefix(&self, prefix: &[u8]) -> Vec<Hash256> {
        fn collect(node: &SHAMapNode, prefix: &[u8], depth: usize, out: &mut Vec<Hash256>) {
            match node {
                SHAMapNode::Leaf(leaf) => {
                    if leaf.key().0[..prefix.len().min(32)] == prefix[..prefix.len().min(32)] {
                        out.push(*leaf.key());
                    }
                }
                SHAMapNode::Inner(inner) => {
                    if depth >= prefix.len() * 2 {
                        for i in 0..16u8 {
                            if let Some(c) = inner.get_child_node(i) {
                                collect(c, prefix, depth + 1, out);
                            }
                        }
                    } else {
                        let byte = prefix[depth / 2];
                        let nib = if depth % 2 == 0 { byte >> 4 } else { byte & 0x0F };
                        if let Some(c) = inner.get_child_node(nib) {
                            collect(c, prefix, depth + 1, out);
                        }
                    }
                }
            }
        }
        let mut out = Vec::new();
        collect(&self.root, prefix, 0, &mut out);
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// The first key after `key` (`SHAMap::upper_bound`), found down one path of the tree.
    pub fn succ(&self, key: &Hash256) -> Option<Hash256> {
        // `on_path`: everything above is as in `key`, so what is below may still be at or before it.
        fn first(node: &SHAMapNode, key: &Hash256, depth: usize, on_path: bool) -> Option<Hash256> {
            match node {
                SHAMapNode::Leaf(leaf) => (!on_path || leaf.key().0 > key.0).then(|| *leaf.key()),
                SHAMapNode::Inner(inner) => {
                    let byte = key.0.get(depth / 2).copied().unwrap_or(0);
                    let own = if depth % 2 == 0 { byte >> 4 } else { byte & 0x0F };
                    let from = if on_path { own } else { 0 };
                    (from..16).find_map(|i| first(inner.get_child_node(i)?, key, depth + 1, on_path && i == own))
                }
            }
        }
        first(&self.root, key, 0, true)
    }

    pub fn lookup(&self, key: &Hash256) -> Option<&[u8]> {
        lookup_in(&self.root, key, 0)
    }

    /// Insert a key-value pair. Returns true if the key was new (not an overwrite).
    pub fn insert(&mut self, key: Hash256, data: Vec<u8>) -> Result<bool, LedgerError> {
        let is_new = insert_into_mut(&mut self.root, key, data, 0)?;
        if is_new {
            self.size += 1;
        }
        Ok(is_new)
    }

    /// Insert a hash-only leaf (no data stored). Used for memory-efficient
    /// state hash computation where leaf data is never read back.
    pub fn insert_hash_only(&mut self, key: Hash256, leaf_hash: Hash256) -> Result<bool, LedgerError> {
        let is_new = insert_hash_only_mut(&mut self.root, key, leaf_hash, 0)?;
        if is_new {
            self.size += 1;
        }
        Ok(is_new)
    }

    /// Delete a key. Returns true if the key was found and removed.
    pub fn delete(&mut self, key: &Hash256) -> Result<bool, LedgerError> {
        let found = delete_from_mut(&mut self.root, key, 0)?;
        if found {
            self.size -= 1;
        }
        Ok(found)
    }
}

// ---- Recursive helpers ----

fn lookup_in<'a>(node: &'a SHAMapNode, key: &Hash256, depth: usize) -> Option<&'a [u8]> {
    match node {
        SHAMapNode::Leaf(leaf) => {
            if leaf.key() == key {
                Some(leaf.data())
            } else {
                None
            }
        }
        SHAMapNode::Inner(inner) => {
            let nibble = nibble_at(key, depth);
            inner.get_child_node(nibble).and_then(|child| lookup_in(child, key, depth + 1))
        }
    }
}

/// In-place insert — modifies the tree without cloning.
///
/// Depth semantics: a 32-byte key has 64 nibbles, consumed by inners at
/// depths 0..=63 — so a LEAF at depth 64 is legal and occurs exactly when
/// two keys share their first 63 nibbles (adjacent book-page qualities do
/// this constantly). The old top-of-function `depth >= 64` guard refused to
/// even LOOK at such a leaf: building the depth-64 pair succeeded, but every
/// LATER overwrite of either key errored — and every `let _ = insert(...)`
/// caller silently lost the write while lookup/delete (unguarded) kept
/// serving the stale leaf. That was the live shadow's 2026-08-31
/// RECONCILE-LEAK / frozen-book-page class. The impossible cases stay
/// guarded where they are actually impossible: an INNER at depth 64 cannot
/// exist (a depth-63 split of distinct keys always diverges), and a
/// leaf-split at depth 63 with equal nibbles would mean two distinct keys
/// sharing all 64 nibbles.
fn insert_into_mut(
    node: &mut SHAMapNode,
    key: Hash256,
    data: Vec<u8>,
    depth: usize,
) -> Result<bool, LedgerError> {
    match node {
        SHAMapNode::Inner(ref mut inner) => {
            if depth >= 64 {
                return Err(LedgerError::InvalidTreeType(
                    "SHAMap inner node at depth 64 (structurally impossible)".to_string(),
                ));
            }
            let nibble = nibble_at(&key, depth);

            if inner.has_child(nibble) {
                // Recurse into the existing child in-place
                let child = inner.get_child_node_mut(nibble).unwrap();
                insert_into_mut(child, key, data, depth + 1)
            } else {
                // Empty slot — place the leaf directly
                inner.set_child_node(nibble, SHAMapNode::Leaf(LeafNode::new(key, data)));
                Ok(true)
            }
        }
        SHAMapNode::Leaf(ref existing) => {
            if existing.key() == &key {
                // Overwrite existing leaf in place
                *node = SHAMapNode::Leaf(LeafNode::new(key, data));
                Ok(false)
            } else {
                // Collision — replace this leaf with an inner node containing both
                if depth >= 64 {
                    return Err(LedgerError::InvalidTreeType(
                        "SHAMap: two distinct keys sharing all 64 nibbles".to_string(),
                    ));
                }
                let existing_key = *existing.key();
                let existing_nibble = nibble_at(&existing_key, depth);
                let new_nibble = nibble_at(&key, depth);

                // Take the existing leaf out, replace with inner
                let old_node = std::mem::replace(
                    node,
                    SHAMapNode::Inner(Box::<InnerNode>::default()),
                );

                if let SHAMapNode::Inner(ref mut inner) = node {
                    if existing_nibble == new_nibble {
                        // Same nibble — place existing leaf, then recurse to split deeper
                        inner.set_child_node(existing_nibble, old_node);
                        let child = inner.get_child_node_mut(existing_nibble).unwrap();
                        insert_into_mut(child, key, data, depth + 1)?;
                    } else {
                        // Different nibbles — place both as direct children
                        inner.set_child_node(existing_nibble, old_node);
                        inner.set_child_node(new_nibble, SHAMapNode::Leaf(LeafNode::new(key, data)));
                    }
                }
                Ok(true)
            }
        }
    }
}

/// In-place delete — modifies the tree without cloning.
fn delete_from_mut(
    node: &mut SHAMapNode,
    key: &Hash256,
    depth: usize,
) -> Result<bool, LedgerError> {
    match node {
        SHAMapNode::Leaf(ref leaf) => {
            if leaf.key() == key {
                // Replace leaf with empty inner (parent handles collapsing)
                *node = SHAMapNode::Inner(Box::<InnerNode>::default());
                Ok(true)
            } else {
                Ok(false)
            }
        }
        SHAMapNode::Inner(ref mut inner) => {
            let nibble = nibble_at(key, depth);

            if !inner.has_child(nibble) {
                return Ok(false);
            }

            let child = inner.get_child_node_mut(nibble).unwrap();
            let found = delete_from_mut(child, key, depth + 1)?;

            if !found {
                return Ok(false);
            }

            // If child became an empty inner node, remove it
            if let SHAMapNode::Inner(ref i) = inner.get_child_node(nibble).unwrap() {
                if i.is_empty() {
                    inner.remove_child(nibble);
                }
            }

            // Recursive structural collapse: if this inner node has exactly 1 child,
            // and walking down single-child inners leads to a leaf, promote
            // that leaf all the way up to this position.
            // Prevents inner→inner→...→leaf chains from forming after multiple deletes.
            fn find_sole_leaf(n: &SHAMapNode) -> Option<LeafNode> {
                match n {
                    // Clone the ACTUAL leaf so its data (not just its hash) is
                    // preserved when promoted up the collapsed chain. Reconstructing
                    // it hash-only (the old bug, reaudit F4) zeroed the data of the
                    // surviving sibling in State trees while keeping the hash —
                    // invisible to the signing path, corrupting lookups.
                    SHAMapNode::Leaf(l) => Some(l.clone()),
                    SHAMapNode::Inner(i) => {
                        if i.child_count() == 1 {
                            if let Some(idx) = i.only_child_index() {
                                return find_sole_leaf(i.get_child_node(idx).unwrap());
                            }
                        }
                        None // 0 or 2+ children
                    }
                }
            }
            if let SHAMapNode::Inner(ref i) = node {
                if i.child_count() == 1 {
                    if let Some(leaf) = find_sole_leaf(node) {
                        *node = SHAMapNode::Leaf(leaf);
                    }
                }
            }

            Ok(true)
        }
    }
}

/// In-place insert of a hash-only leaf — no data stored, only the pre-computed hash.
fn insert_hash_only_mut(
    node: &mut SHAMapNode,
    key: Hash256,
    leaf_hash: Hash256,
    depth: usize,
) -> Result<bool, LedgerError> {
    // Same depth semantics as insert_into_mut: a leaf at depth 64 is legal
    // (63 shared nibbles), an inner there is impossible, and so is a
    // leaf-split of distinct keys at depth 64.
    match node {
        SHAMapNode::Inner(ref mut inner) => {
            if depth >= 64 {
                return Err(LedgerError::InvalidTreeType(
                    "SHAMap inner node at depth 64 (structurally impossible)".to_string(),
                ));
            }
            let nibble = nibble_at(&key, depth);

            if inner.has_child(nibble) {
                let child = inner.get_child_node_mut(nibble).unwrap();
                insert_hash_only_mut(child, key, leaf_hash, depth + 1)
            } else {
                inner.set_child_node(nibble, SHAMapNode::Leaf(LeafNode::new_hash_only(key, leaf_hash)));
                Ok(true)
            }
        }
        SHAMapNode::Leaf(ref existing) => {
            if existing.key() == &key {
                *node = SHAMapNode::Leaf(LeafNode::new_hash_only(key, leaf_hash));
                Ok(false)
            } else {
                if depth >= 64 {
                    return Err(LedgerError::InvalidTreeType(
                        "SHAMap: two distinct keys sharing all 64 nibbles".to_string(),
                    ));
                }
                let existing_key = *existing.key();
                let existing_nibble = nibble_at(&existing_key, depth);
                let new_nibble = nibble_at(&key, depth);

                let old_node = std::mem::replace(
                    node,
                    SHAMapNode::Inner(Box::<InnerNode>::default()),
                );

                if let SHAMapNode::Inner(ref mut inner) = node {
                    if existing_nibble == new_nibble {
                        inner.set_child_node(existing_nibble, old_node);
                        let child = inner.get_child_node_mut(existing_nibble).unwrap();
                        insert_hash_only_mut(child, key, leaf_hash, depth + 1)?;
                    } else {
                        inner.set_child_node(existing_nibble, old_node);
                        inner.set_child_node(new_nibble, SHAMapNode::Leaf(LeafNode::new_hash_only(key, leaf_hash)));
                    }
                }
                Ok(true)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_key(byte: u8) -> Hash256 {
        Hash256([byte; 32])
    }

    #[test]
    fn empty_tree() {
        let tree = SHAMap::new(TreeType::State);
        assert!(tree.is_empty());
        assert_eq!(tree.len(), 0);
        assert_eq!(tree.root_hash(), ZERO_HASH);
    }

    #[test]
    fn insert_and_lookup() {
        let mut tree = SHAMap::new(TreeType::State);
        let key = make_key(0xAA);
        tree.insert(key, vec![1, 2, 3]).unwrap();

        assert_eq!(tree.len(), 1);
        assert_eq!(tree.lookup(&key), Some(&[1, 2, 3][..]));
        assert_eq!(tree.lookup(&make_key(0xBB)), None);
    }

    #[test]
    fn insert_overwrite() {
        let mut tree = SHAMap::new(TreeType::State);
        let key = make_key(0xAA);

        let is_new = tree.insert(key, vec![1]).unwrap();
        assert!(is_new);
        assert_eq!(tree.len(), 1);

        let is_new = tree.insert(key, vec![2]).unwrap();
        assert!(!is_new);
        assert_eq!(tree.len(), 1); // size unchanged
        assert_eq!(tree.lookup(&key), Some(&[2][..]));
    }

    #[test]
    fn insert_multiple_different_first_nibble() {
        let mut tree = SHAMap::new(TreeType::State);

        let mut k1 = [0u8; 32]; k1[0] = 0x10;
        let mut k2 = [0u8; 32]; k2[0] = 0x20;
        let mut k3 = [0u8; 32]; k3[0] = 0x30;

        tree.insert(Hash256(k1), vec![1]).unwrap();
        tree.insert(Hash256(k2), vec![2]).unwrap();
        tree.insert(Hash256(k3), vec![3]).unwrap();

        assert_eq!(tree.len(), 3);
        assert_eq!(tree.lookup(&Hash256(k1)), Some(&[1][..]));
        assert_eq!(tree.lookup(&Hash256(k2)), Some(&[2][..]));
        assert_eq!(tree.lookup(&Hash256(k3)), Some(&[3][..]));
    }

    #[test]
    fn insert_collision_same_first_nibble() {
        let mut tree = SHAMap::new(TreeType::State);

        let mut k1 = [0u8; 32]; k1[0] = 0xA1;
        let mut k2 = [0u8; 32]; k2[0] = 0xA2;

        tree.insert(Hash256(k1), vec![1]).unwrap();
        tree.insert(Hash256(k2), vec![2]).unwrap();

        assert_eq!(tree.len(), 2);
        assert_eq!(tree.lookup(&Hash256(k1)), Some(&[1][..]));
        assert_eq!(tree.lookup(&Hash256(k2)), Some(&[2][..]));
    }

    #[test]
    fn insert_deep_collision() {
        let mut tree = SHAMap::new(TreeType::State);

        // Keys share the first 4 nibbles (2 bytes) but differ at nibble 4
        let mut k1 = [0u8; 32]; k1[0] = 0xAB; k1[1] = 0xC1;
        let mut k2 = [0u8; 32]; k2[0] = 0xAB; k2[1] = 0xC2;

        tree.insert(Hash256(k1), vec![1]).unwrap();
        tree.insert(Hash256(k2), vec![2]).unwrap();

        assert_eq!(tree.len(), 2);
        assert_eq!(tree.lookup(&Hash256(k1)), Some(&[1][..]));
        assert_eq!(tree.lookup(&Hash256(k2)), Some(&[2][..]));
    }

    #[test]
    fn delete_existing() {
        let mut tree = SHAMap::new(TreeType::State);
        let key = make_key(0xBB);

        tree.insert(key, vec![1, 2, 3]).unwrap();
        assert_eq!(tree.len(), 1);

        let found = tree.delete(&key).unwrap();
        assert!(found);
        assert_eq!(tree.len(), 0);
        assert_eq!(tree.lookup(&key), None);
    }

    #[test]
    fn delete_nonexistent() {
        let mut tree = SHAMap::new(TreeType::State);
        tree.insert(make_key(0xAA), vec![1]).unwrap();

        let found = tree.delete(&make_key(0xBB)).unwrap();
        assert!(!found);
        assert_eq!(tree.len(), 1);
    }

    #[test]
    fn delete_preserves_siblings() {
        let mut tree = SHAMap::new(TreeType::State);

        let mut k1 = [0u8; 32]; k1[0] = 0x10;
        let mut k2 = [0u8; 32]; k2[0] = 0x20;

        tree.insert(Hash256(k1), vec![1]).unwrap();
        tree.insert(Hash256(k2), vec![2]).unwrap();
        assert_eq!(tree.len(), 2);

        tree.delete(&Hash256(k1)).unwrap();
        assert_eq!(tree.len(), 1);
        assert_eq!(tree.lookup(&Hash256(k1)), None);
        assert_eq!(tree.lookup(&Hash256(k2)), Some(&[2][..]));
    }

    #[test]
    fn delete_collapse_through_multiple_inners_preserves_data() {
        // k1 and k2 share the first nibble (0x1) and split at the second, so the
        // tree is root -> inner -> {leaf k1, leaf k2}. Deleting k2 forces a
        // multi-level structural collapse (inner -> root); the surviving leaf's
        // DATA must survive every promotion, not just its hash.
        let mut tree = SHAMap::new(TreeType::State);
        let mut k1 = [0u8; 32]; k1[0] = 0x11;
        let mut k2 = [0u8; 32]; k2[0] = 0x12;

        tree.insert(Hash256(k1), vec![1]).unwrap();
        tree.insert(Hash256(k2), vec![2]).unwrap();
        tree.delete(&Hash256(k2)).unwrap();

        assert_eq!(tree.len(), 1);
        assert_eq!(tree.lookup(&Hash256(k2)), None);
        assert_eq!(tree.lookup(&Hash256(k1)), Some(&[1][..]));

        // After collapse the tree must be identical to one built with only k1.
        let mut fresh = SHAMap::new(TreeType::State);
        fresh.insert(Hash256(k1), vec![1]).unwrap();
        assert_eq!(tree.root_hash(), fresh.root_hash());
    }

    #[test]
    fn root_hash_deterministic() {
        let mut t1 = SHAMap::new(TreeType::State);
        let mut t2 = SHAMap::new(TreeType::State);

        t1.insert(make_key(0xAA), vec![1, 2, 3]).unwrap();
        t2.insert(make_key(0xAA), vec![1, 2, 3]).unwrap();

        assert_eq!(t1.root_hash(), t2.root_hash());
    }

    #[test]
    fn different_data_different_hash() {
        let mut t1 = SHAMap::new(TreeType::State);
        let mut t2 = SHAMap::new(TreeType::State);

        t1.insert(make_key(0xAA), vec![1, 2, 3]).unwrap();
        t2.insert(make_key(0xAA), vec![4, 5, 6]).unwrap();

        assert_ne!(t1.root_hash(), t2.root_hash());
    }

    #[test]
    fn order_independence() {
        let mut t1 = SHAMap::new(TreeType::State);
        let mut t2 = SHAMap::new(TreeType::State);

        let keys: Vec<(Hash256, Vec<u8>)> = (0..10u8).map(|i| {
            let mut k = [0u8; 32];
            k[0] = i * 17;
            (Hash256(k), vec![i])
        }).collect();

        // Forward order
        for (k, v) in &keys {
            t1.insert(*k, v.clone()).unwrap();
        }

        // Reverse order
        for (k, v) in keys.iter().rev() {
            t2.insert(*k, v.clone()).unwrap();
        }

        assert_eq!(t1.root_hash(), t2.root_hash());

        // Verify all lookups work in both
        for (k, v) in &keys {
            assert_eq!(t1.lookup(k), Some(v.as_slice()));
            assert_eq!(t2.lookup(k), Some(v.as_slice()));
        }
    }

    #[test]
    fn insert_many_and_lookup_all() {
        let mut tree = SHAMap::new(TreeType::State);
        for i in 0..=255u8 {
            tree.insert(make_key(i), vec![i]).unwrap();
        }
        assert_eq!(tree.len(), 256);

        for i in 0..=255u8 {
            assert_eq!(tree.lookup(&make_key(i)), Some(&[i][..]),
                "lookup failed for key 0x{i:02x}");
        }
    }
}
