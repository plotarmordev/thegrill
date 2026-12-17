//! Terminal report: a result-first banner, then every view through one generic tree printer.

use crate::json_out::J;

const VIEWS: [&str; 11] = [
    "rank_waterfall",
    "opt_tree",
    "entropy_buckets",
    "survival",
    "token_classes",
    "prompt_copy",
    "m3_sweep",
    "whatif_hw",
    "vw_flamegraph",
    "shift_detector",
    "cascade_breaker",
];
const WIDE: usize = 88;

fn fmt(j: &J) -> String {
    match j {
        J::N => "n/a".into(),
        J::B(b) => if *b { "yes" } else { "no" }.into(),
        J::U(u) => u.to_string(),
        J::S(s) => s.clone(),
        J::F(x) if (x - x.trunc()).abs() < 1e-12 && x.abs() < 1e15 => format!("{}", *x as i64),
        J::F(x) if x.abs() >= 1000.0 => format!("{x:.1}"),
        J::F(x) => format!("{x:.3}"),
        _ => String::new(),
    }
}

fn at<'a>(mut j: &'a J, path: &[&str]) -> Option<&'a J> {
    for p in path {
        j = j.get(p)?;
    }
    Some(j)
}

fn first<'a>(j: &'a J, path: &[&str], key: &str) -> Option<&'a J> {
    match at(j, path)? {
        J::A(rows) => rows.first().and_then(|r| r.get(key)),
        _ => None,
    }
}

fn line(out: &mut String, text: &str) {
    out.push_str(text.trim_end());
    out.push('\n');
}

/// Five result-first lines: identity, acceptance, baseline against the best what-if, the largest
/// leak bucket, and the M2 / M3 / M7 badges with the rules behind them.
fn banner(out: &mut String, rep: &J) {
    let num = |path: &[&str]| at(rep, path).and_then(J::num);
    let text = |path: &[&str]| at(rep, path).and_then(J::str).unwrap_or("").to_string();
    let f =
        |path: &[&str], d: usize| num(path).map_or_else(|| "n/a".into(), |x| format!("{x:.d$}"));
    line(
        out,
        &format!(
            "drafter-deep-profiler  {} / {}   {} rounds, {} slots   hw={}",
            text(&["header", "model_id"]),
            text(&["header", "drafter_id"]),
            f(&["summary", "rounds"], 0),
            f(&["summary", "slots"], 0),
            text(&["whatif_hw", "profile"])
        ),
    );
    line(
        out,
        &format!(
            "k1 {}%   E[L] {}   accept rate {}%   drafts/round {}   full-accept {}%",
            f(&["summary", "k1_pct"], 2),
            f(&["summary", "EL"], 4),
            f(&["summary", "accept_rate_pct"], 2),
            f(&["summary", "drafts_per_round"], 2),
            f(&["summary", "full_accept_pct"], 1)
        ),
    );
    let base = at(rep, &["whatif_hw", "rows"]).and_then(|r| match r {
        J::A(rows) => rows
            .first()
            .and_then(|r| r.get("toks_dec"))
            .and_then(J::num),
        _ => None,
    });
    let best = num(&["whatif_hw", "best", "toks_dec"]);
    let gain = base.zip(best).map(|(b, x)| 100.0 * (x / b - 1.0));
    line(
        out,
        &format!(
            "baseline {} tok/s -> best what-if {} tok/s ({}{})",
            base.map_or("n/a".into(), |x| format!("{x:.1}")),
            f(&["whatif_hw", "best", "toks_dec"], 1),
            text(&["whatif_hw", "best", "step"]),
            gain.map_or_else(String::new, |g| format!(
                " {}{:.1}%",
                if g >= 0.0 { "+" } else { "" },
                g
            ))
        ),
    );
    let top = |key: &str| first(rep, &["vw_flamegraph", "top10"], key);
    match top("toks_per_s").and_then(J::num) {
        Some(tok) => line(
            out,
            &format!(
                "#1 leak  depth={} {} {}  {tok:.2} tok/s ({}% of reducible)",
                top("depth").map(fmt).unwrap_or_default(),
                top("entropy").map(fmt).unwrap_or_default(),
                top("pair").map(fmt).unwrap_or_default(),
                top("share_pct")
                    .and_then(J::num)
                    .map_or("n/a".into(), |x| format!("{x:.1}"))
            ),
        ),
        None => line(
            out,
            "#1 leak  n/a: no target or drafter entropy on the rejects, so no leak can be bucketed",
        ),
    }
    let badge = |path: &[&str]| -> String {
        match at(rep, path) {
            Some(J::B(true)) => "GO".to_string(),
            Some(J::B(false)) => "NO-GO".to_string(),
            _ => "n/a".to_string(),
        }
    };
    line(out, &format!(
        "M2 TTT-Spec {}   M3 Proposal Sweep {}   M7 MidVerify-Shed {}   rules: {}; gain >= {}%; gain >= {}%",
        badge(&["shift_detector", "go"]),
        badge(&["m3_sweep", "go"]),
        badge(&["cascade_breaker", "m7", "go"]),
        text(&["shift_detector", "go_rule"]),
        f(&["m3_sweep", "go_threshold_pct"], 0),
        f(&["cascade_breaker", "m7", "go_threshold_pct"], 0)
    ));
}

