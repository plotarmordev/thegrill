//! Calibrated hardware V(r) curves, exact tok/s pricing, the OPT-Tree solver and MidVerify-Shed
//! pricing. Curve constants are quoted from their sources; nothing is re-fit at runtime.

use crate::format::*;
use crate::json_out::J;

pub const NAMES: [&str; 6] = [
    "gb10_ink_0069a",
    "gb10_ink_brief",
    "m5u_ink_live",
    "m5u_ink_opt",
    "gb10_q4_p678",
    "m5u_q4",
];

// pricing_model.py tables in ms at r = 1..16. `V_INK_0069A` is its raw curve minus 0.90 ms.
pub const PM_INK_0069A_RAW: [f64; 16] = [
    20.22, 24.80, 28.77, 32.35, 35.67, 38.20, 40.69, 43.07, 44.95, 46.75, 48.45, 50.05, 51.65,
    53.20, 54.72, 56.20,
];
pub const PM_M5U_LIVE: [f64; 16] = [
    13.41, 14.29, 15.18, 16.06, 16.94, 17.83, 18.58, 19.34, 19.99, 20.64, 21.29, 21.94, 22.59,
    23.24, 23.89, 24.54,
];
pub const PM_Q4_GB10: [f64; 16] = [
    23.80, 25.30, 26.75, 28.10, 29.40, 30.65, 31.85, 33.00, 34.10, 35.15, 36.15, 37.10, 38.05,
    38.95, 39.85, 40.70,
];
/// MidVerify-Shed recall that pricing_model.py prices at, with a 1.5% E[L] tax.
pub const PM_RECALL: f64 = 0.88;

/// Decode tok/s from accepted drafts per round `el`, verify, draft and fixed per-round milliseconds.
pub fn tps(el: f64, v_ms: f64, d_ms: f64, s_ms: f64) -> f64 {
    1000.0 * (1.0 + el) / (v_ms + d_ms + s_ms)
}

/// End-to-end tok/s for a 256-token reply with `h_prefill_s` of prefill.
pub fn wall256(dec: f64, h_prefill_s: f64) -> f64 {
    256.0 / (h_prefill_s + 256.0 / dec)
}

/// `interp` of pricing_model.py: piecewise-linear between integer rows, clamped to the table.
pub fn interp(curve: &[f64], r: f64) -> f64 {
    let rc = r.clamp(1.0, curve.len() as f64);
    let lo = rc.floor() as usize;
    let f = rc - lo as f64;
    curve[lo - 1] * (1.0 - f) + curve[lo.min(curve.len() - 1)] * f
}

/// Accepted drafts of a geometric chain with per-slot survival `p`.
pub fn geom_e(p: f64, k: usize) -> f64 {
    (1..=k).map(|j| p.powi(j as i32)).sum()
}

/// Python `round`: halfway cases go to the even neighbour.
pub fn py_round(x: f64) -> f64 {
    if (x - x.trunc()).abs() == 0.5 {
        2.0 * (x / 2.0).round()
    } else {
        x.round()
    }
}

/// One hardware profile: verify cost per physical row plus fixed per-round costs.
pub struct Hw {
    pub name: String,
    /// `(rows, ms)` knots, ascending in rows; linear between knots, last slope beyond the last one.
    pub knots: Vec<(f64, f64)>,
    pub draft_ms: f64,
    /// Fixed per-round time outside verify and draft (KV absorb, host sync, sampling).
    pub absorb_ms: f64,
    /// Share of verify spent before the MidVerify probe.
    pub f_pre: f64,
    pub c_probe: f64,
    pub h_prefill_s: f64,
    pub source: String,
}

impl Hw {
    /// Verify milliseconds for `r` physical rows.
    pub fn v(&self, r: f64) -> f64 {
        let ks = &self.knots;
        if r <= ks[0].0 {
            return ks[0].1;
        }
        for w in ks.windows(2) {
            if r <= w[1].0 {
                return w[0].1 + (r - w[0].0) * (w[1].1 - w[0].1) / (w[1].0 - w[0].0);
            }
        }
        let (a, b) = (ks[ks.len() - 2], ks[ks.len() - 1]);
        b.1 + (r - b.0) * (b.1 - a.1) / (b.0 - a.0)
    }
}

