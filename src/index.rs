//! The label index: series identities and an inverted index from label pairs to series.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use regex::{Regex, RegexBuilder};

use crate::error::{Error, Result};
use crate::model::{Labels, NAME_LABEL};

/// Identifies a series for the life of the process.
pub type SeriesId = u32;

/// Longest regular expression accepted in a matcher.
pub const MAX_REGEX_LEN: usize = 1024;

/// How a matcher compares a label value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchOp {
    /// `=`
    Eq,
    /// `!=`
    Ne,
    /// `=~`, anchored at both ends
    Re,
    /// `!~`, anchored at both ends
    Nre,
}

/// One `name op "value"` condition of a selector.
#[derive(Debug, Clone)]
pub struct Matcher {
    /// Label name.
    pub name: String,
    /// Comparison.
    pub op: MatchOp,
    /// Literal or pattern.
    pub value: String,
    re: Option<Regex>,
}

impl Matcher {
    /// Builds a matcher, compiling the pattern for the regex operators. The regex engine runs
    /// in linear time and its compiled size is bounded.
    pub fn new(name: &str, op: MatchOp, value: &str) -> Result<Self> {
        let re = if matches!(op, MatchOp::Re | MatchOp::Nre) {
            if value.len() > MAX_REGEX_LEN {
                return Err(Error::limit("regular expression is too long"));
            }
            let re = RegexBuilder::new(&format!("^(?:{value})$"))
                .size_limit(1 << 20)
                .dfa_size_limit(1 << 20)
                .nest_limit(64)
                .build()
                .map_err(|e| Error::query(format!("bad regular expression: {e}")))?;
            Some(re)
        } else {
            None
        };
        Ok(Self {
            name: name.to_owned(),
            op,
            value: value.to_owned(),
            re,
        })
    }

    /// Convenience for `name="value"`.
    pub fn eq(name: &str, value: &str) -> Self {
        Self {
            name: name.to_owned(),
            op: MatchOp::Eq,
            value: value.to_owned(),
            re: None,
        }
    }

    /// Tests a label value; a missing label is the empty string.
    pub fn matches(&self, v: &str) -> bool {
        match (self.op, &self.re) {
            (MatchOp::Eq, _) => v == self.value,
            (MatchOp::Ne, _) => v != self.value,
            (MatchOp::Re, Some(re)) => re.is_match(v),
            (MatchOp::Nre, Some(re)) => !re.is_match(v),
            _ => false,
        }
    }

    fn matches_empty(&self) -> bool {
        self.matches("")
    }
}

/// Series identities plus postings lists.
#[derive(Debug, Default)]
pub struct Index {
    by_labels: HashMap<Labels, SeriesId>,
    series: Vec<Option<Labels>>,
    postings: HashMap<Arc<str>, BTreeMap<Arc<str>, Vec<SeriesId>>>,
    strings: HashSet<Arc<str>>,
    live: usize,
}

impl Index {
    /// An empty index.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of live series.
    pub fn len(&self) -> usize {
        self.live
    }

    /// True when no series exist.
    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    /// Finds a series by its exact label set.
    pub fn get(&self, labels: &Labels) -> Option<SeriesId> {
        self.by_labels.get(labels).copied()
    }

    /// The labels of a series.
    pub fn labels(&self, id: SeriesId) -> Option<&Labels> {
        self.series.get(id as usize).and_then(Option::as_ref)
    }

    /// Adds a series, or returns the existing id. The caller enforces the series limit.
    pub fn insert(&mut self, labels: &Labels) -> SeriesId {
        if let Some(id) = self.by_labels.get(labels) {
            return *id;
        }
        let strings = &mut self.strings;
        let labels = labels.map_strings(|s| match strings.get(s) {
            Some(shared) => shared.clone(),
            None => {
                strings.insert(s.clone());
                s.clone()
            }
        });
        let id = self.series.len() as SeriesId;
        for (k, v) in labels.iter() {
            let (Some(k), Some(v)) = (self.strings.get(k), self.strings.get(v)) else {
                continue;
            };
            self.postings
                .entry(k.clone())
                .or_default()
                .entry(v.clone())
                .or_default()
                .push(id);
        }
        self.by_labels.insert(labels.clone(), id);
        self.series.push(Some(labels));
        self.live += 1;
        id
    }

    /// Forgets a series. Its id is never reused.
    pub fn remove(&mut self, id: SeriesId) {
        let Some(labels) = self.series.get_mut(id as usize).and_then(Option::take) else {
            return;
        };
        self.by_labels.remove(&labels);
        for (k, v) in labels.iter() {
            if let Some(values) = self.postings.get_mut(k) {
                if let Some(list) = values.get_mut(v) {
                    if let Ok(pos) = list.binary_search(&id) {
                        list.remove(pos);
                    }
                    if list.is_empty() {
                        values.remove(v);
                    }
                }
                if values.is_empty() {
                    self.postings.remove(k);
                }
            }
        }
        self.live -= 1;
        if self.live == 0 {
            self.strings.clear();
        }
    }

