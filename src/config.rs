//! The configuration file.

use std::path::Path;
use std::time::Duration;

use serde::Deserialize;

use crate::db::{Options, QueryLimits};
use crate::error::{Error, Result};
use crate::model::Limits;
use crate::music::Signals;
use crate::query::parse_duration;
use crate::wal::SyncMode;

/// Largest configuration file read.
const MAX_CONFIG_BYTES: u64 = 1 << 20;

/// Everything `cepheid serve` needs to know.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// Listening address and access rules.
    pub server: ServerSection,
    /// Storage settings.
    pub storage: StorageSection,
    /// Targets to scrape.
    pub scrape: Vec<ScrapeSection>,
    /// Queries that drive the music.
    pub music: MusicSection,
}

/// `[server]`
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ServerSection {
    /// Address to listen on.
    pub listen: String,
    /// Extra `Host` header values to accept, for use behind a proxy.
    pub allowed_hosts: Vec<String>,
    /// Largest push body in bytes.
    pub max_body_bytes: usize,
}

impl Default for ServerSection {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:41700".into(),
            allowed_hosts: Vec::new(),
            max_body_bytes: 8 << 20,
        }
    }
}

/// `[storage]`
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct StorageSection {
    /// Data directory.
    pub dir: String,
    /// How long to keep data, such as `15d`.
    pub retention: String,
    /// How much time the head holds before it becomes a block.
    pub block_span: String,
    /// `always` fsyncs every append; `never` leaves it to the system.
    pub sync: String,
    /// Most series.
    pub max_series: usize,
    /// Most labels per series.
    pub max_labels: usize,
    /// Longest label value in bytes.
    pub max_label_value: usize,
}

impl Default for StorageSection {
    fn default() -> Self {
        let l = Limits::default();
        Self {
            dir: "data".into(),
            retention: "15d".into(),
            block_span: "2h".into(),
            sync: "always".into(),
            max_series: l.max_series,
            max_labels: l.max_labels,
            max_label_value: l.max_label_value,
        }
    }
}

/// `[[scrape]]`
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScrapeSection {
    /// Value of the `job` label.
    pub job: String,
    /// `http://host:port/path`
    pub url: String,
    /// Time between scrapes.
    #[serde(default = "default_interval")]
    pub interval: String,
    /// Time allowed for one scrape.
    #[serde(default = "default_timeout")]
    pub timeout: String,
    /// Largest response body in bytes.
    #[serde(default = "default_max_body")]
    pub max_body_bytes: usize,
    /// Most samples in one response.
    #[serde(default = "default_max_samples")]
    pub max_samples: usize,
}

fn default_interval() -> String {
    "5s".into()
}
fn default_timeout() -> String {
    "3s".into()
}
fn default_max_body() -> usize {
    8 << 20
}
fn default_max_samples() -> usize {
    200_000
}

/// `[music]`
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct MusicSection {
    /// Query for requests per second.
    pub traffic: String,
    /// Query for latency in seconds.
    pub latency: String,
    /// Query for the error ratio.
    pub errors: String,
}

impl Default for MusicSection {
    fn default() -> Self {
        let s = Signals::default();
        Self {
            traffic: s.traffic,
            latency: s.latency,
            errors: s.errors,
        }
    }
}

/// A scrape target with its durations resolved.
#[derive(Debug, Clone)]
pub struct Target {
    /// `job` label.
    pub job: String,
    /// Address to fetch.
    pub url: String,
    /// Time between scrapes.
    pub interval: Duration,
    /// Time allowed per scrape.
    pub timeout: Duration,
    /// Largest body.
    pub max_body: usize,
    /// Most samples.
    pub max_samples: usize,
}

impl Config {
    /// Reads and checks a file.
    pub fn load(path: &Path) -> Result<Self> {
        if std::fs::metadata(path)?.len() > MAX_CONFIG_BYTES {
            return Err(Error::limit("configuration file is larger than 1 MiB"));
        }
        Self::parse(&std::fs::read_to_string(path)?)
    }