// one flat record of measured curve facts: a parameter struct would only restate these fields
#[allow(clippy::too_many_arguments)]
fn hw(
    name: &str,
    knots: Vec<(f64, f64)>,
    draft_ms: f64,
    absorb_ms: f64,
    f_pre: f64,
    c_probe: f64,
    h: f64,
    source: &str,
) -> Hw {
    Hw {
        name: name.into(),
        knots,
        draft_ms,
        absorb_ms,
        f_pre,
        c_probe,
        h_prefill_s: h,
        source: source.into(),
    }
}

fn rows(v: impl IntoIterator<Item = f64>) -> Vec<(f64, f64)> {
    v.into_iter()
        .enumerate()
        .map(|(i, x)| (i as f64 + 1.0, x))
        .collect()
}

/// The six calibrated profiles, in `Header.hw_profile_id` order starting at 1.
pub fn builtin(name: &str) -> Option<Hw> {
    let ink = "GB10 Inkling: f_pre, c_probe and h_prefill from pricing_model.py; draft 1.789 ms and absorb 0.27 ms are the 0067 profile.json medians";
    let m5 = "M5 Ultra Inkling: draft pass 1.838 ms and absorb 8.79 ms derived from the 2026-12-08 live receipt (134.25 tok/s at E[L] 2.661, 3.29 drafts per round)";
    Some(match name {
        "gb10_ink_0069a" => {
            let mut k = rows(PM_INK_0069A_RAW.iter().map(|v| v - 0.90));
            k.push((24.0, 65.911 - 0.90));
            hw(name, k, 1.789, 0.27, 0.34, 0.10, 0.112, &format!("V(1..16) pricing_model.py V_INK_0069A; V(24) receipt 65.911 ms less the same 0.90 ms. {ink}"))
        }
        "gb10_ink_brief" => hw(name, rows((0..24).map(|i| 28.6 + i as f64 * 3.0 / 7.0)), 1.789, 0.27, 0.34, 0.10, 0.112,
            &format!("V(r) = 28.6 + (3/7)(r - 1), pricing_model.py V_INK_BRIEF. {ink}")),
        "m5u_ink_live" => hw(name,
            vec![(1.0, 13.48), (2.0, 14.76), (3.0, 15.43), (4.0, 16.14), (5.0, 17.83), (6.0, 18.99), (7.0, 20.11), (8.0, 20.96), (12.0, 25.66), (16.0, 30.01), (24.0, 52.43)],
            1.838, 8.79, 0.34, 0.05, 0.070, &format!("V knots at rows 1..8, 12, 16, 24 measured 2026-12-08 (Metal warm log). {m5}")),
        "m5u_ink_opt" => hw(name, rows((0..24).map(|i| 9.50 + i as f64 * 0.55)), 1.838, 8.79, 0.34, 0.05, 0.070,
            &format!("V(r) = 9.50 + 0.55(r - 1), pricing_model.py V_INK_M5U_OPT target. {m5}")),
        "gb10_q4_p678" => {
            let mut k = rows(PM_Q4_GB10);
            k.extend((16..24).map(|i| (i as f64 + 1.0, 40.70 + (i - 15) as f64 * 0.85)));
            hw(name, k, 1.97, 0.0, 0.25, 0.10, 0.087,
                "GB10 Qwen4-35B-A3B-FP8: V(1..16) pricing_model.py V_Q4_GB10, 0.85 ms per row beyond; draft 1.97 ms (DFlash2, nsys); h_prefill 0.087 s (median TTFT)")
        }
        "m5u_q4" => hw(name, vec![(1.0, 9.094), (4.0, 15.380), (6.0, 22.692), (8.0, 22.749)], 0.63, 0.0, 0.25, 0.05, 0.070,
            "M5 Ultra Qwen4-35B FP8: V at rows 1/4/6/8 measured 2026-12-08 (Slice 3), last slope beyond; draft 0.63 ms and h_prefill 0.070 s are assumed"),
        _ => return None,
    })
}

