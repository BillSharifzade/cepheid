//! The Prometheus text exposition format: parsing and writing.

#![deny(clippy::indexing_slicing)]

use std::fmt::Write;

use crate::error::{Error, Result};
use crate::model::{Labels, Limits, NAME_LABEL, Ts};

/// Longest line accepted.
pub const MAX_LINE: usize = 64 * 1024;

/// One line of a scrape.
#[derive(Debug, Clone, PartialEq)]
pub struct Parsed {
    /// Metric name and labels.
    pub labels: Labels,
    /// Value.
    pub value: f64,
    /// Timestamp in milliseconds, if the line carried one.
    pub ts: Option<Ts>,
}

/// Parses a whole body. Fails on the first malformed line, naming its number, and when the
/// body holds more than `max_samples` samples.
pub fn parse(body: &str, limits: &Limits, max_samples: usize) -> Result<Vec<Parsed>> {
    let mut out = Vec::new();
    for (i, line) in body.lines().enumerate() {
        let fail = |e: Error| Error::invalid(format!("line {}: {e}", i + 1));
        if line.len() > MAX_LINE {
            return Err(fail(Error::limit("line is too long")));
        }
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if out.len() >= max_samples {
            return Err(Error::limit(format!(
                "more than {max_samples} samples in one body"
            )));
        }
        out.push(parse_line(line, limits).map_err(fail)?);
    }
    Ok(out)
}

fn is_name_char(b: u8, first: bool) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b':' || (!first && b.is_ascii_digit())
}

fn parse_line(line: &str, limits: &Limits) -> Result<Parsed> {
    let b = line.as_bytes();
    let mut i = 0;
    while b.get(i).is_some_and(|c| is_name_char(*c, i == 0)) {
        i += 1;
    }
    let name = line.get(..i).unwrap_or_default();
    if name.is_empty() {
        return Err(Error::invalid("expected a metric name"));
    }
    let mut pairs: Vec<(String, String)> = vec![(NAME_LABEL.to_owned(), name.to_owned())];
    if b.get(i) == Some(&b'{') {
        i += 1;
        loop {
            skip_ws(b, &mut i);
            if b.get(i) == Some(&b'}') {
                i += 1;
                break;
            }
            let start = i;
            while b
                .get(i)
                .is_some_and(|c| is_name_char(*c, i == start) && *c != b':')
            {
                i += 1;
            }
            let key = line.get(start..i).unwrap_or_default();
            if key.is_empty() {
                return Err(Error::invalid("expected a label name"));
            }
            skip_ws(b, &mut i);
            if b.get(i) != Some(&b'=') {
                return Err(Error::invalid("expected '=' after a label name"));
            }
            i += 1;
            skip_ws(b, &mut i);
            if b.get(i) != Some(&b'"') {
                return Err(Error::invalid("expected a quoted label value"));
            }
            i += 1;
            let value = parse_quoted(line, &mut i)?;
            if pairs.len() > limits.max_labels {
                return Err(Error::limit(format!(
                    "more than {} labels",
                    limits.max_labels
                )));
            }
            pairs.push((key.to_owned(), value));
            skip_ws(b, &mut i);
            match b.get(i) {
                Some(b',') => i += 1,
                Some(b'}') => {
                    i += 1;
                    break;
                }
                _ => return Err(Error::invalid("expected ',' or '}'")),
            }
        }
    }
    let rest = line.get(i..).unwrap_or_default();
    if !rest.starts_with([' ', '\t']) {
        return Err(Error::invalid("expected a value after the labels"));
    }
    let mut fields = rest.split_ascii_whitespace();
    let value = parse_value(
        fields
            .next()
            .ok_or_else(|| Error::invalid("missing value"))?,
    )?;
    let ts = match fields.next() {
        Some(t) => Some(
            t.parse::<i64>()
                .map_err(|_| Error::invalid("bad timestamp"))?,
        ),
        None => None,
    };
    if fields.next().is_some() {
        return Err(Error::invalid("unexpected text after the timestamp"));
    }
    let labels = Labels::validated(pairs, limits)?;
    Ok(Parsed { labels, value, ts })
}

fn skip_ws(b: &[u8], i: &mut usize) {
    while b.get(*i).is_some_and(|c| *c == b' ' || *c == b'\t') {
        *i += 1;
    }
}

/// Reads up to the closing quote, resolving `\\`, `\"` and `\n`.
fn parse_quoted(line: &str, i: &mut usize) -> Result<String> {
    let mut out = String::new();
    let mut chars = line.get(*i..).unwrap_or_default().char_indices();
    while let Some((off, c)) = chars.next() {
        match c {
            '"' => {
                *i += off + 1;
                return Ok(out);
            }
            '\\' => match chars.next().map(|(_, c)| c) {
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('n') => out.push('\n'),
                _ => return Err(Error::invalid("bad escape in a label value")),
            },
            c => out.push(c),
        }
    }
    Err(Error::invalid("unterminated label value"))
}

fn parse_value(s: &str) -> Result<f64> {
    match s {
        "NaN" | "nan" => Ok(f64::NAN),
        "+Inf" | "Inf" | "inf" | "+inf" => Ok(f64::INFINITY),
        "-Inf" | "-inf" => Ok(f64::NEG_INFINITY),
        _ => s
            .parse()
            .map_err(|_| Error::invalid(format!("bad value {s:?}"))),
    }
}

