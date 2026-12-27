//! The Java object references one Java Access Bridge connection holds.
//!
//! The bridge counts references per JVM, so releasing one twice can take away
//! a reference that another connection to the same JVM still uses. The root is
//! therefore kept apart from the elements of a capture: a new capture releases
//! the elements only, and the root is released once, with the connection.
//!
//! No Windows types here, so this is tested on every platform.

use std::collections::HashMap;

/// The handle of the root element, in every capture.
pub(super) const ROOT_ID: u64 = 1;

pub(super) struct JavaRefs<R> {
    root: Option<R>,
    /// By handle. Never holds the root.
    elements: HashMap<u64, R>,
    next_id: u64,
}

impl<R: Copy> JavaRefs<R> {
    pub(super) fn new(root: R) -> Self {
        Self {
            root: Some(root),
            elements: HashMap::new(),
            next_id: ROOT_ID + 1,
        }
    }

    pub(super) fn root(&self) -> Option<R> {
        self.root
    }

    /// Keep an element of the current capture and return its handle.
    pub(super) fn add_element(&mut self, element: R) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.elements.insert(id, element);
        id
    }

    pub(super) fn get(&self, id: u64) -> Option<R> {
        if id == ROOT_ID {
            return self.root;
        }
        self.elements.get(&id).copied()
    }

    /// Take out what a new capture replaces, for the caller to release.
    pub(super) fn take_elements(&mut self) -> Vec<R> {
        self.next_id = ROOT_ID + 1;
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
            assert_ne!(button, ROOT_ID);
            assert_eq!(refs.get(button), Some("button"));
            assert_eq!(refs.get(ROOT_ID), Some("root"));

            assert_eq!(refs.take_elements(), ["button"]);
            assert_eq!(refs.get(button), None);
            assert_eq!(refs.root(), Some("root"));
        }

        refs.add_element("button");
        assert_eq!(refs.take_all(), ["button", "root"]);
        assert!(refs.take_all().is_empty());
        assert_eq!(refs.get(ROOT_ID), None);
    }
}
