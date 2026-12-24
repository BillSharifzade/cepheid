//! Lexer, parser and printer for the query language.

#![deny(clippy::indexing_slicing)]

use std::fmt;

use crate::error::{Error, Result};
use crate::index::{MatchOp, Matcher};
use crate::model::NAME_LABEL;

/// Longest query text accepted.
pub const MAX_QUERY_LEN: usize = 8192;
/// Deepest nesting accepted.
pub const MAX_DEPTH: usize = 32;
/// Longest range selector duration: 400 days.
const MAX_RANGE_MS: i64 = 400 * 86_400_000;

/// An instant selector: a metric name and label matchers.
#[derive(Debug, Clone)]
pub struct Selector {
    /// Matchers; the metric name, if given, is an `__name__` equality matcher.
    pub matchers: Vec<Matcher>,
}

/// `rate` or `increase`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeFn {
    /// Per-second increase of a counter.
    Rate,
    /// Total increase of a counter.
    Increase,
}

/// Aggregation operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggOp {
    /// Sum.
    Sum,
    /// Arithmetic mean.
    Avg,
    /// Smallest.
    Min,
    /// Largest.
    Max,
    /// Number of series.
    Count,
}

/// Arithmetic operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    /// `+`
    Add,
    /// `-`
    Sub,
    /// `*`
    Mul,
    /// `/`
    Div,
}

/// A parsed query.
#[derive(Debug, Clone)]
pub enum Expr {
    /// A number.
    Number(f64),
    /// `metric{label="x"}`
    Selector(Selector),
    /// `rate(sel[5m])`
    Range {
        /// Which function.
        func: RangeFn,
        /// What it reads.
        selector: Selector,
        /// Window in milliseconds.
        range_ms: i64,
    },
    /// `sum by (a) (expr)`
    Aggregate {
        /// Operator.
        op: AggOp,
        /// Labels to keep; empty keeps none.
        by: Vec<String>,
        /// Operand.
        expr: Box<Expr>,
    },
    /// `histogram_quantile(0.95, expr)`
    Quantile {
        /// Quantile in `[0, 1]` (values outside give ±Inf).
        q: f64,
        /// Cumulative buckets with an `le` label.
        expr: Box<Expr>,
    },
    /// `a + b`
    Binary {
        /// Operator.
        op: BinOp,
        /// Left side.
        lhs: Box<Expr>,
        /// Right side.
        rhs: Box<Expr>,
    },
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    Num(f64),
    Dur(i64),
    Str(String),
    Sym(&'static str),
}

fn lex(src: &str) -> Result<Vec<(Tok, usize)>> {
    let b = src.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while let Some(&c) = b.get(i) {
        let start = i;
        if c.is_ascii_whitespace() {
            i += 1;
        } else if c.is_ascii_alphabetic() || c == b'_' || c == b':' {
            while b
                .get(i)
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b':')
            {
                i += 1;
            }
            out.push((
                Tok::Ident(src.get(start..i).unwrap_or_default().to_owned()),
                start,
            ));
        } else if c.is_ascii_digit() || (c == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit))
        {
            let (tok, end) = lex_number(src, i)?;
            i = end;
            out.push((tok, start));
        } else if c == b'"' || c == b'\'' {
            let (s, end) = lex_string(src, i)?;
            i = end;
            out.push((Tok::Str(s), start));
        } else {
            let two = src.get(i..i + 2).unwrap_or_default();
            let sym = match two {
                "!=" => Some("!="),
                "=~" => Some("=~"),
                "!~" => Some("!~"),
                _ => None,
            };
            if let Some(s) = sym {
                out.push((Tok::Sym(s), start));
                i += 2;
                continue;
            }
            let s = match c {
                b'{' => "{",
                b'}' => "}",
                b'(' => "(",
                b')' => ")",
                b'[' => "[",
                b']' => "]",
                b',' => ",",
                b'+' => "+",
                b'-' => "-",
                b'*' => "*",
                b'/' => "/",
                b'=' => "=",
                _ => {
                    let ch = src.get(i..).and_then(|s| s.chars().next()).unwrap_or('?');
                    return Err(Error::query(format!("unexpected character {ch:?} at {i}")));
                }
            };
            out.push((Tok::Sym(s), start));
            i += 1;
        }
    }
    Ok(out)
}

