//! A B+ tree: an ordered map whose values all live in its leaves, with the
//! leaves chained in key order.
//!
//! The nodes sit in two vectors and refer to each other by position. Nodes
//! are therefore never copied to walk the tree, the chain of leaves needs no
//! shared ownership, and dropping a tree of any size is a flat loop. Every
//! operation is iterative too.
//!
//! Every branch has one child more than it has keys. The keys under
//! `children[i]` are below `keys[i]` and the ones under `children[i + 1]` are
//! not. A separator can outlive the entry it was copied from.
#![allow(dead_code, reason = "indexes use std's BTreeMap; nothing calls this")]

use std::fmt;
use std::iter::FusedIterator;
use std::mem;
use std::ops::{Bound, Index, IndexMut, RangeBounds};

/// The smallest order a tree can have: the halves of a branch split in two
/// must still be branches.
const MIN_ORDER: usize = 3;

/// The order asked for is too small for a B+ tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidOrder(pub usize);

impl fmt::Display for InvalidOrder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "a B+ tree needs an order of at least {}, not {}",
            MIN_ORDER, self.0
        )
    }
}

impl std::error::Error for InvalidOrder {}

/// An ordered map. See the [module documentation](self).
#[derive(Clone)]
pub struct BPTree<K, V> {
    /// Most children a branch can have.
    order: usize,
    len: usize,
    /// How many levels of branches there are above the leaves.
    height: usize,
    /// Position of the root: in `leaves` if `height` is 0, else in `branches`.
    root: usize,
    leaves: Arena<Leaf<K, V>>,
    branches: Arena<Branch<K>>,
}

#[derive(Clone)]
struct Leaf<K, V> {
    entries: Vec<(K, V)>,
    next: Option<usize>,
}

#[derive(Clone)]
struct Branch<K> {
    keys: Vec<K>,
    children: Vec<usize>,
}

/// The branches from the root down to a leaf, each with the position, among
/// its children, of the one that leads there.
type Path = Vec<(usize, usize)>;

impl<K: Ord + Clone, V> BPTree<K, V> {
    /// An empty tree whose branches have at most `order` children and whose
    /// leaves have at most `order - 1` entries.
    pub fn new(order: usize) -> Result<Self, InvalidOrder> {
        if order < MIN_ORDER {
            return Err(InvalidOrder(order));
        }
        let mut leaves = Arena::default();
        let root = leaves.add(Leaf::default());
        Ok(BPTree {
            order,
            len: 0,
            height: 0,
            root,
            leaves,
            branches: Arena::default(),
        })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, key: &K) -> Option<&V> {
        let entries = &self.leaves[self.leaf_for(key)].entries;
        let position = find(entries, key).ok()?;
        Some(&entries[position].1)
    }