    /// Ids of every series satisfying all matchers, in ascending order.
    ///
    /// At least one matcher must reject the empty string, as in Prometheus, so that a selector
    /// cannot silently mean "everything".
    pub fn select(&self, matchers: &[Matcher]) -> Result<Vec<SeriesId>> {
        let mut lists: Vec<Vec<SeriesId>> = Vec::new();
        for m in matchers.iter().filter(|m| !m.matches_empty()) {
            let Some(values) = self.postings.get(m.name.as_str()) else {
                return Ok(Vec::new());
            };
            match m.op {
                MatchOp::Eq => match values.get(m.value.as_str()) {
                    Some(list) => lists.push(list.clone()),
                    None => return Ok(Vec::new()),
                },
                _ => {
                    let mut merged: Vec<SeriesId> = values
                        .iter()
                        .filter(|(v, _)| m.matches(v))
                        .flat_map(|(_, l)| l.iter().copied())
                        .collect();
                    merged.sort_unstable();
                    lists.push(merged);
                }
            }
        }
        if lists.is_empty() {
            return Err(Error::query(
                "a selector needs at least one matcher that rejects the empty string",
            ));
        }
        lists.sort_by_key(Vec::len);
        let mut iter = lists.into_iter();
        let mut acc = iter.next().unwrap_or_default();
        for next in iter {
            acc = intersect(&acc, &next);
            if acc.is_empty() {
                break;
            }
        }
        acc.retain(|id| {
            self.labels(*id).is_some_and(|l| {
                matchers
                    .iter()
                    .all(|m| m.matches(l.get(&m.name).unwrap_or("")))
            })
        });
        Ok(acc)
    }

    /// Drops interned strings that no series uses any more. Call after a batch of removals.
    pub fn gc_strings(&mut self) {
        self.strings.retain(|s| Arc::strong_count(s) > 1);
    }

    /// Every distinct value of a label, sorted.
    pub fn label_values(&self, name: &str) -> Vec<String> {
        self.postings
            .get(name)
            .map(|m| m.keys().map(|k| k.to_string()).collect())
            .unwrap_or_default()
    }

    /// Every series id that is live.
    pub fn ids(&self) -> impl Iterator<Item = SeriesId> + '_ {
        self.series
            .iter()
            .enumerate()
            .filter(|(_, l)| l.is_some())
            .map(|(i, _)| i as SeriesId)
    }

    /// Distinct metric names.
    pub fn metric_names(&self) -> Vec<String> {
        self.label_values(NAME_LABEL)
    }
}

fn intersect(a: &[SeriesId], b: &[SeriesId]) -> Vec<SeriesId> {
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::with_capacity(a.len().min(b.len()));
    while let (Some(x), Some(y)) = (a.get(i), b.get(j)) {
        match x.cmp(y) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                out.push(*x);
                i += 1;
                j += 1;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn l(pairs: &[(&str, &str)]) -> Labels {
        Labels::from_pairs(pairs.iter().copied())
    }

    fn fixture() -> (Index, Vec<SeriesId>) {
        let mut ix = Index::new();
        let ids = vec![
            ix.insert(&l(&[("__name__", "req"), ("code", "200"), ("route", "/a")])),
            ix.insert(&l(&[("__name__", "req"), ("code", "500"), ("route", "/a")])),
            ix.insert(&l(&[("__name__", "req"), ("code", "200"), ("route", "/b")])),
            ix.insert(&l(&[("__name__", "up")])),
        ];
        (ix, ids)
    }

    #[test]
    fn selects_by_equality_regex_and_negation() {
        let (ix, ids) = fixture();
        let sel = |ms: Vec<Matcher>| ix.select(&ms).unwrap();
        assert_eq!(sel(vec![Matcher::eq("__name__", "req")]), ids[0..3]);
        assert_eq!(
            sel(vec![
                Matcher::eq("__name__", "req"),
                Matcher::eq("code", "200")
            ]),
            [ids[0], ids[2]]
        );
        let re = Matcher::new("code", MatchOp::Re, "5..").unwrap();
        assert_eq!(sel(vec![Matcher::eq("__name__", "req"), re]), [ids[1]]);
        let ne = Matcher::new("route", MatchOp::Ne, "/a").unwrap();
        assert_eq!(sel(vec![Matcher::eq("__name__", "req"), ne]), [ids[2]]);
        // A series without the label matches `!=` and `=""`.
        let ne = Matcher::new("route", MatchOp::Ne, "/a").unwrap();
        assert_eq!(
            sel(vec![
                ne,
                Matcher::new("__name__", MatchOp::Re, "up|req").unwrap()
            ]),
            [ids[2], ids[3]]
        );
        let empty = Matcher::eq("route", "");
        assert_eq!(
            sel(vec![
                Matcher::new("__name__", MatchOp::Re, ".+").unwrap(),
                empty
            ]),
            [ids[3]]
        );
    }

    #[test]
    fn regexes_are_anchored() {
        let (ix, _) = fixture();
        let m = Matcher::new("__name__", MatchOp::Re, "re").unwrap();
        assert!(ix.select(&[m]).unwrap().is_empty());
    }

    #[test]
    fn a_selector_must_reject_the_empty_string() {
        let (ix, _) = fixture();
        assert!(
            ix.select(&[Matcher::new("code", MatchOp::Ne, "x").unwrap()])
                .is_err()
        );
        assert!(ix.select(&[]).is_err());
    }

    #[test]
    fn remove_cleans_the_postings() {
        let (mut ix, ids) = fixture();
        ix.remove(ids[1]);
        assert_eq!(ix.len(), 3);
        let m = Matcher::new("code", MatchOp::Re, "5.*").unwrap();
        assert!(ix.select(&[m]).unwrap().is_empty());
        assert!(!ix.label_values("code").contains(&"500".to_owned()));
    }

    #[test]
    fn insert_is_idempotent() {
        let (mut ix, ids) = fixture();
        assert_eq!(ix.insert(&l(&[("__name__", "up")])), ids[3]);
        assert_eq!(ix.len(), 4);
    }

    #[test]
    fn hostile_patterns_are_bounded() {
        assert!(Matcher::new("a", MatchOp::Re, "(").is_err());
        assert!(Matcher::new("a", MatchOp::Re, &"a".repeat(2000)).is_err());
        assert!(Matcher::new("a", MatchOp::Re, "(((a{100}){100}){100}){100}").is_err());
    }
}