fn lex_number(src: &str, start: usize) -> Result<(Tok, usize)> {
    let b = src.as_bytes();
    let mut i = start;
    while b.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    if b.get(i) == Some(&b'.') {
        i += 1;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        let mut j = i + 1;
        if matches!(b.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        if b.get(j).is_some_and(u8::is_ascii_digit) {
            while b.get(j).is_some_and(u8::is_ascii_digit) {
                j += 1;
            }
            i = j;
        }
    }
    // A unit letter right after the digits makes this a duration such as 90s or 1h30m.
    if b.get(i).is_some_and(u8::is_ascii_alphabetic) {
        let mut j = start;
        let mut total: i64 = 0;
        while b.get(j).is_some_and(u8::is_ascii_digit) {
            let ds = j;
            while b.get(j).is_some_and(u8::is_ascii_digit) {
                j += 1;
            }
            let n: i64 = src
                .get(ds..j)
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| Error::query("duration is out of range"))?;
            let us = j;
            while b.get(j).is_some_and(u8::is_ascii_alphabetic) {
                j += 1;
            }
            let unit: i64 = match src.get(us..j).unwrap_or_default() {
                "ms" => 1,
                "s" => 1000,
                "m" => 60_000,
                "h" => 3_600_000,
                "d" => 86_400_000,
                "w" => 7 * 86_400_000,
                u => return Err(Error::query(format!("unknown duration unit {u:?}"))),
            };
            total = n
                .checked_mul(unit)
                .and_then(|x| x.checked_add(total))
                .filter(|t| *t <= MAX_RANGE_MS)
                .ok_or_else(|| Error::query("duration is too long"))?;
        }
        return Ok((Tok::Dur(total), j));
    }
    let v: f64 = src
        .get(start..i)
        .and_then(|s| s.parse().ok())
        .filter(|v: &f64| v.is_finite())
        .ok_or_else(|| Error::query(format!("bad number at {start}")))?;
    Ok((Tok::Num(v), i))
}

fn lex_string(src: &str, start: usize) -> Result<(String, usize)> {
    let mut chars = src.get(start..).unwrap_or_default().char_indices();
    let quote = chars.next().map(|(_, c)| c).unwrap_or('"');
    let mut out = String::new();
    while let Some((off, c)) = chars.next() {
        match c {
            c if c == quote => return Ok((out, start + off + c.len_utf8())),
            '\\' => match chars.next() {
                Some((_, 'n')) => out.push('\n'),
                Some((_, 't')) => out.push('\t'),
                Some((_, c @ ('\\' | '"' | '\''))) => out.push(c),
                _ => return Err(Error::query("bad escape in string")),
            },
            c => out.push(c),
        }
    }
    Err(Error::query("unterminated string"))
}

/// Parses a duration such as `90s`, `5m` or `1h30m` into milliseconds.
pub fn parse_duration(s: &str) -> Result<i64> {
    match lex(s.trim())?.as_slice() {
        [(Tok::Dur(ms), _)] if *ms > 0 => Ok(*ms),
        _ => Err(Error::invalid(format!(
            "{s:?} is not a duration such as 5s, 10m or 2h"
        ))),
    }
}

struct Parser {
    toks: Vec<(Tok, usize)>,
    pos: usize,
    depth: usize,
}