    /// Parses and checks configuration text.
    pub fn parse(text: &str) -> Result<Self> {
        let c: Config =
            toml::from_str(text).map_err(|e| Error::invalid(format!("configuration: {e}")))?;
        c.targets()?;
        c.options()?;
        for q in [&c.music.traffic, &c.music.latency, &c.music.errors] {
            crate::query::parse(q)?;
        }
        Ok(c)
    }

    /// Database options.
    pub fn options(&self) -> Result<Options> {
        let s = &self.storage;
        let sync = match s.sync.as_str() {
            "always" => SyncMode::Always,
            "never" => SyncMode::Never,
            other => {
                return Err(Error::invalid(format!(
                    "storage.sync must be \"always\" or \"never\", not {other:?}"
                )));
            }
        };
        if s.max_series == 0 || s.max_labels == 0 || s.max_label_value == 0 {
            return Err(Error::invalid("storage limits must be above zero"));
        }
        Ok(Options {
            limits: Limits {
                max_series: s.max_series,
                max_labels: s.max_labels,
                max_label_value: s.max_label_value,
                ..Limits::default()
            },
            query: QueryLimits::default(),
            sync,
            retention_ms: parse_duration(&s.retention)?,
            block_span_ms: parse_duration(&s.block_span)?,
            ..Options::default()
        })
    }

    /// Resolved scrape targets.
    pub fn targets(&self) -> Result<Vec<Target>> {
        self.scrape
            .iter()
            .map(|t| {
                if t.job.is_empty() || t.job.len() > 128 {
                    return Err(Error::invalid("job must be between 1 and 128 bytes"));
                }
                if !t.url.starts_with("http://") {
                    return Err(Error::invalid(format!(
                        "{}: only http:// targets are supported",
                        t.url
                    )));
                }
                let ms = |s: &str| parse_duration(s).map(|m| Duration::from_millis(m as u64));
                let (interval, timeout) = (ms(&t.interval)?, ms(&t.timeout)?);
                if interval < Duration::from_millis(200) {
                    return Err(Error::invalid("scrape interval must be at least 200ms"));
                }
                Ok(Target {
                    job: t.job.clone(),
                    url: t.url.clone(),
                    interval,
                    timeout,
                    max_body: t.max_body_bytes,
                    max_samples: t.max_samples,
                })
            })
            .collect()
    }

    /// The signals that drive the music.
    pub fn signals(&self) -> Signals {
        Signals {
            traffic: self.music.traffic.clone(),
            latency: self.music.latency.clone(),
            errors: self.music.errors.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid_and_local() {
        let c = Config::parse("").unwrap();
        assert!(c.server.listen.starts_with("127.0.0.1:"));
        assert_eq!(c.options().unwrap().retention_ms, 15 * 86_400_000);
        assert!(c.targets().unwrap().is_empty());
    }

    #[test]
    fn a_full_file_parses() {
        let c = Config::parse(
            r#"
            [server]
            listen = "127.0.0.1:9000"
            [storage]
            dir = "d"
            retention = "2d"
            sync = "never"
            [[scrape]]
            job = "demo"
            url = "http://127.0.0.1:41701/metrics"
            interval = "2s"
            [music]
            traffic = "sum(rate(a[10s]))"
            "#,
        )
        .unwrap();
        let t = &c.targets().unwrap()[0];
        assert_eq!(
            (t.interval, t.timeout),
            (Duration::from_secs(2), Duration::from_secs(3))
        );
        assert_eq!(c.options().unwrap().sync, SyncMode::Never);
        assert_eq!(c.signals().traffic, "sum(rate(a[10s]))");
    }

    #[test]
    fn mistakes_are_reported() {
        for bad in [
            "bogus = 1",
            "[storage]\nsync = \"sometimes\"",
            "[storage]\nretention = \"forever\"",
            "[[scrape]]\njob = \"a\"\nurl = \"https://x/metrics\"",
            "[[scrape]]\njob = \"a\"\nurl = \"http://x/metrics\"\ninterval = \"1ms\"",
            "[[scrape]]\nurl = \"http://x\"",
            "[music]\ntraffic = \"sum(\"",
            "[storage]\nmax_series = 0",
        ] {
            assert!(Config::parse(bad).is_err(), "accepted {bad:?}");
        }
    }
}