/// A `--curve` file: TensorFold's `profile.json` (`verify_wall_ms_by_rows`, `draft_pass_gpu_ms`,
/// `absorb_wall_ms_by_committed_rows`) or `{"v_ms": [V(1), V(2), ...], ...}` with optional
/// `draft_ms`, `absorb_ms`, `h_prefill_s`, `f_pre`, `c_probe_ms`. Missing values come from `base`.
pub fn from_json(j: &J, base: &Hw, name: &str) -> Result<Hw, String> {
    let num = |o: &J, k: &str| o.get(k).and_then(J::num);
    let mut out = Hw {
        name: name.into(),
        ..base.clone_shallow()
    };
    if let Some(J::O(rs)) = j.get("verify_wall_ms_by_rows") {
        let mut knots = Vec::new();
        for (k, v) in rs {
            let r: f64 = k
                .parse()
                .map_err(|_| format!("verify_wall_ms_by_rows key {k:?} is not a row count"))?;
            knots.push((
                r,
                v.get("median_ms")
                    .or_else(|| v.get("mean_ms"))
                    .and_then(J::num)
                    .ok_or("row entry without median_ms")?,
            ));
        }
        if knots.len() < 2 {
            return Err("profile.json needs at least two verify rows".into());
        }
        knots.sort_by(|a, b| a.0.total_cmp(&b.0));
        out.knots = knots;
        if let Some(d) = j
            .get("draft_pass_gpu_ms")
            .and_then(|d| d.get("0"))
            .and_then(|d| d.get("median_ms"))
            .and_then(J::num)
        {
            out.draft_ms = d;
        }
        if let Some(J::O(a)) = j
            .get("absorb_wall_ms_by_committed_rows")
            .or_else(|| j.get("absorb_wall_ms_by_committed_"))
        {
            let (mut n, mut w) = (0.0, 0.0);
            for v in a
                .iter()
                .filter_map(|(_, v)| Some((v.get("n")?.num()?, v.get("median_ms")?.num()?)))
            {
                n += v.0;
                w += v.0 * v.1;
            }
            if n > 0.0 {
                out.absorb_ms = w / n;
            }
        }
        out.source = format!("{} from profile.json: verify medians by rows, draft pass-0 median, n-weighted absorb median", name);
        return Ok(out);
    }
    if let Some(J::A(v)) = j.get("v_ms") {
        let vals: Vec<f64> = v.iter().map(|x| x.num().unwrap_or(f64::NAN)).collect();
        if vals.len() < 2 || vals.iter().any(|x| !x.is_finite() || *x <= 0.0) {
            return Err("v_ms needs at least two finite positive verify times".into());
        }
        out.knots = rows(vals);
        out.source = format!("{name} from --curve v_ms");
    } else {
        return Err("--curve file needs verify_wall_ms_by_rows (profile.json) or v_ms".into());
    }
    if let Some(x) = num(j, "draft_ms") {
        out.draft_ms = x;
    }
    if let Some(x) = num(j, "absorb_ms") {
        out.absorb_ms = x;
    }
    if let Some(x) = num(j, "h_prefill_s") {
        out.h_prefill_s = x;
    }
    if let Some(x) = num(j, "f_pre") {
        out.f_pre = x;
    }
    if let Some(x) = num(j, "c_probe_ms") {
        out.c_probe = x;
    }
    if !out.knots.iter().all(|(_, v)| v.is_finite() && *v > 0.0)
        || [out.draft_ms, out.absorb_ms, out.h_prefill_s]
            .iter()
            .any(|x| !x.is_finite() || *x < 0.0)
        || !(0.0..=1.0).contains(&out.f_pre)
    {
        return Err(
            "--curve values must be finite, with positive verify times and f_pre in [0, 1]".into(),
        );
    }
    Ok(out)
}