/// Appends one sample line to `out`.
pub fn write_sample(out: &mut String, name: &str, labels: &[(&str, &str)], value: f64) {
    out.push_str(name);
    if !labels.is_empty() {
        out.push('{');
        for (i, (k, v)) in labels.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(k);
            out.push_str("=\"");
            for c in v.chars() {
                match c {
                    '\\' => out.push_str("\\\\"),
                    '"' => out.push_str("\\\""),
                    '\n' => out.push_str("\\n"),
                    c => out.push(c),
                }
            }
            out.push('"');
        }
        out.push('}');
    }
    let _ = if value.is_nan() {
        write!(out, " NaN")
    } else if value.is_infinite() {
        write!(out, " {}", if value > 0.0 { "+Inf" } else { "-Inf" })
    } else {
        write!(out, " {value}")
    };
    out.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn parse_ok(s: &str) -> Vec<Parsed> {
        parse(s, &Limits::default(), 1000).unwrap()
    }

    #[test]
    fn parses_a_typical_exposition() {
        let body = "# HELP up Is it up.\n# TYPE up gauge\nup 1\n\
                    http_requests_total{route=\"/a\",code=\"200\"} 1027 1395066363000\n\
                    \n  lat_bucket{le=\"+Inf\",} 3\nx_nan NaN\nx_inf -Inf\nx_e 1.5e-3\n";
        let got = parse_ok(body);
        assert_eq!(got.len(), 6);
        assert_eq!(got[0].labels.to_string(), "up");
        assert_eq!(
            got[1].labels.to_string(),
            r#"http_requests_total{code="200", route="/a"}"#
        );
        assert_eq!(got[1].ts, Some(1_395_066_363_000));
        assert_eq!(got[2].labels.get("le"), Some("+Inf"));
        assert!(got[3].value.is_nan());
        assert_eq!(got[4].value, f64::NEG_INFINITY);
        assert_eq!(got[5].value, 0.0015);
    }

    #[test]
    fn rejects_bad_lines_and_names_the_line() {
        for (bad, line) in [
            ("up", 1),
            ("ok 1\n9bad 1", 2),
            ("m{a=1} 1", 1),
            ("m{a=\"x} 1", 1),
            ("m{a=\"x\"\\q\"} 1", 1),
            ("m{a=\"x\"} one", 1),
            ("m 1 2 3", 1),
            ("m{a=\"x\"}1", 1),
            ("m 1 12.5", 1),
            ("m{a=\"x\",a=\"y\"} 1", 1),
        ] {
            let e = parse(bad, &Limits::default(), 100).unwrap_err().to_string();
            assert!(e.contains(&format!("line {line}")), "{bad:?}: {e}");
        }
    }

    #[test]
    fn limits_apply() {
        let lim = Limits {
            max_label_value: 3,
            ..Limits::default()
        };
        assert!(parse("m{a=\"long\"} 1", &lim, 10).is_err());
        assert!(parse("a 1\nb 2\nc 3", &Limits::default(), 2).is_err());
        let long = format!("m{{a=\"{}\"}} 1", "x".repeat(MAX_LINE));
        assert!(
            parse(
                &long,
                &Limits {
                    max_label_value: usize::MAX,
                    ..Limits::default()
                },
                10
            )
            .is_err()
        );
    }

    proptest! {
        #[test]
        fn what_we_write_we_can_read(
            name in "[a-zA-Z_:][a-zA-Z0-9_:]{0,20}",
            labels in proptest::collection::btree_map("[a-zA-Z_][a-zA-Z0-9_]{0,10}", "\\PC{0,30}|[\\\\\"\\n ,=}{#]{0,6}", 0..5),
            value in any::<f64>(),
        ) {
            let pairs: Vec<(&str, &str)> = labels.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            let mut text = String::new();
            write_sample(&mut text, &name, &pairs, value);
            let got = parse(&text, &Limits::default(), 10).unwrap();
            prop_assert_eq!(got.len(), 1);
            prop_assert_eq!(got[0].labels.metric_name(), name.as_str());
            for (k, v) in &labels {
                prop_assert_eq!(got[0].labels.get(k), Some(v.as_str()));
            }
            prop_assert!(got[0].value.to_bits() == value.to_bits() || (value.is_nan() && got[0].value.is_nan()));
        }

        #[test]
        fn arbitrary_text_never_panics(s in "\\PC{0,300}") {
            let _ = parse(&s, &Limits::default(), 50);
        }

        #[test]
        fn mangled_expositions_never_panic(cut in 0usize..200, junk in "[{}\",=\\\\a-z0-9 \n#]{0,8}") {
            let base = "up{a=\"b\",c=\"d\\n\"} 1 1700000000000\nx_total 5\n";
            let at = cut.min(base.len());
            let at = (0..=at).rev().find(|i| base.is_char_boundary(*i)).unwrap_or(0);
            let text = format!("{}{junk}{}", &base[..at], &base[at..]);
            let _ = parse(&text, &Limits::default(), 50);
        }
    }
}
