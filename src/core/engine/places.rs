//! The map that a schema is kept in: by name, and by place.

use std::{borrow::Borrow, collections::HashMap, hash::Hash, ops::Index};

use ferrous_storage::PageBuildHasher;

/// A map whose values stay where they are put, one after the other, until some
/// is taken out. Who asks for the same one many times, as each row of a load
/// does for its table, finds its place once and then goes straight to it.
///
/// The values are given in the order that they were put in, so that what goes
/// over them does the same thing each time.
#[derive(Debug, Clone)]
pub(crate) struct Places<K, T> {
    entries: Vec<(K, T)>,
    places: HashMap<K, usize, PageBuildHasher>,
}

impl<K, T> Default for Places<K, T> {
    fn default() -> Self {
        Places {
            entries: Vec::new(),
            places: HashMap::default(),
        }
    }
}

impl<K: Hash + Eq + Clone, T> Places<K, T> {
    /// Where the value of `key` is, until a value is taken out.
    pub(crate) fn place<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> Option<usize>
    where
        K: Borrow<Q>,
    {
        self.places.get(key).copied()
    }

    pub(crate) fn at(&self, place: usize) -> Option<&T> {
        self.entries.get(place).map(|(_, value)| value)
    }

    pub(crate) fn at_mut(&mut self, place: usize) -> Option<&mut T> {
        self.entries.get_mut(place).map(|(_, value)| value)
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
        self.places.insert(key.clone(), self.entries.len());
        self.entries.push((key, value));
        None
    }

    /// Takes the value of `key` out. Those after it go one place back.
    pub(crate) fn remove<Q: Hash + Eq + ?Sized>(&mut self, key: &Q) -> Option<T>
    where
        K: Borrow<Q>,
    {
        let place = self.places.remove(key)?;
        let (_, value) = self.entries.remove(place);
        self.find_places();
        Some(value)
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&K, &mut T) -> bool) {
        self.entries.retain_mut(|(key, value)| keep(key, value));
        self.find_places();
    }

    fn find_places(&mut self) {
        let keys = self.entries.iter().enumerate();
        self.places = keys.map(|(at, (key, _))| (key.clone(), at)).collect();
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&K, &T)> + Clone {
        self.entries.iter().map(|(key, value)| (key, value))
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = &K> + Clone {
        self.entries.iter().map(|(key, _)| key)
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &T> + Clone {
        self.entries.iter().map(|(_, value)| value)
    }

    pub(crate) fn values_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.entries.iter_mut().map(|(_, value)| value)
    }
}

impl<K: Hash + Eq + Clone + Borrow<Q>, Q: Hash + Eq + ?Sized, T> Index<&Q> for Places<K, T> {
    type Output = T;

    fn index(&self, key: &Q) -> &T {
        self.get(key).expect("no value has this key")
    }
}

/// The same keys with the same values, wherever each is.
impl<K: Hash + Eq + Clone, T: PartialEq> PartialEq for Places<K, T> {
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
        places.retain(|key, value| {
            *value += 1;
            key != "b"
        });
        check(&places, &[("c", 1), ("d", 4), ("a", 5)]);
        assert_eq!(places.at(3), None);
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