    /// Adds an entry, or replaces the value of the one with the same key and
    /// returns the old value.
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        let (leaf, path) = self.path_to(&key);
        let entries = &mut self.leaves[leaf].entries;
        match find(entries, &key) {
            Ok(position) => return Some(mem::replace(&mut entries[position].1, value)),
            Err(position) => entries.insert(position, (key, value)),
        }
        self.len += 1;
        if self.leaves[leaf].entries.len() > self.max_entries() {
            self.split(leaf, path);
        }
        None
    }

    /// Takes the entry with this key out and returns its value.
    pub fn remove(&mut self, key: &K) -> Option<V> {
        let (leaf, path) = self.path_to(key);
        let entries = &mut self.leaves[leaf].entries;
        let position = find(entries, key).ok()?;
        let (_, value) = entries.remove(position);
        self.len -= 1;
        if self.leaves[leaf].entries.len() < self.min_entries() {
            self.refill(path);
        }
        Some(value)
    }

    /// The entries whose keys are within `bounds`, in ascending order. Bounds
    /// that cross give no entries.
    pub fn range(&self, bounds: impl RangeBounds<K>) -> Range<'_, K, V> {
        let (leaf, position) = match bounds.start_bound() {
            Bound::Unbounded => (self.first_leaf(), 0),
            Bound::Included(start) => self.seek(start, |key| key < start),
            Bound::Excluded(start) => self.seek(start, |key| key <= start),
        };
        Range {
            tree: self,
            leaf: Some(leaf),
            position,
            end: bounds.end_bound().cloned(),
        }
    }

    /// Every entry, in ascending order of keys.
    pub fn iter(&self) -> Range<'_, K, V> {
        self.range(..)
    }

    fn max_entries(&self) -> usize {
        self.order - 1
    }

    /// Fewest entries a leaf can have, unless it is the root.
    fn min_entries(&self) -> usize {
        self.order / 2
    }

    /// Fewest children a branch can have, unless it is the root.
    fn min_children(&self) -> usize {
        self.order.div_ceil(2)
    }

    /// The leaf where `key` is, or would go.
    fn leaf_for(&self, key: &K) -> usize {
        let mut node = self.root;
        for _ in 0..self.height {
            let branch = &self.branches[node];
            node = branch.children[branch.position_of(key)];
        }
        node
    }

    /// Same as [`BPTree::leaf_for`], with the path that leads to the leaf.
    fn path_to(&self, key: &K) -> (usize, Path) {
        let mut path = Path::with_capacity(self.height);
        let mut node = self.root;
        for _ in 0..self.height {
            let branch = &self.branches[node];
            let position = branch.position_of(key);
            path.push((node, position));
            node = branch.children[position];
        }
        (node, path)
    }

    fn first_leaf(&self) -> usize {
        let mut node = self.root;
        for _ in 0..self.height {
            node = self.branches[node].children[0];
        }
        node
    }

    /// The place of the first entry in the leaf for `key` that is not
    /// `before` the start of a range. It can be past the leaf's last entry.
    fn seek(&self, key: &K, before: impl Fn(&K) -> bool) -> (usize, usize) {
        let leaf = self.leaf_for(key);
        let entries = &self.leaves[leaf].entries;
        (leaf, entries.partition_point(|(key, _)| before(key)))
    }

    /// Splits a leaf with one entry too many, then every branch on the path
    /// to it that this leaves with one child too many.
    fn split(&mut self, leaf: usize, path: Path) {
        let upper = self.leaves[leaf].split();
        let mut separator = upper.entries[0].0.clone();
        let mut sibling = self.leaves.add(upper);
        self.leaves[leaf].next = Some(sibling);

        for (node, position) in path.into_iter().rev() {
            let branch = &mut self.branches[node];
            branch.keys.insert(position, separator);
            branch.children.insert(position + 1, sibling);
            if branch.children.len() <= self.order {
                return;
            }
            let (middle, upper) = branch.split();
            separator = middle;
            sibling = self.branches.add(upper);
        }

        // The root itself was split.
        self.root = self.branches.add(Branch {
            keys: vec![separator],
            children: vec![self.root, sibling],
        });
        self.height += 1;
    }

    /// Fixes a leaf with one entry too few, then every branch on the path to
    /// it that this leaves with one child too few.
    fn refill(&mut self, mut path: Path) {
        // A leaf that is the root can have any number of entries.
        let Some((mut node, position)) = path.pop() else {
            return;
        };
        self.even_out_leaves(node, position);

        while self.branches[node].children.len() < self.min_children() {
            let Some((parent, position)) = path.pop() else {
                // Nothing to even the root out with: it goes when a single
                // child is left to take its place.
                if let [child] = self.branches[node].children[..] {
                    self.branches.take(node);
                    self.root = child;
                    self.height -= 1;
                }
                return;
            };
            self.even_out_branches(parent, position);
            node = parent;
        }
    }

    /// Joins the leaf at `position` among the children of `parent` with the
    /// one beside it. If that is too much for one leaf, shares it between the
    /// two instead.
    fn even_out_leaves(&mut self, parent: usize, position: usize) {
        let max_entries = self.max_entries();
        let parent = &mut self.branches[parent];
        let (position, left, right) = parent.siblings(position);
        let mut upper = self.leaves.take(right);
        let leaf = &mut self.leaves[left];
        leaf.entries.append(&mut upper.entries);
        leaf.next = upper.next;

        if leaf.entries.len() <= max_entries {
            parent.keys.remove(position);
            parent.children.remove(position + 1);
        } else {
            let upper = leaf.split();
            parent.keys[position] = upper.entries[0].0.clone();
            let sibling = self.leaves.add(upper);
            self.leaves[left].next = Some(sibling);
            parent.children[position + 1] = sibling;
        }
    }

    /// Same as [`BPTree::even_out_leaves`], for branches.
    fn even_out_branches(&mut self, parent: usize, position: usize) {
        let (position, left, right) = self.branches[parent].siblings(position);
        let mut upper = self.branches.take(right);
        let separator = self.branches[parent].keys.remove(position);

        // The separator comes down between the two halves.
        let branch = &mut self.branches[left];
        branch.keys.push(separator);
        branch.keys.append(&mut upper.keys);
        branch.children.append(&mut upper.children);

        if branch.children.len() <= self.order {
            self.branches[parent].children.remove(position + 1);
        } else {
            let (separator, upper) = branch.split();
            let sibling = self.branches.add(upper);
            let parent = &mut self.branches[parent];
            parent.keys.insert(position, separator);
            parent.children[position + 1] = sibling;
        }
    }
}

