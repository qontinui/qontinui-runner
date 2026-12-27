//! The Java object references one Java Access Bridge connection holds.
//!
//! The bridge counts references per JVM, so releasing one twice can take away
//! a reference that another connection to the same JVM still uses. The root is
//! therefore kept apart from the elements of a capture: a new capture releases
//! the elements only, and the root is released once, with the connection.
//!
//! No Windows types here, so this is tested on every platform.

use std::collections::HashMap;

use super::next_handle;

pub(super) struct JavaRefs<R> {
    root: Option<R>,
    /// The handle of the root, in every capture.
    root_id: u64,
    /// By handle. Never holds the root.
    elements: HashMap<u64, R>,
}

impl<R: Copy> JavaRefs<R> {
    pub(super) fn new(root: R) -> Self {
        Self {
            root: Some(root),
            root_id: next_handle(),
            elements: HashMap::new(),
        }
    }

    pub(super) fn root(&self) -> Option<R> {
        self.root
    }

    pub(super) fn root_id(&self) -> u64 {
        self.root_id
    }

    /// Keep an element of the current capture and return its handle.
    pub(super) fn add_element(&mut self, element: R) -> u64 {
        let id = next_handle();
        self.elements.insert(id, element);
        id
    }

    pub(super) fn get(&self, id: u64) -> Option<R> {
        if id == self.root_id {
            return self.root;
        }
        self.elements.get(&id).copied()
    }

    /// Take out what a new capture replaces, for the caller to release.
    pub(super) fn take_elements(&mut self) -> Vec<R> {
        self.elements.drain().map(|(_, element)| element).collect()
    }

    /// Take out everything, for the caller to release.
    pub(super) fn take_all(&mut self) -> Vec<R> {
        let mut all = self.take_elements();
        all.extend(self.root.take());
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_root_is_released_once_and_only_with_the_connection() {
        let mut refs = JavaRefs::new("root");
        for _ in 0..2 {
            assert!(refs.take_elements().is_empty());
            let button = refs.add_element("button");
            assert_ne!(button, refs.root_id());
            assert_eq!(refs.get(button), Some("button"));
            assert_eq!(refs.get(refs.root_id()), Some("root"));

            assert_eq!(refs.take_elements(), ["button"]);
            assert_eq!(refs.get(button), None);
            assert_eq!(refs.root(), Some("root"));
        }

        refs.add_element("button");
        assert_eq!(refs.take_all(), ["button", "root"]);
        assert!(refs.take_all().is_empty());
        assert_eq!(refs.get(refs.root_id()), None);
    }
    #[test]
    fn a_handle_of_an_earlier_capture_or_connection_finds_nothing() {
        let mut refs = JavaRefs::new("root");
        let cancel = refs.add_element("cancel");
        refs.take_elements();
        for _ in 0..10 {
            assert_ne!(refs.add_element("delete"), cancel);
        }
        assert_eq!(refs.get(cancel), None);

        let mut next = JavaRefs::new("next root");
        next.add_element("delete");
        assert_eq!(next.get(cancel), None);
        assert_eq!(next.get(refs.root_id()), None);
    }
}
