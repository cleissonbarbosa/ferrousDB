//! The map that a schema is kept in: by name, and by place.

use std::{borrow::Borrow, collections::HashMap, hash::Hash, ops::Index, sync::Arc};

use ferrous_storage::PageBuildHasher;

/// A map whose values stay where they are put, one after the other, until some
/// is taken out. Who asks for the same one many times, as each row of a load
/// does for its table, finds its place once and then goes straight to it.
///
/// The values are given in the order that they were put in, so that what goes
/// over them does the same thing each time.
///
/// A clone shares the values with the first one. One that is about to be
/// changed is copied then, and no other is.
#[derive(Debug)]
pub(crate) struct Places<K, T> {
    /// The key is shared by the copies of a value.
    entries: Vec<Arc<(Arc<K>, T)>>,
    places: Arc<HashMap<K, usize, PageBuildHasher>>,
}

impl<K, T> Clone for Places<K, T> {
    fn clone(&self) -> Self {
        Places {
            entries: self.entries.clone(),
            places: Arc::clone(&self.places),
        }
    }
}

impl<K, T> Default for Places<K, T> {
    fn default() -> Self {
        Places {
            entries: Vec::new(),
            places: Arc::default(),
        }
    }
}

impl<K: Hash + Eq + Clone, T: Clone> Places<K, T> {
    /// Where the value of `key` is, until a value is taken out.
    pub(crate) fn place<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> Option<usize>
    where
        K: Borrow<Q>,
    {
        self.places.get(key).copied()
    }

    pub(crate) fn at(&self, place: usize) -> Option<&T> {
        self.entries.get(place).map(|entry| &entry.1)
    }

    pub(crate) fn at_mut(&mut self, place: usize) -> Option<&mut T> {
        let entry = self.entries.get_mut(place)?;
        Some(&mut Arc::make_mut(entry).1)
    }

    pub(crate) fn get<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> Option<&T>
    where
        K: Borrow<Q>,
    {
        self.at(self.place(key)?)
    }

    pub(crate) fn get_mut<Q: Hash + Eq + ?Sized>(&mut self, key: &Q) -> Option<&mut T>
    where
        K: Borrow<Q>,
    {
        self.at_mut(self.place(key)?)
    }

    pub(crate) fn contains_key<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.places.contains_key(key)
    }

    /// Puts `value` after the others, or in the place of the one that `key`
    /// had, which is given back.
    pub(crate) fn insert(&mut self, key: K, value: T) -> Option<T> {
        if let Some(there) = self.get_mut(&key) {
            return Some(std::mem::replace(there, value));
        }
        Arc::make_mut(&mut self.places).insert(key.clone(), self.entries.len());
        self.entries.push(Arc::new((Arc::new(key), value)));
        None
    }

    /// Takes the value of `key` out. Those after it go one place back.
    pub(crate) fn remove<Q: Hash + Eq + ?Sized>(&mut self, key: &Q) -> Option<T>
    where
        K: Borrow<Q>,
    {
        let place = self.place(key)?;
        let entry = self.entries.remove(place);
        self.find_places();
        Some(Arc::unwrap_or_clone(entry).1)
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&K, &T) -> bool) {
        self.entries.retain(|entry| keep(&entry.0, &entry.1));
        self.find_places();
    }

    fn find_places(&mut self) {
        let keys = self.entries.iter().enumerate();
        self.places = Arc::new(keys.map(|(at, entry)| (K::clone(&entry.0), at)).collect());
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&K, &T)> + Clone {
        self.entries.iter().map(|entry| (&*entry.0, &entry.1))
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = &K> + Clone {
        self.entries.iter().map(|entry| &*entry.0)
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &T> + Clone {
        self.entries.iter().map(|entry| &entry.1)
    }

    /// The keys of those that `wanted` says.
    pub(crate) fn keys_of(&self, wanted: impl Fn(&T) -> bool) -> Vec<Arc<K>> {
        let those = self.entries.iter().filter(|entry| wanted(&entry.1));
        those.map(|entry| Arc::clone(&entry.0)).collect()
    }

    /// Those that `wanted` says, to change them. The others stay shared.
    pub(crate) fn those_mut(
        &mut self,
        wanted: impl Fn(&T) -> bool,
    ) -> impl Iterator<Item = &mut T> {
        let those = self
            .entries
            .iter_mut()
            .filter(move |entry| wanted(&entry.1));
        those.map(|entry| &mut Arc::make_mut(entry).1)
    }
}

impl<'a, K: Hash + Eq + Clone, T: Clone> IntoIterator for &'a Places<K, T> {
    type Item = (&'a K, &'a T);
    type IntoIter = std::vec::IntoIter<Self::Item>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter().collect::<Vec<_>>().into_iter()
    }
}