impl Hw {
    fn clone_shallow(&self) -> Hw {
        Hw {
            name: self.name.clone(),
            knots: self.knots.clone(),
            draft_ms: self.draft_ms,
            absorb_ms: self.absorb_ms,
            f_pre: self.f_pre,
            c_probe: self.c_probe,
            h_prefill_s: self.h_prefill_s,
            source: self.source.clone(),
        }
    }

    /// Profile from a trace's embedded `f32[33]` curve: `V(0)` is the draft cost, `V(1..32)` verify.
    pub fn from_custom_v(v: &[f32], base: &Hw) -> Option<Hw> {
        if v.len() != CUSTOM_V_LEN
            || v.iter().any(|x| !x.is_finite() || *x < 0.0)
            || v[1..].iter().any(|x| *x <= 0.0)
        {
            return None;
        }
        Some(Hw {
            knots: rows(v[1..].iter().map(|x| *x as f64)),
            draft_ms: v[0] as f64,
            name: "custom_v".into(),
            source: "V(0..32) curve embedded in the trace".into(),
            ..base.clone_shallow()
        })
    }
}

#[derive(Default)]
pub struct OptTree {
    pub el: [f64; 16],
    pub max_fanout: [usize; 16],
    // Only the rank-one prefix was observed. An alternative leaf needs no extrapolation.
    off_path: [bool; 16],
}

impl OptTree {
    pub fn status(&self, i: usize, upper: &[f64; 16]) -> &'static str {
        if self.el[i] != upper[i] {
            "lower_bound"
        } else if self.off_path[i] {
            "independence_upper_bound"
        } else {
            "exact"
        }
    }
}

/// Best prefix-closed trees for budgets 1..=16 under the supplied depth-wise rank law.
pub fn opt_tree(pi: &[[f64; 17]], max_depth: usize) -> OptTree {
    // Best-first: each expanded node keeps one frontier entry, its best unexpanded child. The
    // largest frontier entry is therefore the best node whose parent is already in the tree, and
    // node values do not depend on the rest of the tree, so greedy expansion is optimal. Children
    // are tried best first: the ranks of each depth are sorted by survival, not assumed monotone.
    #[derive(Clone, Copy)]
    struct Nd {
        p: f64,
        depth: usize,
        parent_p: f64,
        child: usize,
        off_path: bool,
    }
    let mut out = OptTree::default();
    if max_depth == 0 {
        return out;
    }
    let mut order = [[0u8; 16]; MAX_K];
    for d in 0..max_depth {
        order[d] = std::array::from_fn(|i| i as u8 + 1);
        order[d].sort_by(|&a, &b| {
            pi[d][b as usize]
                .total_cmp(&pi[d][a as usize])
                .then(a.cmp(&b))
        });
    }
    let rank = |d: usize, i: usize| pi[d][order[d][i] as usize];
    let mut front = vec![Nd {
        p: rank(0, 0),
        depth: 0,
        parent_p: 1.0,
        child: 0,
        off_path: false,
    }];
    let (mut sum, mut fanout, mut extrapolated) = (0.0, 0, false);
    for b in 0..out.el.len() {
        let Some(i) = (0..front.len()).max_by(|&a, &b| front[a].p.total_cmp(&front[b].p)) else {
            break;
        };
        let n = front[i];
        sum += n.p;
        if n.p > 0.0 {
            fanout = fanout.max(n.child + 1);
            extrapolated |= n.off_path;
        }
        out.el[b] = sum;
        out.max_fanout[b] = fanout;
        out.off_path[b] = extrapolated;
        let sibling = (n.child < 15).then(|| Nd {
            p: n.parent_p * rank(n.depth, n.child + 1),
            child: n.child + 1,
            ..n
        });
        let child = (n.depth + 1 < max_depth).then(|| Nd {
            off_path: n.off_path || order[n.depth][n.child] != 1,
            p: n.p * rank(n.depth + 1, 0),
            depth: n.depth + 1,
            parent_p: n.p,
            child: 0,
        });
        match (sibling, child) {
            (Some(s), Some(c)) => {
                front[i] = s;
                front.push(c);
            }
            (Some(s), None) | (None, Some(s)) => front[i] = s,
            (None, None) => {
                front.swap_remove(i);
            }
        }
    }
    out
}