/// Parses a query.
pub fn parse(src: &str) -> Result<Expr> {
    if src.len() > MAX_QUERY_LEN {
        return Err(Error::limit("query is too long"));
    }
    let toks = lex(src)?;
    if toks.is_empty() {
        return Err(Error::query("empty query"));
    }
    let mut p = Parser {
        toks,
        pos: 0,
        depth: 0,
    };
    let e = p.expr()?;
    if let Some((t, at)) = p.toks.get(p.pos) {
        return Err(Error::query(format!("unexpected {t:?} at {at}")));
    }
    Ok(e)
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos).map(|(t, _)| t)
    }

    fn peek2(&self) -> Option<&Tok> {
        self.toks.get(self.pos + 1).map(|(t, _)| t)
    }

    fn here(&self) -> usize {
        self.toks.get(self.pos).map_or(0, |(_, at)| *at)
    }

    fn eat(&mut self, sym: &str) -> bool {
        if matches!(self.peek(), Some(Tok::Sym(s)) if *s == sym) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, sym: &str) -> Result<()> {
        if self.eat(sym) {
            Ok(())
        } else {
            Err(Error::query(format!("expected {sym:?} at {}", self.here())))
        }
    }

    fn enter(&mut self) -> Result<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(Error::limit("query is nested too deeply"));
        }
        Ok(())
    }

    fn expr(&mut self) -> Result<Expr> {
        self.enter()?;
        let mut lhs = self.term()?;
        loop {
            let op = if self.eat("+") {
                BinOp::Add
            } else if self.eat("-") {
                BinOp::Sub
            } else {
                break;
            };
            let rhs = self.term()?;
            lhs = Expr::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            };
        }
        self.depth -= 1;
        Ok(lhs)
    }

    fn term(&mut self) -> Result<Expr> {
        let mut lhs = self.unary()?;
        loop {
            let op = if self.eat("*") {
                BinOp::Mul
            } else if self.eat("/") {
                BinOp::Div
            } else {
                break;
            };
            let rhs = self.unary()?;
            lhs = Expr::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn unary(&mut self) -> Result<Expr> {
        if self.eat("-") {
            self.enter()?;
            let inner = self.unary()?;
            self.depth -= 1;
            return Ok(match inner {
                Expr::Number(v) => Expr::Number(-v),
                e => Expr::Binary {
                    op: BinOp::Mul,
                    lhs: Box::new(Expr::Number(-1.0)),
                    rhs: Box::new(e),
                },
            });
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Expr> {
        match self.peek().cloned() {
            Some(Tok::Num(v)) => {
                self.pos += 1;
                Ok(Expr::Number(v))
            }
            Some(Tok::Sym("(")) => {
                self.pos += 1;
                let e = self.expr()?;
                self.expect(")")?;
                Ok(e)
            }
            Some(Tok::Sym("{")) => Ok(Expr::Selector(self.selector(None)?)),
            Some(Tok::Ident(name)) => {
                let next_is_paren = matches!(self.peek2(), Some(Tok::Sym("(")));
                let next_is_by = matches!(self.peek2(), Some(Tok::Ident(b)) if b == "by");
                match name.as_str() {
                    "rate" | "increase" if next_is_paren => self.range_fn(&name),
                    "histogram_quantile" if next_is_paren => self.quantile(),
                    "sum" | "avg" | "min" | "max" | "count" if next_is_paren || next_is_by => {
                        self.aggregate(&name)
                    }
                    _ => {
                        self.pos += 1;
                        Ok(Expr::Selector(self.selector(Some(name))?))
                    }
                }
            }
            Some(t) => Err(Error::query(format!("unexpected {t:?} at {}", self.here()))),
            None => Err(Error::query("query ends unexpectedly")),
        }
    }

    fn selector(&mut self, name: Option<String>) -> Result<Selector> {
        let mut matchers = Vec::new();
        if let Some(n) = &name {
            matchers.push(Matcher::eq(NAME_LABEL, n));
        }
        if self.eat("{") {
            while !self.eat("}") {
                let Some(Tok::Ident(label)) = self.peek().cloned() else {
                    return Err(Error::query(format!(
                        "expected a label name at {}",
                        self.here()
                    )));
                };
                self.pos += 1;
                let op = match self.peek() {
                    Some(Tok::Sym("=")) => MatchOp::Eq,
                    Some(Tok::Sym("!=")) => MatchOp::Ne,
                    Some(Tok::Sym("=~")) => MatchOp::Re,
                    Some(Tok::Sym("!~")) => MatchOp::Nre,
                    _ => {
                        return Err(Error::query(format!(
                            "expected a match operator at {}",
                            self.here()
                        )));
                    }
                };
                self.pos += 1;
                let Some(Tok::Str(value)) = self.peek().cloned() else {
                    return Err(Error::query(format!(
                        "expected a quoted value at {}",
                        self.here()
                    )));
                };
                self.pos += 1;
                matchers.push(Matcher::new(&label, op, &value)?);
                if !self.eat(",") {
                    self.expect("}")?;
                    break;
                }
            }
        }
        if matchers.is_empty() {
            return Err(Error::query("a selector needs a metric name or a matcher"));
        }
        Ok(Selector { matchers })
    }

    fn range_fn(&mut self, name: &str) -> Result<Expr> {
        self.pos += 1;
        self.expect("(")?;
        let selector = match self.primary()? {
            Expr::Selector(s) => s,
            _ => {
                return Err(Error::query(format!(
                    "{name}() takes a selector with a range"
                )));
            }
        };
        self.expect("[")?;
        let Some(Tok::Dur(range_ms)) = self.peek().cloned() else {
            return Err(Error::query(format!(
                "expected a duration at {}",
                self.here()
            )));
        };
        self.pos += 1;
        self.expect("]")?;
        self.expect(")")?;
        if range_ms <= 0 {
            return Err(Error::query("range must be positive"));
        }
        let func = if name == "rate" {
            RangeFn::Rate
        } else {
            RangeFn::Increase
        };
        Ok(Expr::Range {
            func,
            selector,
            range_ms,
        })
    }

    fn quantile(&mut self) -> Result<Expr> {
        self.pos += 1;
        self.expect("(")?;
        let neg = self.eat("-");
        let Some(Tok::Num(q)) = self.peek().cloned() else {
            return Err(Error::query("histogram_quantile takes a number first"));
        };
        self.pos += 1;
        self.expect(",")?;
        let expr = self.expr()?;
        self.expect(")")?;
        Ok(Expr::Quantile {
            q: if neg { -q } else { q },
            expr: Box::new(expr),
        })
    }

    fn by_clause(&mut self) -> Result<Option<Vec<String>>> {
        if !matches!(self.peek(), Some(Tok::Ident(b)) if b == "by") {
            return Ok(None);
        }
        self.pos += 1;
        self.expect("(")?;
        let mut labels = Vec::new();
        while !self.eat(")") {
            let Some(Tok::Ident(l)) = self.peek().cloned() else {
                return Err(Error::query(format!(
                    "expected a label name at {}",
                    self.here()
                )));
            };
            self.pos += 1;
            labels.push(l);
            if !self.eat(",") {
                self.expect(")")?;
                break;
            }
        }
        Ok(Some(labels))
    }

    fn aggregate(&mut self, name: &str) -> Result<Expr> {
        self.pos += 1;
        let mut by = self.by_clause()?;
        self.expect("(")?;
        let expr = self.expr()?;
        self.expect(")")?;
        if by.is_none() {
            by = self.by_clause()?;
        }
        let op = match name {
            "sum" => AggOp::Sum,
            "avg" => AggOp::Avg,
            "min" => AggOp::Min,
            "max" => AggOp::Max,
            _ => AggOp::Count,
        };
        Ok(Expr::Aggregate {
            op,
            by: by.unwrap_or_default(),
            expr: Box::new(expr),
        })
    }
}

impl fmt::Display for Matcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let op = match self.op {
            MatchOp::Eq => "=",
            MatchOp::Ne => "!=",
            MatchOp::Re => "=~",
            MatchOp::Nre => "!~",
        };
        write!(f, "{}{op}{:?}", self.name, self.value)
    }
}

impl fmt::Display for Selector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut rest: Vec<&Matcher> = self.matchers.iter().collect();
        if let Some(i) = rest
            .iter()
            .position(|m| m.name == NAME_LABEL && m.op == MatchOp::Eq)
        {
            f.write_str(&rest.remove(i).value)?;
        }
        if !rest.is_empty() {
            f.write_str("{")?;
            for (i, m) in rest.iter().enumerate() {
                if i > 0 {
                    f.write_str(",")?;
                }
                write!(f, "{m}")?;
            }
            f.write_str("}")?;
        }
        Ok(())
    }
}

