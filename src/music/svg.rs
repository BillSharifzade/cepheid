//! Draws a score as an SVG: the three signals above a piano roll.

use std::fmt::Write;

use super::{Inst, Score};

const W: f64 = 1200.0;
const LEFT: f64 = 124.0;
const RIGHT: f64 = 24.0;
const ACCENT: &str = "#ff8fb8";

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Renders `score` as a standalone SVG document.
pub fn render(score: &Score, title: &str) -> String {
    let length = score.length().max(1.0);
    let plot_w = W - LEFT - RIGHT;
    let x = |t: f64| LEFT + t / length * plot_w;
    let strip_h = 34.0;
    let strips_top = 74.0;
    let roll_top = strips_top + 3.0 * (strip_h + 10.0) + 14.0;
    let roll_h = 300.0;
    let (lo, hi) = (34.0, 98.0);
    let y = |midi: f64| roll_top + roll_h - (midi - lo) / (hi - lo) * roll_h;
    let mood_top = roll_top + roll_h + 18.0;
    let height = mood_top + 64.0;

    let mut s = String::new();
    let _ = write!(
        s,
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {height}" width="{W}" height="{height}" role="img" aria-label="{}">
<style>text{{font-family:"JetBrains Mono",ui-monospace,SFMono-Regular,Menlo,monospace;font-size:11px;fill:#8d8d8d}}.h{{fill:#e6e6e6;font-size:15px}}.r{{stroke:#262626;stroke-width:1}}</style>
<rect width="100%" height="100%" fill="#0b0b0c"/>
<text class="h" x="{LEFT}" y="34">{}</text>
<text x="{LEFT}" y="52">{:.0} s, {} bars of {:.1} s, {} notes</text>
"##,
        esc(title),
        esc(title),
        length,
        score.bars.len(),
        score.bar_secs,
        score.events.len()
    );

    // Bar rules.
    for i in 0..=score.bars.len() {
        let xx = x(i as f64 * score.bar_secs);
        let _ = writeln!(
            s,
            r#"<line class="r" x1="{xx:.1}" y1="{:.1}" x2="{xx:.1}" y2="{:.1}"/>"#,
            strips_top,
            mood_top - 6.0
        );
    }

    // Signals.
    let series: [(&str, Vec<Option<f64>>, String); 3] = [
        (
            "traffic",
            score.bars.iter().map(|b| b.traffic).collect(),
            "req/s".into(),
        ),
        (
            "latency",
            score.bars.iter().map(|b| b.latency).collect(),
            "p95 s".into(),
        ),
        (
            "errors",
            score.bars.iter().map(|b| b.errors).collect(),
            "ratio".into(),
        ),
    ];
    for (row, (name, values, unit)) in series.iter().enumerate() {
        let top = strips_top + row as f64 * (strip_h + 10.0);
        let max = values
            .iter()
            .flatten()
            .fold(0.0f64, |m, v| m.max(*v))
            .max(1e-9);
        let _ = writeln!(
            s,
            r#"<text x="8" y="{:.1}">{name}</text><text x="8" y="{:.1}" style="fill:#5a5a5a">{unit} max {}</text>"#,
            top + 13.0,
            top + 27.0,
            fmt(max)
        );
        let mut d = String::new();
        for (i, v) in values.iter().enumerate() {
            if let Some(v) = v {
                let (x0, x1) = (
                    x(i as f64 * score.bar_secs),
                    x((i + 1) as f64 * score.bar_secs),
                );
                let yy = top + strip_h - (v / max).clamp(0.0, 1.0) * strip_h;
                let _ = write!(
                    d,
                    "{}{x0:.1},{yy:.1} L{x1:.1},{yy:.1} ",
                    if d.is_empty() { "M" } else { "L" }
                );
            }
        }
        let _ = writeln!(
            s,
            r##"<path d="{d}" fill="none" stroke="{}" stroke-width="1.4"/>"##,
            if row == 2 { ACCENT } else { "#cfcfcf" }
        );
    }

    // Piano roll: octave lines at every C.
    for midi in (36..=96).step_by(12) {
        let yy = y(f64::from(midi));
        let _ = writeln!(
            s,
            r#"<line class="r" x1="{LEFT}" y1="{yy:.1}" x2="{:.1}" y2="{yy:.1}"/><text x="{:.1}" y="{:.1}" style="fill:#5a5a5a" text-anchor="end">C{}</text>"#,
            W - RIGHT,
            LEFT - 8.0,
            yy + 4.0,
            midi / 12 - 1
        );
    }
    for e in &score.events {
        let (colour, shown) = match e.inst {
            Inst::Bell | Inst::Glass => (ACCENT, 1.4),
            Inst::Pad => ("#a8a8a8", e.dur),
            Inst::Sub => ("#6a6a6a", e.dur),
        };
        let detuned = (e.midi - e.midi.round()).abs() > 0.02;
        let x0 = x(e.t);
        if x0 >= W - RIGHT {
            continue;
        }
        // Notes that ring on past the end of the piece are cut at the edge of the plot.
        let w = (shown / length * plot_w).max(1.5).min(W - RIGHT - x0);
        let yy = y(e.midi) - 1.6;
        if detuned {
            let _ = writeln!(
                s,
                r#"<rect x="{x0:.1}" y="{yy:.1}" width="{w:.1}" height="3.2" fill="none" stroke="{ACCENT}" stroke-width="0.8" stroke-dasharray="3 2" opacity="{:.2}"/>"#,
                0.35 + e.vel
            );
        } else {
            let _ = writeln!(
                s,
                r#"<rect x="{x0:.1}" y="{yy:.1}" width="{w:.1}" height="3.2" fill="{colour}" opacity="{:.2}"/>"#,
                0.25 + e.vel * 1.4
            );
        }
    }

    // Mood strip: tint by how sour the harmony is, and say what changes.
    let mut last = String::new();
    for (i, b) in score.bars.iter().enumerate() {
        let (x0, w) = (
            x(i as f64 * score.bar_secs),
            plot_w / score.bars.len().max(1) as f64,
        );
        let _ = writeln!(
            s,
            r#"<rect x="{x0:.1}" y="{mood_top:.1}" width="{w:.1}" height="10" fill="{ACCENT}" opacity="{:.2}"><title>{}</title></rect>"#,
            0.06 + 0.9 * b.sour,
            esc(&b.text)
        );
        let tag = tuning_tag(b.sour, b.active);
        if tag != last {
            let row = if last.is_empty() || i % 2 == 0 {
                0.0
            } else {
                14.0
            };
            let _ = writeln!(
                s,
                r#"<text x="{x0:.1}" y="{:.1}">{}</text>"#,
                mood_top + 26.0 + row,
                esc(tag)
            );
            last = tag.to_owned();
        }
    }
    let _ = writeln!(
        s,
        r#"<text x="{LEFT}" y="{:.1}" style="fill:#5a5a5a">pink strip: how far out of tune the harmony is, in words below. dashed notes: detuned.</text>"#,
        height - 8.0
    );
    s.push_str("</svg>\n");
    s
}

/// The same words as the page uses for how far out of tune the harmony is.
fn tuning_tag(sour: f64, active: bool) -> &'static str {
    match sour {
        _ if !active => "silent",
        s if s < 0.05 => "in tune",
        s if s < 0.35 => "fraying",
        s if s < 0.7 => "out of tune",
        _ => "badly out of tune",
    }
}

fn fmt(v: f64) -> String {
    if v >= 100.0 {
        format!("{v:.0}")
    } else if v >= 1.0 {
        format!("{v:.1}")
    } else {
        format!("{v:.3}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::music::{BarInfo, Event};

    #[test]
    fn output_is_escaped_and_well_formed() {
        let score = Score {
            bar_secs: 2.0,
            bars: vec![BarInfo {
                index: 0,
                t0: 0.0,
                traffic: Some(1.0),
                latency: None,
                errors: Some(0.1),
                text: "a<b & \"c\"".into(),
                active: true,
                sour: 0.5,
            }],
            events: vec![Event {
                t: 0.0,
                dur: 1.0,
                midi: 60.2,
                vel: 0.5,
                inst: Inst::Bell,
                pan: 0.0,
                voice: "x".into(),
            }],
        };
        let svg = render(&score, "T <1>");
        assert!(svg.starts_with("<svg") && svg.trim_end().ends_with("</svg>"));
        assert!(svg.contains("a&lt;b &amp; &quot;c&quot;") && svg.contains("T &lt;1&gt;"));
        assert!(!svg.contains("NaN") && !svg.contains("inf"));
    }

    #[test]
    fn an_empty_score_still_draws() {
        let svg = render(
            &Score {
                bar_secs: 4.0,
                bars: vec![],
                events: vec![],
            },
            "empty",
        );
        assert!(svg.contains("</svg>") && !svg.contains("NaN"));
    }
}