impl<K: Ord + Clone + fmt::Debug, V: fmt::Debug> fmt::Debug for BPTree<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self).finish()
    }
}

impl<'a, K: Ord + Clone, V> IntoIterator for &'a BPTree<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = Range<'a, K, V>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Entries of a [`BPTree`] in ascending order of keys.
#[derive(Clone)]
pub struct Range<'a, K, V> {
    tree: &'a BPTree<K, V>,
    /// The leaf and place of the next entry, or `None` after the last one.
    leaf: Option<usize>,
    position: usize,
    end: Bound<K>,
}

impl<'a, K: Ord, V> Iterator for Range<'a, K, V> {
    type Item = (&'a K, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let leaf = &self.tree.leaves[self.leaf?];
            let Some((key, value)) = leaf.entries.get(self.position) else {
                self.leaf = leaf.next;
                self.position = 0;
                continue;
            };
            let within = match &self.end {
                Bound::Unbounded => true,
                Bound::Included(end) => key <= end,
                Bound::Excluded(end) => key < end,
            };
            if !within {
                self.leaf = None;
                return None;
            }
            self.position += 1;
            return Some((key, value));
        }
    }
}

impl<K: Ord, V> FusedIterator for Range<'_, K, V> {}

impl<K, V> Leaf<K, V> {
    /// Moves the upper half of the entries to a new leaf that is followed by
    /// what followed this one.
    fn split(&mut self) -> Self {
        Leaf {
            entries: self.entries.split_off(self.entries.len() / 2),
            next: self.next,
        }
    }
}

impl<K, V> Default for Leaf<K, V> {
    fn default() -> Self {
        Leaf {
            entries: Vec::new(),
            next: None,
        }
    }
}

impl<K> Branch<K> {
    /// Moves the upper half of the children to a new branch, also giving the
    /// key that tells the two apart.
    fn split(&mut self) -> (K, Self) {
        let middle = self.children.len() / 2;
        let upper = Branch {
            keys: self.keys.split_off(middle),
            children: self.children.split_off(middle),
        };
        (self.keys.remove(middle - 1), upper)
    }

    /// The child at `position` and the one before it, or after it if it is
    /// the first: the position of the left one, then both of them.
    fn siblings(&self, position: usize) -> (usize, usize, usize) {
        let left = position.saturating_sub(1);
        (left, self.children[left], self.children[left + 1])
    }
}