impl fmt::Display for Expr {
    /// Prints a form that parses back to the same tree.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Expr::Number(v) if v.is_finite() => write!(f, "({v:?})"),
            Expr::Number(v) => write!(f, "({v})"),
            Expr::Selector(s) => write!(f, "{s}"),
            Expr::Range {
                func,
                selector,
                range_ms,
            } => {
                let name = if *func == RangeFn::Rate {
                    "rate"
                } else {
                    "increase"
                };
                write!(f, "{name}({selector}[{range_ms}ms])")
            }
            Expr::Aggregate { op, by, expr } => {
                let name = match op {
                    AggOp::Sum => "sum",
                    AggOp::Avg => "avg",
                    AggOp::Min => "min",
                    AggOp::Max => "max",
                    AggOp::Count => "count",
                };
                write!(f, "{name} by ({}) ({expr})", by.join(","))
            }
            Expr::Quantile { q, expr } => write!(f, "histogram_quantile({q:?}, {expr})"),
            Expr::Binary { op, lhs, rhs } => {
                let o = match op {
                    BinOp::Add => '+',
                    BinOp::Sub => '-',
                    BinOp::Mul => '*',
                    BinOp::Div => '/',
                };
                write!(f, "({lhs} {o} {rhs})")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn shown(q: &str) -> String {
        parse(q).unwrap().to_string()
    }

    #[test]
    fn parses_the_documented_forms() {
        assert_eq!(shown("up"), "up");
        assert_eq!(
            shown(r#"http_requests_total{code=~"5..", route!="/x"}"#),
            r#"http_requests_total{code=~"5..",route!="/x"}"#
        );
        assert_eq!(shown("rate(x[5m])"), "rate(x[300000ms])");
        assert_eq!(
            shown("increase(x{a=\"b\"}[1h30m])"),
            "increase(x{a=\"b\"}[5400000ms])"
        );
        assert_eq!(
            shown("sum by (a, b) (rate(x[1m]))"),
            "sum by (a,b) (rate(x[60000ms]))"
        );
        assert_eq!(
            shown("sum(rate(x[1m])) by (a)"),
            "sum by (a) (rate(x[60000ms]))"
        );
        assert_eq!(shown("sum(x)"), "sum by () (x)");
        assert_eq!(
            shown("histogram_quantile(0.95, sum by (le) (rate(h_bucket[5m])))"),
            "histogram_quantile(0.95, sum by (le) (rate(h_bucket[300000ms])))"
        );
        assert_eq!(shown("a / b * 2 + 1"), "(((a / b) * (2.0)) + (1.0))");
        assert_eq!(shown("-a"), "((-1.0) * a)");
        assert_eq!(shown("{__name__=\"up\"}"), "up");
        assert_eq!(shown("sum"), "sum");
    }

    #[test]
    fn rejects_malformed_queries_with_a_message() {
        for bad in [
            "",
            "   ",
            "rate(x)",
            "rate(x[5m]",
            "sum by (a x",
            "x{",
            "x{a=1}",
            "x{a=\"b\"",
            "x +",
            "x[5m]",
            "histogram_quantile(x, y)",
            "rate(x[0s])",
            "rate(x[5y])",
            "{}",
            "x{a=~\"(\"}",
            "1 2",
            "x @ 3",
            "rate(sum(x)[5m])",
            "\"str\"",
        ] {
            assert!(parse(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90s").unwrap(), 90_000);
        assert_eq!(parse_duration(" 1h30m ").unwrap(), 5_400_000);
        assert_eq!(parse_duration("15d").unwrap(), 15 * 86_400_000);
        for bad in ["", "5", "0s", "5x", "1s 2s", "-5s", "500d", "s"] {
            assert!(parse_duration(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn nesting_and_length_are_bounded() {
        let deep = format!("{}1{}", "(".repeat(5000), ")".repeat(5000));
        assert!(matches!(parse(&deep), Err(Error::Limit(_))));
        let neg = format!("{}1", "-".repeat(5000));
        assert!(parse(&neg).is_err());
        assert!(parse(&"a+".repeat(MAX_QUERY_LEN)).is_err());
        let wide = format!("{}a", "a+".repeat(2000));
        assert!(parse(&wide).is_ok());
    }

    fn arb_expr() -> impl Strategy<Value = String> {
        let leaf = prop_oneof![
            Just("up".to_owned()),
            Just("m{a=\"b\"}".to_owned()),
            Just("rate(c[30s])".to_owned()),
            Just("increase(c{x=~\"a|b\"}[2m])".to_owned()),
            (0u32..100).prop_map(|n| n.to_string()),
        ];
        leaf.prop_recursive(4, 24, 3, |inner| {
            prop_oneof![
                (
                    inner.clone(),
                    inner.clone(),
                    prop_oneof![Just("+"), Just("-"), Just("*"), Just("/")]
                )
                    .prop_map(|(a, b, o)| format!("{a} {o} {b}")),
                (
                    inner.clone(),
                    prop_oneof![
                        Just("sum"),
                        Just("avg"),
                        Just("min"),
                        Just("max"),
                        Just("count")
                    ]
                )
                    .prop_map(|(a, op)| format!("{op} by (l) ({a})")),
                inner
                    .clone()
                    .prop_map(|a| format!("histogram_quantile(0.9, {a})")),
                inner.prop_map(|a| format!("({a})")),
            ]
        })
    }

    proptest! {
        #[test]
        fn printing_then_parsing_is_stable(q in arb_expr()) {
            let once = parse(&q).unwrap().to_string();
            let twice = parse(&once).unwrap().to_string();
            prop_assert_eq!(once, twice);
        }

        #[test]
        fn arbitrary_text_never_panics(q in "\\PC{0,200}") {
            let _ = parse(&q);
        }

        #[test]
        fn token_soup_never_panics(parts in proptest::collection::vec(
            prop_oneof![Just("sum"), Just("by"), Just("("), Just(")"), Just("{"), Just("}"), Just("["), Just("]"),
                        Just("rate"), Just("x"), Just("5m"), Just("\"a\""), Just("=~"), Just(","), Just("+"), Just("-"), Just("1.5e3")], 0..40)) {
            let _ = parse(&parts.join(" "));
        }
    }
}