impl<K, Q, T> Index<&Q> for Places<K, T>
where
    K: Hash + Eq + Clone + Borrow<Q>,
    Q: Hash + Eq + ?Sized,
    T: Clone,
{
    type Output = T;

    fn index(&self, key: &Q) -> &T {
        self.get(key).expect("no value has this key")
    }
}

/// The same keys with the same values, wherever each is.
impl<K: Hash + Eq + Clone, T: Clone + PartialEq> PartialEq for Places<K, T> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len()
            && self
                .iter()
                .all(|(key, value)| other.get(key) == Some(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(keys: &[&str]) -> Places<String, usize> {
        let mut places = Places::default();
        for (at, key) in keys.iter().enumerate() {
            assert_eq!(places.insert(key.to_string(), at), None);
        }
        places
    }

    /// Every key leads to its value, however it is asked for.
    fn check(places: &Places<String, usize>, wanted: &[(&str, usize)]) {
        let found: Vec<_> = places.iter().map(|(key, at)| (key.as_str(), *at)).collect();
        assert_eq!(found, wanted);
        assert_eq!(places.len(), wanted.len());
        for &(key, value) in wanted {
            assert!(places.contains_key(key));
            assert_eq!(places.get(key), Some(&value));
            assert_eq!(places.at(places.place(key).unwrap()), Some(&value));
        }
    }

    #[test]
    fn values_are_in_the_order_they_were_put_in() {
        let mut places = of(&["c", "a", "b", "d"]);
        check(&places, &[("c", 0), ("a", 1), ("b", 2), ("d", 3)]);
        // Another value of a key goes where the first one was.
        assert_eq!(places.insert("a".to_string(), 9), Some(1));
        check(&places, &[("c", 0), ("a", 9), ("b", 2), ("d", 3)]);
        assert_eq!(places.remove("a"), Some(9));
        assert_eq!(places.remove("a"), None);
        check(&places, &[("c", 0), ("b", 2), ("d", 3)]);
        places.insert("a".to_string(), 4);
        places.retain(|key, value| key != "b" && *value < 9);
        check(&places, &[("c", 0), ("d", 3), ("a", 4)]);
        assert_eq!(places.at(3), None);
    }

    /// Whatever is done to a clone, the first one stays as it was.
    #[test]
    fn a_clone_is_changed_alone() {
        let first = of(&["a", "b", "c"]);
        let as_it_was = [("a", 0), ("b", 1), ("c", 2)];
        let shared = |other: &Places<String, usize>| {
            let same = |(one, two): (&Arc<_>, &Arc<_>)| Arc::ptr_eq(one, two);
            let both = first.entries.iter().zip(&other.entries);
            both.map(same).collect::<Vec<bool>>()
        };
        let mut other = first.clone();
        assert_eq!(shared(&other), [true; 3]);

        *other.get_mut("b").unwrap() = 7;
        assert_eq!(shared(&other), [true, false, true]);
        for value in other.those_mut(|&value| value == 2) {
            *value = 8;
        }
        assert_eq!(shared(&other), [true, false, false]);
        check(&other, &[("a", 0), ("b", 7), ("c", 8)]);
        check(&first, &as_it_was);

        assert_eq!(other.remove("a"), Some(0));
        other.insert("d".to_string(), 3);
        check(&other, &[("b", 7), ("c", 8), ("d", 3)]);
        other.retain(|key, _| key == "d");
        check(&other, &[("d", 3)]);
        check(&first, &as_it_was);
    }

    #[test]
    fn they_are_equal_whatever_the_order() {
        let one = of(&["a", "b"]);
        let mut two = Places::default();
        two.insert("b".to_string(), 1);
        assert!(one != two);
        two.insert("a".to_string(), 0);
        assert!(one == two);
        two.insert("a".to_string(), 7);
        assert!(one != two);
    }
}
