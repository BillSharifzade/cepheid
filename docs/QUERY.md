# Query language

The language is a small subset of PromQL with a few deliberate differences. This page is the
whole specification. Anything not listed here is rejected with an error.

## Grammar

```
expr      = term { ("+" | "-") term }
term      = unary { ("*" | "/") unary }
unary     = "-" unary | primary
primary   = number | "(" expr ")" | selector | rate | quantile | aggregate
selector  = [ name ] [ "{" matcher { "," matcher } [ "," ] "}" ]
matcher   = label ( "=" | "!=" | "=~" | "!~" ) string
rate      = ( "rate" | "increase" ) "(" selector "[" duration "]" ")"
quantile  = "histogram_quantile" "(" number "," expr ")"
aggregate = op [ "by" "(" [ label { "," label } ] ")" ] "(" expr ")" [ "by" "(" ... ")" ]
op        = "sum" | "avg" | "min" | "max" | "count"
duration  = ( digits unit ) { digits unit }       unit: ms s m h d w, for example 90s or 1h30m
```

Strings use `"` or `'` with the escapes `\\ \" \' \n \t`. A selector needs a metric name or at
least one matcher that rejects the empty string. A query is at most 8192 bytes and 32
levels deep.

## Semantics

Every query is evaluated at a series of times `start, start + step, ...` (one time for an
instant query). At most 11000 evaluation times are allowed.

**Instant selector.** At each time `t`, the value of a series is its newest sample with
`t - 5m < sample time <= t`. A series with no such sample has no value at `t`. Sample values of
NaN are ignored everywhere in queries.

**`rate(s[d])` and `increase(s[d])`.** At time `t` take the samples with
`t - d < sample time <= t`. With fewer than two, there is no result. Otherwise the increase is
the sum over consecutive pairs of `new - old`, except that a pair where the value dropped is a
counter reset and contributes `new`. `increase` returns that sum. `rate` divides it by the
seconds between the first and last sample in the window. Unlike Prometheus, nothing is
extrapolated to the window edges, so a rate over a window with only two samples is exactly
their difference over their spacing. Results drop the metric name.

**Aggregations** (`sum`, `avg`, `min`, `max`, `count`) combine, at each time, the values of all
input series that share the same values for the `by` labels. With no `by` clause they combine
everything into one series with no labels. There is no `without`.

**`histogram_quantile(q, v)`** expects cumulative buckets with an `le` label, usually
`sum by (le) (rate(x_bucket[5m]))`. Series are grouped by all other labels except the name.
At each time the quantile is found by linear interpolation inside the bucket that holds the
rank `q * total`. Counts are first made monotonic, and buckets with the same bound are added.
The result is the upper bound of the highest finite bucket when the rank falls in the `+Inf`
bucket, the first bucket's upper bound when that is not positive, `-Inf` for `q < 0` and
`+Inf` for `q > 1`. There is no result when the `+Inf` bucket is missing, there are fewer than
two buckets, the total is zero, or `q` is NaN.

**Arithmetic** works on numbers, on a vector and a number (either order), and on two vectors.
Two vectors are matched one to one on their labels without the metric name. If two series on
one side have the same labels, the query fails. Series without a partner are dropped.
Division by zero follows IEEE 754, so results can be `+Inf`, `-Inf` or NaN. Results drop the
metric name.

## Limits

| Limit | Default |
|---|---|
| series matched by one selector | 20000 |
| samples decoded plus points produced by one query | 5000000 |
| evaluation times | 11000 |
| time per query | 20 s |

Exceeding one gives an error that names the limit. The HTTP API answers 422.
