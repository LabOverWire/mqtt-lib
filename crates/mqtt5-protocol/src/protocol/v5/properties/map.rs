use super::{PropertyId, PropertyValue};
use crate::prelude::{HashMap, Vec};
use core::fmt;

#[cfg(not(feature = "std"))]
use portable_atomic_util::Arc;
#[cfg(feature = "std")]
use std::sync::Arc;

type Entries = HashMap<PropertyId, Vec<PropertyValue>>;

#[derive(Clone, Default)]
pub(crate) struct PropertyMap {
    shared: Option<Arc<Entries>>,
}

impl PropertyMap {
    pub(crate) fn get(&self, id: PropertyId) -> Option<&Vec<PropertyValue>> {
        self.shared.as_ref()?.get(&id)
    }

    pub(crate) fn contains_key(&self, id: PropertyId) -> bool {
        self.shared
            .as_ref()
            .is_some_and(|entries| entries.contains_key(&id))
    }

    pub(crate) fn len(&self) -> usize {
        self.shared.as_ref().map_or(0, |entries| entries.len())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&PropertyId, &Vec<PropertyValue>)> + '_ {
        self.shared.iter().flat_map(|entries| entries.iter())
    }

    pub(crate) fn values_mut(&mut self, id: PropertyId) -> &mut Vec<PropertyValue> {
        Arc::make_mut(self.shared.get_or_insert_with(Arc::default))
            .entry(id)
            .or_default()
    }

    pub(crate) fn get_mut(&mut self, id: PropertyId) -> Option<&mut Vec<PropertyValue>> {
        if !self.contains_key(id) {
            return None;
        }
        Arc::make_mut(self.shared.as_mut()?).get_mut(&id)
    }

    pub(crate) fn remove(&mut self, id: PropertyId) -> Option<Vec<PropertyValue>> {
        if !self.contains_key(id) {
            return None;
        }
        Arc::make_mut(self.shared.as_mut()?).remove(&id)
    }
}

impl PartialEq for PropertyMap {
    fn eq(&self, other: &Self) -> bool {
        match (self.shared.as_deref(), other.shared.as_deref()) {
            (Some(left), Some(right)) => left == right,
            (Some(entries), None) | (None, Some(entries)) => entries.is_empty(),
            (None, None) => true,
        }
    }
}

impl Eq for PropertyMap {}

impl fmt::Debug for PropertyMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}