/// One config row of pricing_model.py `main()` over its five curves.
pub struct PmRow {
    pub el: f64,
    pub v: [f64; 5],
    pub dec: [f64; 5],
    pub wall: [f64; 5],
}

/// The five pricing_model.py curves: GB10 0069a, GB10 brief, M5U live, M5U opt, GB10 Qwen4.
pub struct PmCurves {
    pub ink_0069a: [f64; 16],
    pub brief: [f64; 16],
    pub m5u_live: [f64; 16],
    pub m5u_opt: [f64; 16],
    pub q4: [f64; 16],
}

impl PmCurves {
    pub fn reference() -> PmCurves {
        let map = |f: fn(f64) -> f64| std::array::from_fn(|i| f(i as f64));
        PmCurves {
            ink_0069a: std::array::from_fn(|i| PM_INK_0069A_RAW[i] - 0.90),
            brief: map(|i| 28.6 + i * 3.0 / 7.0),
            m5u_live: PM_M5U_LIVE,
            m5u_opt: map(|i| 9.50 + i * 0.55),
            q4: PM_Q4_GB10,
        }
    }
}

/// Ports one config: `mode` 0 = measured baseline row, 1 = FineLanding row, 2 = MidVerify-Shed row.
pub fn pm_row(mode: u8, p: f64, k: usize, d_ms: f64, c: &PmCurves) -> PmRow {
    let five = |r: f64| {
        [
            interp(&c.ink_0069a, r),
            interp(&c.brief, r),
            interp(&c.m5u_live, r),
            interp(&c.m5u_opt, r),
            interp(&c.q4, r),
        ]
    };
    let (el, v) = match mode {
        0 => (1.35, five(3.9)),
        1 => {
            let r_fl = (k as f64 + 1.0).min(1.0 + geom_e(p, k) + 1.5);
            (geom_e(p, (py_round(r_fl) as usize).max(1) - 1), five(r_fl))
        }
        _ => {
            let mut v = [0.0; 5];
            for l in 0..=k {
                let pr = if l < k {
                    p.powi(l as i32) * (1.0 - p)
                } else {
                    p.powi(k as i32)
                };
                let (full, post_curve) = (
                    five(k as f64 + 1.0),
                    five(
                        PM_RECALL * ((k as f64 + 1.0).min(l as f64 + 2.0))
                            + (1.0 - PM_RECALL) * (k as f64 + 1.0),
                    ),
                );
                for i in 0..5 {
                    let (pre, post, probe) = if i < 4 {
                        (0.34, 0.66, if i < 2 { 0.10 } else { 0.05 })
                    } else {
                        (0.25, 0.75, 0.10)
                    };
                    v[i] += pr * (pre * full[i] + post * post_curve[i] + probe);
                }
            }
            (geom_e(p, k) * 0.985, v)
        }
    };
    let dm = d_ms * 0.32;
    let dec = [
        tps(el, v[0], d_ms, 0.0),
        tps(el, v[1], d_ms, 0.0),
        tps(el, v[2], dm, 0.0),
        tps(el, v[3], dm, 0.0),
        tps(el, v[4], d_ms, 0.0),
    ];
    PmRow {
        el,
        v,
        dec,
        wall: dec.map(|d| wall256(d, 0.112)),
    }
}

/// Baseline of one trace on one profile, from the curve or from the rounds' own timers.
pub struct Base {
    pub el: f64,
    pub v_ms: f64,
    pub v_dyn: f64,
    /// Mean profile latency of the rows the selected rounds verify today.
    pub v_curve: f64,
    pub draft_ms: f64,
    pub absorb_ms: f64,
    pub toks: f64,
    /// Set when every selected round carried its own `verify_us` and `draft_us`.
    pub measured: bool,
}

impl Base {
    pub fn price(&self, el: f64, v_ms: f64, draft_ms: f64) -> f64 {
        tps(el, v_ms, draft_ms, self.absorb_ms)
    }
}