impl<K: Ord> Branch<K> {
    /// Position of the child under which `key` is, or would go.
    fn position_of(&self, key: &K) -> usize {
        self.keys.partition_point(|separator| separator <= key)
    }
}

impl<K> Default for Branch<K> {
    fn default() -> Self {
        Branch {
            keys: Vec::new(),
            children: Vec::new(),
        }
    }
}

/// The place of `key` among a leaf's entries, or where it would go.
fn find<K: Ord, V>(entries: &[(K, V)], key: &K) -> Result<usize, usize> {
    entries.binary_search_by(|(other, _)| other.cmp(key))
}

/// Nodes known by their position. The positions of those taken out are used
/// again, last one first.
#[derive(Clone)]
struct Arena<T> {
    nodes: Vec<T>,
    vacant: Vec<usize>,
}

impl<T> Default for Arena<T> {
    fn default() -> Self {
        Arena {
            nodes: Vec::new(),
            vacant: Vec::new(),
        }
    }
}

impl<T: Default> Arena<T> {
    fn add(&mut self, node: T) -> usize {
        match self.vacant.pop() {
            Some(position) => {
                self.nodes[position] = node;
                position
            }
            None => {
                self.nodes.push(node);
                self.nodes.len() - 1
            }
        }
    }

    fn take(&mut self, position: usize) -> T {
        self.vacant.push(position);
        mem::take(&mut self.nodes[position])
    }
}

impl<T> Index<usize> for Arena<T> {
    type Output = T;

    fn index(&self, position: usize) -> &T {
        &self.nodes[position]
    }
}

impl<T> IndexMut<usize> for Arena<T> {
    fn index_mut(&mut self, position: usize) -> &mut T {
        &mut self.nodes[position]
    }
}

#[cfg(test)]
impl<K: Ord + Clone + fmt::Debug, V> BPTree<K, V> {
    /// Panics if the tree is not a well-formed B+ tree of its order.
    fn check_invariants(&self) {
        // Every node of a level, with the keys it must be within: from the
        // first one, included, to the second one, left out.
        type Level<'a, K> = Vec<(usize, Option<&'a K>, Option<&'a K>)>;
        let mut level: Level<K> = vec![(self.root, None, None)];
        let mut branches_seen = Vec::new();

        for depth in 0..self.height {
            let mut below: Level<K> = Vec::new();
            for (node, low, high) in level {
                branches_seen.push(node);
                let Branch { keys, children } = &self.branches[node];
                let fewest = if depth == 0 { 2 } else { self.min_children() };
                assert!(children.len() >= fewest, "underfull branch: {:?}", keys);
                assert!(children.len() <= self.order, "overfull branch: {:?}", keys);
                assert_eq!(children.len(), keys.len() + 1);
                assert!(keys.is_sorted_by(|a, b| a < b), "{:?}", keys);
                assert!(low.is_none_or(|low| keys.iter().all(|key| low <= key)));
                assert!(high.is_none_or(|high| keys.iter().all(|key| key < high)));
                for (position, &child) in children.iter().enumerate() {
                    let low = match position {
                        0 => low,
                        _ => Some(&keys[position - 1]),
                    };
                    below.push((child, low, keys.get(position).or(high)));
                }
            }
            level = below;
        }

        let mut len = 0;
        for (position, &(node, low, high)) in level.iter().enumerate() {
            let Leaf { entries, next } = &self.leaves[node];
            let fewest = if self.height == 0 {
                0
            } else {
                self.min_entries()
            };
            assert!(entries.len() >= fewest, "underfull leaf");
            assert!(entries.len() <= self.max_entries(), "overfull leaf");
            assert!(entries.is_sorted_by(|(a, _), (b, _)| a < b));
            assert!(low.is_none_or(|low| entries.iter().all(|(key, _)| low <= key)));
            assert!(high.is_none_or(|high| entries.iter().all(|(key, _)| key < high)));
            assert_eq!(*next, level.get(position + 1).map(|&(node, ..)| node));
            len += entries.len();
        }
        assert_eq!(len, self.len);

        let leaves_seen = level.into_iter().map(|(node, ..)| node).collect();
        self.leaves.check_positions(leaves_seen);
        self.branches.check_positions(branches_seen);
    }
}