/// Rows of flat objects as an aligned table, trimmed to the terminal width.
fn table(out: &mut String, rows: &[J], indent: usize) {
    let mut cols: Vec<String> = Vec::new();
    for r in rows {
        if let J::O(o) = r {
            for (k, _) in o {
                if !cols.contains(k) {
                    cols.push(k.clone());
                }
            }
        }
    }
    let cell = |r: &J, c: &str| {
        let s = r.get(c).map(fmt).unwrap_or_default();
        if s.chars().count() > 16 {
            format!("{}\u{2026}", s.chars().take(15).collect::<String>())
        } else {
            s
        }
    };
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|r| cols.iter().map(|c| cell(r, c)).collect())
        .collect();
    let colw = |c: usize| {
        cols[c].len().max(
            cells
                .iter()
                .map(|r| r[c].chars().count())
                .max()
                .unwrap_or(0),
        ) + 2
    };
    let mut keep = cols.len();
    while keep > 1 && indent + (0..keep).map(colw).sum::<usize>() + 3 > WIDE {
        keep -= 1;
    }
    let (pad, more) = (
        " ".repeat(indent),
        if keep < cols.len() { "\u{2026}" } else { "" },
    );
    let mut head = pad.clone();
    for c in 0..keep {
        head.push_str(&format!("{:<width$}", cols[c], width = colw(c)));
    }
    line(out, &format!("{head}{more}"));
    for r in &cells {
        let mut s = pad.clone();
        for c in 0..keep {
            s.push_str(&format!("{:<width$}", r[c], width = colw(c)));
        }
        line(out, &format!("{s}{more}"));
    }
}

fn tree(out: &mut String, j: &J, indent: usize) {
    let pad = " ".repeat(indent);
    match j {
        J::O(pairs) => {
            for (k, v) in pairs {
                if v.is_scalar() {
                    line(out, &format!("{pad}{k} {}", fmt(v)));
                } else {
                    line(out, &format!("{pad}{k}:"));
                    tree(out, v, indent + 2);
                }
            }
        }
        J::A(rows)
            if !rows.is_empty()
                && rows
                    .iter()
                    .all(|r| matches!(r, J::O(o) if o.iter().all(|(_, v)| v.is_scalar()))) =>
        {
            table(out, rows, indent)
        }
        J::A(items) if items.iter().all(J::is_scalar) => line(
            out,
            &format!(
                "{pad}[{}]",
                items.iter().map(fmt).collect::<Vec<_>>().join(" ")
            ),
        ),
        J::A(items) => {
            for v in items {
                line(out, &format!("{pad}-"));
                tree(out, v, indent + 2);
            }
        }
        scalar => line(out, &format!("{pad}{}", fmt(scalar))),
    }
}

/// Human-readable report for any schema this tool emits.
pub fn text(rep: &J) -> String {
    let mut out = String::new();
    if at(rep, &["schema_version"]).and_then(J::str) == Some("dprf-report-v1") {
        banner(&mut out, rep);
        for key in VIEWS {
            line(&mut out, &format!("\n== {key}"));
            match rep.get(key) {
                Some(J::N) | None => line(&mut out, "  n/a"),
                Some(v) => tree(&mut out, v, 2),
            }
        }
    } else {
        tree(&mut out, rep, 0);
    }
    out
}