/// Baseline from the hardware curve, or from the rounds' own `verify_us` / `draft_us` when every
/// round measured them.
pub fn base(t: &Trace, sel: &[u32], hw: &Hw) -> Base {
    let (mut v, mut d, mut measured) = (0.0, 0.0, 0u64);
    let (mut saved, mut curve) = (0.0, 0.0);
    for &i in sel {
        let r = t.rounds[i as usize];
        let full = hw.v(1.0 + r.k_draft as f64);
        curve += full;
        if r.k_accepted + 1 < r.k_draft {
            saved += full - hw.v(2.0 + r.k_accepted as f64);
        }
        if r.verify_us > 0 {
            measured += 1;
            v += r.verify_us as f64 / 1000.0;
            d += r.draft_us as f64 / 1000.0;
        } else {
            v += full;
        }
    }
    let n = sel.len().max(1) as f64;
    let live = measured as usize == sel.len() && measured > 0;
    let v_ms = v / n;
    let draft_ms = if live { d / n } else { hw.draft_ms };
    let el = sel
        .iter()
        .map(|&i| t.rounds[i as usize].k_accepted as f64)
        .sum::<f64>()
        / n;
    Base {
        el,
        v_ms,
        // Apply paired curve deltas, never a curve median against a measured mean.
        v_dyn: v_ms - saved / n,
        v_curve: curve / n,
        draft_ms,
        absorb_ms: hw.absorb_ms,
        toks: tps(el, v_ms, draft_ms, hw.absorb_ms),
        measured: live,
    }
}

pub type TreeBounds = Result<(OptTree, [f64; 16]), &'static str>;

/// Inputs from the other passes into the waterfall.
pub struct Extra {
    pub opt: TreeBounds,
    pub k_min: u16,
    pub k_max: u16,
    /// Best sampled block `E[L]` from the M3 sweep.
    pub m3_el: Option<f64>,
    /// Accepted drafts per round recovered by fixing the top-1 and top-3 leak buckets.
    pub leak: [f64; 2],
}