#[cfg(test)]
impl<T> Arena<T> {
    /// Panics unless every position is either in use, once, or vacant.
    fn check_positions(&self, in_use: Vec<usize>) {
        let mut positions = [in_use, self.vacant.clone()].concat();
        positions.sort_unstable();
        assert!(positions.into_iter().eq(0..self.nodes.len()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::rc::Rc;

    const ORDERS: [usize; 9] = [3, 4, 5, 6, 7, 8, 16, 33, 128];

    /// xorshift64, so that the tests are the same on every run.
    struct Random(u64);

    impl Random {
        fn below(&mut self, limit: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % limit
        }

        fn shuffle<T>(&mut self, items: &mut [T]) {
            for last in (1..items.len()).rev() {
                items.swap(last, self.below(last as u64 + 1) as usize);
            }
        }

        fn bound(&mut self, limit: u64) -> Bound<i64> {
            let key = self.below(limit) as i64;
            match self.below(3) {
                0 => Bound::Included(key),
                1 => Bound::Excluded(key),
                _ => Bound::Unbounded,
            }
        }
    }

    fn tree<V>(order: usize) -> BPTree<i64, V> {
        BPTree::new(order).unwrap()
    }

    fn filled(order: usize, keys: impl IntoIterator<Item = i64>) -> BPTree<i64, i64> {
        let mut tree = tree(order);
        for key in keys {
            tree.insert(key, key * 10);
        }
        tree
    }

    fn keys(entries: Range<'_, i64, i64>) -> Vec<i64> {
        entries.map(|(key, _)| *key).collect()
    }

    /// `BTreeMap::range`, which panics on bounds that cross.
    fn model_range(
        model: &BTreeMap<i64, u64>,
        bounds: (Bound<i64>, Bound<i64>),
    ) -> Vec<(&i64, &u64)> {
        model
            .iter()
            .filter(|(key, _)| bounds.contains(*key))
            .collect()
    }

    /// Runs the same random operations on a tree and on a `BTreeMap`, then
    /// removes everything.
    fn compare_with_btreemap(order: usize, key_limit: u64, operations: u64, check_every: u64) {
        let mut random = Random(0x9e37_79b9_7f4a_7c15 ^ order as u64 ^ key_limit << 20);
        let mut tree = tree(order);
        let mut model = BTreeMap::new();

        for step in 0..operations {
            let key = random.below(key_limit) as i64;
            // Grows for a while, then shrinks for a while.
            let removals = if step / 1_000 % 2 == 0 { 3 } else { 6 };
            if random.below(10) < removals {
                assert_eq!(tree.remove(&key), model.remove(&key), "step {}", step);
            } else {
                let previous = model.insert(key, step);
                assert_eq!(tree.insert(key, step), previous, "step {}", step);
            }

            let key = random.below(key_limit) as i64;
            assert_eq!(tree.get(&key), model.get(&key), "step {}", step);
            assert_eq!(tree.len(), model.len());
            assert_eq!(tree.is_empty(), model.is_empty());
            if step % check_every == 0 {
                tree.check_invariants();
                assert!(tree.iter().eq(model.iter()), "step {}", step);
                let bounds = (random.bound(key_limit), random.bound(key_limit));
                let range: Vec<_> = tree.range(bounds).collect();
                assert_eq!(range, model_range(&model, bounds), "{:?}", bounds);
            }
        }

        assert!(!model.is_empty());
        let mut keys: Vec<i64> = model.keys().copied().collect();
        random.shuffle(&mut keys);
        for keys in keys.chunks(check_every as usize) {
            for key in keys {
                assert_eq!(tree.remove(key), model.remove(key));
                assert_eq!(tree.remove(key), None);
            }
            tree.check_invariants();
            assert!(tree.iter().eq(model.iter()));
        }
        tree.check_invariants();
        assert!(tree.is_empty());
        assert_eq!(tree.iter().next(), None);
        assert_eq!(tree.height, 0);
    }

    #[test]
    fn behaves_like_btreemap_when_keys_repeat() {
        for order in ORDERS {
            compare_with_btreemap(order, 60, 4_000, 1);
        }
    }

    #[test]
    fn behaves_like_btreemap_with_a_few_hundred_keys() {
        for order in ORDERS {
            compare_with_btreemap(order, 700, 6_000, 7);
        }
    }

    #[test]
    fn behaves_like_btreemap_when_keys_hardly_repeat() {
        for order in ORDERS {
            compare_with_btreemap(order, 1 << 40, 10_000, 251);
        }
    }

    #[test]
    fn an_order_below_three_is_refused() {
        for order in 0..MIN_ORDER {
            let error = BPTree::<i64, i64>::new(order).err();
            assert_eq!(error, Some(InvalidOrder(order)));
        }
        assert_eq!(
            InvalidOrder(2).to_string(),
            "a B+ tree needs an order of at least 3, not 2"
        );
        for order in [MIN_ORDER, usize::MAX] {
            let tree = filled(order, 0..100);
            tree.check_invariants();
            assert_eq!(keys(tree.iter()), Vec::from_iter(0..100));
        }
    }

    #[test]
    fn an_empty_tree_has_nothing_to_find() {
        let mut tree = tree::<i64>(4);
        assert_eq!(tree.len(), 0);
        assert!(tree.is_empty());
        assert_eq!(tree.get(&1), None);
        assert_eq!(tree.remove(&1), None);
        assert_eq!(tree.iter().next(), None);
        assert_eq!(tree.range(1..).next(), None);
        tree.check_invariants();
    }

    #[test]
    fn inserting_a_key_again_replaces_its_value() {
        for order in ORDERS {
            let mut tree = filled(order, 0..500);
            for key in 0..500 {
                assert_eq!(tree.insert(key, -key), Some(key * 10));
            }
            tree.check_invariants();
            assert_eq!(tree.len(), 500);
            assert!(tree.iter().all(|(key, value)| *value == -key));
        }
    }

    #[test]
    fn keys_in_order_fill_and_empty_the_tree_from_either_end() {
        for order in ORDERS {
            for (ascending, remove_ascending) in
                [(true, true), (true, false), (false, true), (false, false)]
            {
                let mut tree = match ascending {
                    true => filled(order, 0..600),
                    false => filled(order, (0..600).rev()),
                };
                tree.check_invariants();
                assert_eq!(keys(tree.iter()), Vec::from_iter(0..600));

                for step in 0..600 {
                    let key = if remove_ascending { step } else { 599 - step };
                    assert_eq!(tree.remove(&key), Some(key * 10));
                    tree.check_invariants();
                }
                assert!(tree.is_empty());
            }
        }
    }

    #[test]
    fn a_tree_of_each_order_splits_and_gets_taller() {
        for order in [3, 4, 5, 16] {
            let tree = filled(order, 0..5_000);
            assert!(tree.height > 1, "order {}: {}", order, tree.height);
            // The fewest entries a tree this tall can have.
            let mut fewest = 2 * tree.min_entries();
            for _ in 1..tree.height {
                fewest *= tree.min_children();
            }
            assert!(fewest <= 5_000, "order {}: {}", order, tree.height);
        }
    }

    #[test]
    fn range_bounds_fall_on_between_and_outside_the_keys() {
        use Bound::{Excluded, Included, Unbounded};
        for order in ORDERS {
            // 0, 10, ..., 990
            let tree = filled(order, (0..100).map(|key| key * 10));

            assert_eq!(keys(tree.range(20..50)), [20, 30, 40]);
            assert_eq!(keys(tree.range(20..=50)), [20, 30, 40, 50]);
            assert_eq!(keys(tree.range(15..35)), [20, 30]);
            assert_eq!(keys(tree.range(970..)), [970, 980, 990]);
            assert_eq!(keys(tree.range(..=10)), [0, 10]);
            assert_eq!(
                keys(tree.range((Excluded(20), Excluded(50)))),
                [30, 40],
                "order {}",
                order
            );
            for nothing in [
                (Excluded(990), Unbounded),
                (Unbounded, Excluded(0)),
                (Included(-5), Included(-1)),
                (Excluded(20), Excluded(20)),
                (Included(50), Included(20)),
                (Excluded(50), Excluded(20)),
            ] {
                assert_eq!(tree.range(nothing).next(), None, "{:?}", nothing);
            }
            assert_eq!(keys(tree.range((Excluded(50), Unbounded))).len(), 94);
            assert_eq!(keys(tree.range(..)).len(), 100);
        }
    }

    #[test]
    fn a_finished_range_stays_finished() {
        let tree = filled(4, 0..20);
        let mut range = tree.range(3..5);
        assert_eq!(range.by_ref().count(), 2);
        assert_eq!(range.next(), None);
        assert_eq!(range.next(), None);
    }

    #[test]
    fn keys_need_only_be_ordered() {
        let mut tree = BPTree::new(4).unwrap();
        let words = ["pera", "uva", "maçã", "figo", "kiwi", "caju", "amora"];
        for (position, word) in words.iter().enumerate() {
            tree.insert(word.to_string(), position);
        }
        tree.check_invariants();

        assert_eq!(tree.get(&"figo".to_string()), Some(&3));
        assert_eq!(tree.remove(&"pera".to_string()), Some(0));
        assert_eq!(
            format!("{:?}", tree),
            "{\"amora\": 6, \"caju\": 5, \"figo\": 3, \"kiwi\": 4, \"maçã\": 2, \"uva\": 1}"
        );
    }

    #[test]
    fn a_clone_is_independent() {
        let mut original = filled(4, 0..50);
        let copy = original.clone();
        for key in 0..50 {
            original.remove(&key);
        }
        original.insert(7, 0);

        copy.check_invariants();
        assert_eq!(keys(copy.iter()), Vec::from_iter(0..50));
        assert_eq!(copy.get(&7), Some(&70));
    }

    #[test]
    fn values_are_dropped_when_they_leave_the_tree() {
        let value = Rc::new(());
        let mut tree = tree(3);
        for key in 0..100 {
            tree.insert(key, Rc::clone(&value));
        }
        assert_eq!(Rc::strong_count(&value), 101);
        for key in 0..60 {
            tree.remove(&key);
        }
        assert_eq!(Rc::strong_count(&value), 41);
        tree.insert(80, Rc::new(()));
        assert_eq!(Rc::strong_count(&value), 40);
        drop(tree);
        assert_eq!(Rc::strong_count(&value), 1);
    }

    #[test]
    fn the_room_of_removed_nodes_is_used_again() {
        let mut tree = filled(4, 0..1_000);
        let nodes = (tree.leaves.nodes.len(), tree.branches.nodes.len());
        for _ in 0..5 {
            for key in 0..1_000 {
                tree.remove(&key);
            }
            for key in 0..1_000 {
                tree.insert(key, key);
            }
        }
        tree.check_invariants();
        assert_eq!(nodes, (tree.leaves.nodes.len(), tree.branches.nodes.len()));
    }

    #[test]
    fn a_large_tree_needs_little_stack() {
        let work = || {
            let mut tree = filled(3, 0..100_000);
            let copy = tree.clone();
            assert_eq!(tree.iter().count(), 100_000);
            for key in 0..99_000 {
                tree.remove(&key);
            }
            assert_eq!(tree.len(), 1_000);
            drop(copy);
        };
        std::thread::Builder::new()
            .stack_size(64 * 1024)
            .spawn(work)
            .unwrap()
            .join()
            .unwrap();
    }
}
