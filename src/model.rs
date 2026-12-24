//! Labels, samples and the limits that bound them.

use std::fmt;
use std::sync::Arc;

use crate::error::{Error, Result};

/// Milliseconds since the Unix epoch.
pub type Ts = i64;

/// The label that carries the metric name.
pub const NAME_LABEL: &str = "__name__";

/// One observation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    /// Time of the observation.
    pub t: Ts,
    /// Value of the observation.
    pub v: f64,
}

/// Bounds on what the database accepts. They exist so that hostile or broken input cannot
/// exhaust memory.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Most distinct series held at once.
    pub max_series: usize,
    /// Most labels on one series, the metric name included.
    pub max_labels: usize,
    /// Longest label name in bytes.
    pub max_label_name: usize,
    /// Longest label value in bytes.
    pub max_label_value: usize,
    /// Most samples in one ingest batch.
    pub max_batch: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_series: 500_000,
            max_labels: 32,
            max_label_name: 128,
            max_label_value: 1024,
            max_batch: 1_000_000,
        }
    }
}

/// A sorted set of label pairs. The metric name is stored under [`NAME_LABEL`].
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Labels(Box<[(Arc<str>, Arc<str>)]>);

impl Labels {
    /// Builds a label set without validating it. Later duplicates replace earlier ones.
    /// Used for labels that were derived inside the engine.
    pub fn from_pairs<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let mut v: Vec<(Arc<str>, Arc<str>)> = pairs
            .into_iter()
            .map(|(k, v)| (Arc::from(k.as_ref()), Arc::from(v.as_ref())))
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        // Keep the last of equal names: reverse, dedup (keeps first), reverse back.
        v.reverse();
        v.dedup_by(|a, b| a.0 == b.0);
        v.reverse();
        Self(v.into_boxed_slice())
    }

    /// Builds a label set from external input, enforcing the limits and the naming rules.
    pub fn validated<I, K, V>(pairs: I, limits: &Limits) -> Result<Self>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let mut v: Vec<(Arc<str>, Arc<str>)> = Vec::new();
        for (k, val) in pairs {
            let (k, val) = (k.as_ref(), val.as_ref());
            if v.len() >= limits.max_labels {
                return Err(Error::limit(format!(
                    "more than {} labels",
                    limits.max_labels
                )));
            }
            if k.len() > limits.max_label_name {
                return Err(Error::limit(format!(
                    "label name longer than {} bytes",
                    limits.max_label_name
                )));
            }
            if val.len() > limits.max_label_value {
                return Err(Error::limit(format!(
                    "value of label {k:?} is longer than {} bytes",
                    limits.max_label_value
                )));
            }
            let ok = if k == NAME_LABEL {
                valid_metric_name(val)
            } else {
                valid_label_name(k)
            };
            if !ok {
                return Err(Error::invalid(format!("bad label {k:?}={val:?}")));
            }
            v.push((Arc::from(k), Arc::from(val)));
        }
        v.sort_by(|a, b| a.0.cmp(&b.0));
        if v.windows(2).any(|w| matches!(w, [a, b] if a.0 == b.0)) {
            return Err(Error::invalid("duplicate label name"));
        }
        Ok(Self(v.into_boxed_slice()))
    }

    /// The value of label `name`.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .binary_search_by(|(k, _)| (**k).cmp(name))
            .ok()
            .and_then(|i| self.0.get(i))
            .map(|(_, v)| &**v)
    }

    /// The metric name, or the empty string.
    pub fn metric_name(&self) -> &str {
        self.get(NAME_LABEL).unwrap_or("")
    }

    /// Iterates over `(name, value)` in name order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (&**k, &**v))
    }

    /// Number of labels.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// True when there are no labels.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Keeps only the named labels.
    pub fn only(&self, names: &[String]) -> Self {
        Self(
            self.0
                .iter()
                .filter(|(k, _)| names.iter().any(|n| n == &**k))
                .cloned()
                .collect(),
        )
    }

    /// Drops one label.
    pub fn without(&self, name: &str) -> Self {
        Self(
            self.0
                .iter()
                .filter(|(k, _)| &**k != name)
                .cloned()
                .collect(),
        )
    }

    /// Replaces the strings with shared copies from `intern`.
    pub(crate) fn map_strings(&self, mut intern: impl FnMut(&Arc<str>) -> Arc<str>) -> Self {
        Self(self.0.iter().map(|(k, v)| (intern(k), intern(v))).collect())
    }

    /// Approximate heap bytes owned by this set, ignoring strings shared elsewhere.
    pub fn heap_bytes(&self) -> usize {
        self.0.len() * std::mem::size_of::<(Arc<str>, Arc<str>)>()
    }
}

impl fmt::Display for Labels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.metric_name())?;
        let mut first = true;
        for (k, v) in self.iter().filter(|(k, _)| *k != NAME_LABEL) {
            f.write_str(if first { "{" } else { ", " })?;
            first = false;
            write!(f, "{k}={v:?}")?;
        }
        if !first {
            f.write_str("}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Labels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self}")
    }
}

/// `[a-zA-Z_:][a-zA-Z0-9_:]*`
pub fn valid_metric_name(s: &str) -> bool {
    let mut it = s.bytes();
    matches!(it.next(), Some(b) if b.is_ascii_alphabetic() || b == b'_' || b == b':')
        && it.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b':')
}

/// `[a-zA-Z_][a-zA-Z0-9_]*`
pub fn valid_label_name(s: &str) -> bool {
    let mut it = s.bytes();
    matches!(it.next(), Some(b) if b.is_ascii_alphabetic() || b == b'_')
        && it.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_sorted_and_validated() {
        let l = Labels::validated(
            [("b", "2"), ("__name__", "up"), ("a", "1")],
            &Limits::default(),
        )
        .unwrap();
        assert_eq!(l.to_string(), r#"up{a="1", b="2"}"#);
        assert_eq!(l.get("b"), Some("2"));
        assert!(Labels::validated([("a", "1"), ("a", "2")], &Limits::default()).is_err());
        assert!(Labels::validated([("0bad", "1")], &Limits::default()).is_err());
        assert!(Labels::validated([("__name__", "9up")], &Limits::default()).is_err());
    }

    #[test]
    fn limits_are_enforced() {
        let lim = Limits {
            max_labels: 2,
            max_label_name: 3,
            max_label_value: 4,
            ..Limits::default()
        };
        assert!(Labels::validated([("a", "1"), ("b", "2"), ("c", "3")], &lim).is_err());
        assert!(Labels::validated([("long", "1")], &lim).is_err());
        assert!(Labels::validated([("a", "12345")], &lim).is_err());
        assert!(Labels::validated([("a", "1234")], &lim).is_ok());
    }

    #[test]
    fn from_pairs_keeps_the_last_duplicate() {
        let l = Labels::from_pairs([("a", "1"), ("a", "2")]);
        assert_eq!(l.get("a"), Some("2"));
        assert_eq!(l.len(), 1);
    }
}