/// Counterfactual tok/s waterfall. Every row is priced against the same baseline.
pub fn waterfall(t: &Trace, sel: &[u32], hw: &Hw, b: &Base, x: &Extra) -> J {
    let n = sel.len().max(1) as f64;
    let mut ka = [0u64; MAX_K + 1];
    for &i in sel {
        let r = t.rounds[i as usize];
        ka[r.k_accepted as usize] += 1;
    }
    let (v_dyn, c_probe) = (b.v_dyn, hw.c_probe);
    let shed = b.v_ms + (1.0 - hw.f_pre) * (v_dyn - b.v_ms) + c_probe;
    let mut rows: Vec<J> = Vec::new();
    // Every row says what it is. `measured` comes straight from the trace; `exact` is computable
    // from what the trace measures; `oracle` needs a predictor that is right in every round;
    // `if_fixed` assumes every miss in a leak bucket disappears; `simulated` is a Monte-Carlo of
    // the sampling law; `limit` removes a cost outright. A trace built from a k1 / E[L] summary
    // fixes only the baseline and k = 1, so its other rows carry the bound they are instead.
    let summary = t.hdr.has(F_FROM_SUMMARY);
    let mut add = |step: &str, status: &str, el: f64, v: f64, d: f64, extra: Vec<(&str, J)>| {
        let toks = b.price(el, v, d);
        let head = vec![
            ("step", J::s(step)),
            ("status", J::s(status)),
            ("EL", J::f(el)),
            ("verify_ms", J::f(v)),
            ("draft_ms", J::f(d)),
            ("toks_dec", J::f(toks)),
            ("wall256", J::f(wall256(toks, hw.h_prefill_s))),
            ("gain_pct", J::f(100.0 * (toks / b.toks - 1.0))),
        ];
        rows.push(J::o(head.into_iter().chain(extra).collect()));
        toks
    };
    add("1_baseline", "measured", b.el, b.v_ms, b.draft_ms, vec![]);
    // A static K moves the curve by its distance from the rows drafted today, so a measured
    // baseline keeps its own level and an unchanged K prices as the baseline.
    let v_static = |k: f64| hw.v(k + 1.0) + (b.v_ms - b.v_curve);
    let mut k_best = (0u16, 0.0, 0.0);
    for k in 1..=x.k_max as usize {
        let el: f64 = ka
            .iter()
            .enumerate()
            .map(|(a, &c)| c as f64 * a.min(k) as f64)
            .sum::<f64>()
            / n;
        let toks = b.price(el, v_static(k as f64), b.draft_ms);
        if toks > k_best.2 {
            k_best = (k as u16, el, toks);
        }
    }
    if k_best.0 > 0 {
        add(
            "2_static_k_star",
            if summary || k_best.0 > x.k_min {
                "lower_bound"
            } else {
                "exact"
            },
            k_best.1,
            v_static(k_best.0 as f64),
            b.draft_ms,
            vec![("K", J::U(k_best.0 as u64))],
        );
    }
    add(
        "3_oracle_dynamic_k",
        if summary { "upper_bound" } else { "oracle" },
        b.el,
        v_dyn,
        b.draft_ms,
        vec![],
    );
    let tree_status = match &x.opt {
        Err(status) => *status,
        Ok((opt, upper)) => {
            let price = |i: usize| b.price(opt.el[i], hw.v(i as f64 + 2.0), b.draft_ms);
            let i = (0..opt.el.len())
                .max_by(|&i, &j| price(i).total_cmp(&price(j)).then(j.cmp(&i)))
                .unwrap();
            let status = opt.status(i, upper);
            let fanout = opt.max_fanout[i];
            add(
                "4_opt_tree",
                status,
                opt.el[i],
                hw.v(i as f64 + 2.0),
                b.draft_ms,
                vec![
                    ("nodes", J::U(i as u64 + 1)),
                    ("is_chain", J::B(fanout == 1)),
                    ("max_fanout", J::U(fanout as u64)),
                ],
            );
            status
        }
    };
    add(
        "5_midverify_shed_oracle",
        if summary { "upper_bound" } else { "oracle" },
        b.el,
        shed,
        b.draft_ms,
        vec![("recall", J::f(1.0))],
    );
    if let Some(el) = x.m3_el {
        add(
            "6_m3_ot_maxblock",
            "simulated",
            el,
            b.v_ms,
            b.draft_ms,
            vec![],
        );
    }
    // recovery rows exist only where a leak was bucketed
    if x.leak[0] > 0.0 {
        add(
            "7_top1_bucket_recovery",
            "if_fixed",
            b.el + x.leak[0],
            b.v_ms,
            b.draft_ms,
            vec![],
        );
    }
    if x.leak[1] > 0.0 {
        add(
            "8_top3_bucket_recovery",
            "if_fixed",
            b.el + x.leak[1],
            b.v_ms,
            b.draft_ms,
            vec![],
        );
    }
    add("9_zero_draft_cost", "limit", b.el, b.v_ms, 0.0, vec![]);
    let best = rows
        .iter()
        .map(|r| {
            (
                r.get("step").and_then(J::str).unwrap_or("").to_string(),
                r.get("toks_dec").and_then(J::num).unwrap_or(0.0),
            )
        })
        .max_by(|a, c| a.1.total_cmp(&c.1))
        .map(|(step, toks_dec)| J::o(vec![("step", J::s(step)), ("toks_dec", J::f(toks_dec))]))
        .unwrap_or(J::N);
    J::o(vec![
        ("profile", J::s(hw.name.clone())),
        ("source", J::s(hw.source.clone())),
        (
            "params",
            J::o(vec![
                ("draft_ms", J::f(hw.draft_ms)),
                ("absorb_ms", J::f(hw.absorb_ms)),
                ("f_pre", J::f(hw.f_pre)),
                ("c_probe_ms", J::f(c_probe)),
                ("h_prefill_s", J::f(hw.h_prefill_s)),
                (
                    "latency_source",
                    J::s(if b.measured {
                        "measured verify_us/draft_us"
                    } else {
                        "profile curve"
                    }),
                ),
            ]),
        ),
        ("opt_tree_status", J::s(tree_status)),
        ("rows", J::A(rows)),
        ("best", best),
    ])
}
