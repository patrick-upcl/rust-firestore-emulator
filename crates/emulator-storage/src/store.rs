use std::{collections::BTreeMap, ops::Bound};

use time::OffsetDateTime;

use crate::object::Object;

/// Every bucket by name, and every object in it by name. A bucket exists while it has objects.
#[derive(Debug, Default)]
pub(crate) struct Store {
    buckets: BTreeMap<String, BTreeMap<String, Object>>,
    last_generation: i64,
}

/// One page of a listing.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Page {
    pub(crate) prefixes: Vec<String>,
    pub(crate) items:    Vec<String>,
    /// The first name of the next page.
    pub(crate) next:     Option<String>,
}

impl Store {
    pub(crate) fn get(&self, bucket: &str, name: &str) -> Option<&Object> {
        self.buckets.get(bucket)?.get(name)
    }

    pub(crate) fn get_mut(&mut self, bucket: &str, name: &str) -> Option<&mut Object> {
        self.buckets.get_mut(bucket)?.get_mut(name)
    }

    pub(crate) fn insert(&mut self, object: Object) {
        self.buckets
            .entry(object.bucket.clone())
            .or_default()
            .insert(object.name.clone(), object);
    }

    pub(crate) fn remove(&mut self, bucket: &str, name: &str) -> Option<Object> {
        let objects = self.buckets.get_mut(bucket)?;
        let removed = objects.remove(name);
        if objects.is_empty() {
            self.buckets.remove(bucket);
        }
        removed
    }

    /// Generations look like microseconds since 1970, and never repeat.
    pub(crate) fn next_generation(&mut self, now: OffsetDateTime) -> i64 {
        let now = i64::try_from(now.unix_timestamp_nanos() / 1000).unwrap_or(0);
        self.last_generation = now.max(self.last_generation + 1);
        self.last_generation
    }

    pub(crate) fn clear(&mut self) {
        self.buckets.clear();
    }

    /// Lists the names that start with `prefix`, from the name `start` on. Names with `delimiter`
    /// after the prefix are folded into one entry of `prefixes`.
    pub(crate) fn list(
        &self,
        bucket: &str,
        prefix: &str,
        delimiter: Option<&str>,
        start: &str,
        max: usize,
    ) -> Page {
        let mut page = Page::default();
        let Some(objects) = self.buckets.get(bucket) else {
            return page;
        };
        let from = Bound::Included(start.max(prefix));
        let names = objects.range::<str, _>((from, Bound::Unbounded));
        for name in names.map(|(name, _)| name) {
            let Some(rest) = name.strip_prefix(prefix) else {
                break;
            };
            let folded = delimiter
                .and_then(|d| rest.find(d).map(|at| prefix.len() + at + d.len()))
                .map(|end| &name[..end]);
            if folded.is_some() && page.prefixes.last().map(String::as_str) == folded {
                continue;
            }
            if page.prefixes.len() + page.items.len() == max {
                page.next = Some(name.clone());
                break;
            }
            match folded {
                Some(folded) => page.prefixes.push(folded.to_owned()),
                None => page.items.push(name.clone()),
            }
        }
        page
    }
}
